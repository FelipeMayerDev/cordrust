//! A minimal LiveKit client: a [`Publisher`] puts one H.264 video track and one Opus audio track in a room, a
//! [`Subscriber`] watches a room's tracks. Built for FockyTV's server, whose `POST /api/livekit/join` hands out the
//! room's tokens and whose `/livekit` path proxies LiveKit's own API.
//!
//! A session is LiveKit's legacy two-connection mode on the `/rtc` signaling path: the publisher announces its tracks
//! (`AddTrackRequest`), offers them on the publisher connection and takes the server's answer; a viewer takes the
//! server's offer on the subscriber connection and answers it. Candidates trickle both ways on the WebSocket. Each
//! session uses one of the two connections only (FockyTV's publisher token cannot subscribe, its viewer token cannot
//! publish), so each is one str0m instance on one UDP socket, driven from one Tokio task by str0m's rule that every
//! change to the instance is followed by a complete drain of its output: the same media loop as `dc-whip`, whose
//! codec set and socket pieces it shares.
//!
//! The socket listens on every IPv4 interface; its candidates are a host candidate for each running interface and the
//! server-reflexive one when a STUN server (the join's, or `dc-whip`'s public ones) answers in time. The SFU
//! advertises its public address, so the client's own checks open the way through its NAT and the server-reflexive
//! candidate only helps when they cannot.

mod control;
mod signal;

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub use control::{
    ControlConfig, ControlEvent, ControlSession, MAX_PAYLOAD as CONTROL_MAX, Outgoing, Participant,
    TOPIC as CONTROL_TOPIC, start as start_control,
};
pub use dc_whip::{Failure, VideoFrame};
use livekit_protocol::{
    JoinResponse, ParticipantInfo, SignalTarget, TrackInfo, UpdateParticipantMetadata,
    participant_info, signal_request, signal_response,
};
use signal::{Refusal, Signal};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event as RtcEvent, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

/// The identity FockyTV's server gives a room's publisher.
pub const PUBLISHER_IDENTITY: &str = "publisher";
/// Pictures waiting for the publisher. A full queue drops the picture, and the chain restarts from a keyframe.
const VIDEO_QUEUE: usize = 2;
/// Opus packets waiting for the publisher.
const AUDIO_QUEUE: usize = 32;
/// Datagrams are cut off here, as in str0m's own examples.
const DATAGRAM: usize = 2000;
/// How many datagrams one wake of the socket takes before the loop looks at everything else again.
const DATAGRAMS_AT_ONCE: usize = 64;
/// How long the connection has to take the goodbye (RTCP BYE, DTLS close_notify).
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
/// The track ids (`cid`) the publisher announces and offers: the server matches the offer's tracks to its
/// `AddTrackRequest`s by them.
const VIDEO_CID: &str = "gravecord-video";
const AUDIO_CID: &str = "gravecord-audio";

/// One Opus packet on its way to the publisher, and how long it lasts.
type Opus = (Box<[u8]>, Duration);

/// What a [`Publisher`] needs from the caller.
#[derive(Debug)]
pub struct PublishConfig {
    /// FockyTV's server: `https://…`, without a path.
    pub base_url: String,
    /// The stream key, which is the room's name.
    pub room: String,
    /// An Opus track beside the video.
    pub audio: bool,
    /// The track's source as announced to LiveKit.
    pub video_source: VideoSource,
    /// The picture's size, announced with the track.
    pub width: u32,
    pub height: u32,
    /// The encoder's ceiling in bits a second, announced as the track's one layer.
    pub max_bitrate: u32,
    /// The participant metadata to set once joined: FockyTV reads `{resolution, fps, style}` for the live's badge.
    pub metadata: Option<String>,
    /// The client the token call goes through: the caller's, so it carries the headers the caller chose.
    pub client: reqwest::Client,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoSource {
    Screen,
    Camera,
}

/// What becomes of a publishing session. Every session ends with [`Event::Ended`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// ICE and DTLS are up on the publisher connection: media written from now on goes out.
    Connected,
    /// The number of active subscribers changed.
    Viewers { before: usize, after: usize },
    /// Active viewer names from the publisher’s LiveKit room.
    ViewerPresence(Vec<String>),
    /// The server asked for a keyframe (a viewer joined, or lost the picture). Also kept for
    /// [`Handle::take_keyframe_request`].
    KeyframeRequested,
    /// The server would not give a token: its status and reason (`409` when the room already has a live).
    Refused {
        status: u16,
        reason: String,
    },
    /// The session did not come up, or fell once it was up.
    Failed(Failure),
    Ended,
}

/// What a [`Subscriber`] needs from the caller.
#[derive(Debug)]
pub struct SubscribeConfig {
    pub base_url: String,
    pub room: String,
    /// The viewer's name in the room: FockyTV lists it among the live's viewers.
    pub viewer: Option<String>,
    pub client: reqwest::Client,
}

/// What a watching session receives. Every session ends with [`SubEvent::Ended`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubEvent {
    /// ICE and DTLS are up on the subscriber connection.
    Connected,
    /// The number of other active subscribers changed.
    Viewers { before: usize, after: usize },
    /// A track's media started arriving, or its line now carries another track: what the frames named `sid` are.
    Track {
        participant: String,
        sid: String,
        kind: MediaKind,
        /// The size its publisher announced.
        size: Option<(u32, u32)>,
    },
    /// One H.264 access unit in Annex B form, or one whole VP8 frame.
    Video {
        track: String,
        codec: VideoCodec,
        data: Vec<u8>,
        /// 90 kHz ticks, extended past the RTP timestamp's 32 bits.
        rtp_time: u64,
        keyframe: bool,
        size: Option<(u32, u32)>,
    },
    /// One Opus packet.
    Audio {
        track: String,
        opus: Vec<u8>,
        /// 48 kHz ticks, extended past the RTP timestamp's 32 bits.
        rtp_time: u64,
    },
    /// A message from a direct publisher, over the data channel ([`DirectConfig::control`]).
    Control(Vec<u8>),
    /// The room's publisher left: the live is over.
    PublisherLeft,
    Failed(Failure),
    Ended,
}

/// The codec of a watched video track. A publisher whose WebRTC has no H.264 encoder publishes VP8, for which LiveKit
/// has no backup codec, so a viewer takes either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Vp8,
}

/// A publishing session's sending end, shared between the capture that feeds it and the owner that ends it. The
/// session ends when the handle is stopped, or when the last reference to it is dropped.
pub struct Handle {
    video: mpsc::Sender<VideoFrame>,
    audio: Option<mpsc::Sender<Opus>>,
    metadata: mpsc::UnboundedSender<String>,
    signals: Arc<Signals>,
    stop: Stop,
}

#[derive(Default)]
struct Signals {
    /// A keyframe is wanted from the encoder: the server asked for one, the session just came up, or the chain broke.
    wanted: AtomicBool,
    /// A picture was dropped on the way in: nothing but a keyframe goes out until one does.
    broken: AtomicBool,
    connected: AtomicBool,
}

impl Handle {
    /// Queues one picture. `false` when the publisher is behind and the picture was dropped: what follows waits for
    /// a keyframe, and the encoder is asked for one.
    pub fn video(&self, frame: VideoFrame) -> bool {
        let taken = self.video.try_send(frame).is_ok();
        if !taken {
            self.signals.broken.store(true, Ordering::Release);
            self.signals.wanted.store(true, Ordering::Release);
        }
        taken
    }

    /// Queues one Opus packet lasting `duration`. The audio clock moves only on a packet the publisher takes.
    pub fn opus(&self, packet: &[u8], duration: Duration) -> bool {
        self.audio
            .as_ref()
            .is_none_or(|audio| audio.try_send((packet.into(), duration)).is_ok())
    }

    /// Replaces the participant metadata (FockyTV's quality badge).
    pub fn set_metadata(&self, metadata: String) {
        let _ = self.metadata.send(metadata);
    }

    /// Whether the media is going.
    pub fn connected(&self) -> bool {
        self.signals.connected.load(Ordering::Acquire)
    }

    /// Whether a keyframe is wanted since the last call.
    pub fn take_keyframe_request(&self) -> bool {
        self.signals.wanted.swap(false, Ordering::AcqRel)
    }

    /// Leaves the room, and returns once the server has been told or could not be.
    pub async fn stop(&self) {
        self.stop.stop().await;
    }
}

/// A watching session's handle. The session ends when it is stopped or dropped.
pub struct SubHandle {
    keyframe: mpsc::UnboundedSender<()>,
    control: mpsc::Sender<Vec<u8>>,
    stop: Stop,
}

impl SubHandle {
    /// Asks every video track's publisher for a keyframe (a PLI through the server).
    pub fn request_keyframe(&self) {
        let _ = self.keyframe.send(());
    }

    /// Queues one message for a direct publisher ([`DirectConfig::control`]). It is lost when there is no channel, or
    /// no room in it.
    pub fn control(&self, message: Vec<u8>) -> bool {
        self.control.try_send(message).is_ok()
    }

    pub async fn stop(&self) {
        self.stop.stop().await;
    }
}

/// The owner's side of a session's end: the switch, and the sign that the session is over.
struct Stop {
    stop: watch::Sender<bool>,
    done: watch::Receiver<bool>,
}

impl Stop {
    async fn stop(&self) {
        self.stop.send_replace(true);
        let _ = self.done.clone().wait_for(|done| *done).await;
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        // The session outlives its handle; without this it would stay in the room until the server dropped it.
        self.stop.send_replace(true);
    }
}

/// The session's side of [`Stop`].
struct Stopped {
    stopped: watch::Receiver<bool>,
    finished: watch::Sender<bool>,
}

/// Returns once the owner stopped the session (or dropped its handle). Unlike `wait_for` itself, holds no guard.
async fn until_stopped(stopped: &mut watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

fn stop_pair() -> (Stop, Stopped) {
    let (stop, stopped) = watch::channel(false);
    let (finished, done) = watch::channel(false);
    (Stop { stop, done }, Stopped { stopped, finished })
}

/// Starts publishing sessions.
pub struct Publisher;

impl Publisher {
    /// Starts a session on `config` and returns its sending end. What becomes of it arrives on `events`.
    pub fn start(
        on: tokio::runtime::Handle,
        config: PublishConfig,
        events: mpsc::UnboundedSender<Event>,
    ) -> Arc<Handle> {
        let (video, video_rx) = mpsc::channel(VIDEO_QUEUE);
        let (audio, audio_rx) = config.audio.then(|| mpsc::channel(AUDIO_QUEUE)).unzip();
        let (metadata, metadata_rx) = mpsc::unbounded_channel();
        let signals = Arc::new(Signals::default());
        let (stop, stopped) = stop_pair();
        let handle = Arc::new(Handle {
            video,
            audio,
            metadata,
            signals: signals.clone(),
            stop,
        });
        let feed = Feed {
            video: video_rx,
            audio: audio_rx,
            metadata: metadata_rx,
            signals,
        };
        on.spawn(async move {
            if let Err(failure) = publish(&config, &events, feed, stopped.stopped.clone()).await {
                let _ = events.send(Event::Failed(failure));
            }
            let _ = events.send(Event::Ended);
            stopped.finished.send_replace(true);
        });
        handle
    }
}

/// Starts watching sessions.
pub struct Subscriber;

impl Subscriber {
    /// Receives media directly from a WebRTC publisher. The caller exchanges complete SDP over its signaling channel.
    pub fn direct(
        on: tokio::runtime::Handle,
        config: DirectConfig,
        offer: tokio::sync::oneshot::Sender<String>,
        answer: tokio::sync::oneshot::Receiver<String>,
        events: mpsc::UnboundedSender<SubEvent>,
    ) -> Arc<SubHandle> {
        let (keyframe, keyframes) = mpsc::unbounded_channel();
        let (control, controls) = mpsc::channel(64);
        let (stop, mut state) = stop_pair();
        on.spawn(async move {
            let direct = direct_media(config, offer, answer, &events, keyframes, controls);
            tokio::select! {
                biased;
                _ = until_stopped(&mut state.stopped) => {}
                result = direct => {
                    if let Err(error) = result {
                        let _ = events.send(SubEvent::Failed(error));
                    }
                }
            }
            let _ = events.send(SubEvent::Ended);
            state.finished.send_replace(true);
        });
        Arc::new(SubHandle { keyframe, control, stop })
    }

    /// Joins `config.room` as a viewer, subscribed to everything in it. What arrives comes on `events`.
    pub fn start(
        on: tokio::runtime::Handle,
        config: SubscribeConfig,
        events: mpsc::UnboundedSender<SubEvent>,
    ) -> Arc<SubHandle> {
        let (keyframe, keyframes) = mpsc::unbounded_channel();
        let (stop, stopped) = stop_pair();
        on.spawn(async move {
            if let Err(failure) =
                subscribe(&config, &events, keyframes, stopped.stopped.clone()).await
            {
                let _ = events.send(SubEvent::Failed(failure));
            }
            let _ = events.send(SubEvent::Ended);
            stopped.finished.send_replace(true);
        });
        // A room has its own controllers (`control`): nothing takes a message here.
        Arc::new(SubHandle { keyframe, control: mpsc::channel(1).0, stop })
    }
}

/// How a [`Subscriber::direct`] session watches.
#[derive(Clone, Copy, Debug)]
pub struct DirectConfig {
    /// An Opus line beside the video.
    pub audio: bool,
    /// A data channel beside the media, for the shared controller.
    pub control: bool,
    /// How long the answer, the connection and the first media may take.
    pub start: Duration,
    /// How long the media may stay quiet after that; `None` leaves the end to ICE, for a picture that may stand still.
    pub idle: Option<Duration>,
}

impl DirectConfig {
    /// Video alone, given up after six seconds without a picture.
    pub const CAMERA: Self = Self {
        audio: false,
        control: false,
        start: Duration::from_secs(6),
        idle: Some(Duration::from_secs(6)),
    };
}

async fn direct_media(
    config: DirectConfig,
    send_offer: tokio::sync::oneshot::Sender<String>,
    answer: tokio::sync::oneshot::Receiver<String>,
    events: &mpsc::UnboundedSender<SubEvent>,
    mut keyframes: mpsc::UnboundedReceiver<()>,
    mut controls: mpsc::Receiver<Vec<u8>>,
) -> Result<(), Failure> {
    let deadline = Instant::now() + config.start;
    let mut peer = Peer::open(viewer(), &JoinResponse::default()).await?;
    let mut sdp = peer.rtc.sdp_api();
    if config.audio {
        sdp.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    }
    sdp.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    if config.control {
        sdp.add_channel("control".to_owned());
    }
    let (offer, pending) = sdp.apply().ok_or_else(|| Failure::Session("could not offer direct video".into()))?;
    send_offer.send(offer.to_sdp_string()).map_err(|_| Failure::Disconnected)?;
    let answer = tokio::time::timeout_at(deadline.into(), answer)
        .await.map_err(|_| Failure::ConnectTimeout)?
        .map_err(|_| Failure::Disconnected)?;
    accept(&mut peer.rtc, pending, &answer)?;
    let mut room = Room::default();
    let mut out = Out::default();
    let mut media_by = Some(deadline);
    let mut channel = None;
    let mut rtc = Vec::new();
    peer.input(Input::Timeout(Instant::now()), &mut rtc).await?;
    loop {
        let was_connected = out.connected;
        for event in &rtc {
            match event {
                RtcEvent::ChannelOpen(id, _) => channel = Some(*id),
                RtcEvent::ChannelData(data) => {
                    let _ = events.send(SubEvent::Control(data.data.clone()));
                }
                _ => {}
            }
        }
        out.take(std::mem::take(&mut rtc))?;
        if out.connected && !was_connected {
            let _ = events.send(SubEvent::Connected);
        }
        for data in std::mem::take(&mut out.media) {
            media_by = config.idle.map(|idle| Instant::now() + idle);
            room.frame(&mut peer.rtc, data, events);
        }
        let wake = peer.wake(out.connected, deadline);
        tokio::select! {
            _ = tokio::time::sleep_until(media_by.unwrap_or(deadline).into()), if media_by.is_some() => {
                return Err(Failure::ConnectTimeout);
            }
            _ = peer.socket.readable() => peer.receive(&mut rtc).await?,
            _ = tokio::time::sleep_until(wake.into()) => {
                peer.input(Input::Timeout(Instant::now()), &mut rtc).await?;
            }
            Some(()) = keyframes.recv() => {
                room.request_keyframes(&mut peer.rtc);
                peer.drain(&mut rtc).await?;
            }
            Some(message) = controls.recv() => {
                let sent = channel
                    .and_then(|id| peer.rtc.channel(id))
                    .is_some_and(|mut channel| matches!(channel.write(true, &message), Ok(true)));
                if !sent {
                    debug!("livekit: a control message was dropped");
                }
                peer.drain(&mut rtc).await?;
            }
        }
    }
}

/// The publisher's end of a [`Handle`].
struct Feed {
    video: mpsc::Receiver<VideoFrame>,
    audio: Option<mpsc::Receiver<Opus>>,
    metadata: mpsc::UnboundedReceiver<String>,
    signals: Arc<Signals>,
}

/// The token and the joined signaling, unless the owner stops first. `Ok(None)` is a stop, or a refusal already told.
async fn join(
    client: &reqwest::Client,
    base: &str,
    room: &str,
    publisher: bool,
    viewer: Option<&str>,
    refused: impl FnOnce(u16, String),
    stopped: &mut watch::Receiver<bool>,
) -> Result<Option<(Signal, JoinResponse)>, Failure> {
    let joining = async {
        let grant = match signal::grant(client, base, room, publisher, viewer).await {
            Ok(grant) => grant,
            Err(Refusal::Answered { status, reason }) => {
                refused(status, reason);
                return Ok(None);
            }
            Err(Refusal::Failed(failure)) => return Err(failure),
        };
        let url = signal::signal_url(base, &grant.path, &grant.token, !publisher)
            .map_err(Failure::Endpoint)?;
        let (signal, join) = Signal::connect(url).await?;
        info!(
            room,
            server = join.server_version,
            subscriber_primary = join.subscriber_primary,
            fast_publish = join.fast_publish,
            ping = join.ping_interval,
            ice = ?join.ice_servers,
            "livekit: joined"
        );
        Ok(Some((signal, join)))
    };
    tokio::select! {
        joined = joining => joined,
        _ = until_stopped(stopped) => Ok(None),
    }
}

/// One publishing session, from the token to the goodbye.
async fn publish(
    config: &PublishConfig,
    events: &mpsc::UnboundedSender<Event>,
    feed: Feed,
    mut stopped: watch::Receiver<bool>,
) -> Result<(), Failure> {
    let refused = |status, reason| {
        let _ = events.send(Event::Refused { status, reason });
    };
    let Some((mut signal, join)) = join(
        &config.client,
        &config.base_url,
        &config.room,
        true,
        None,
        refused,
        &mut stopped,
    )
    .await?
    else {
        return Ok(());
    };
    let result = publishing(config, events, feed, &mut signal, &join, stopped).await;
    signal.leave().await;
    result
}

async fn publishing(
    config: &PublishConfig,
    events: &mpsc::UnboundedSender<Event>,
    feed: Feed,
    signal: &mut Signal,
    join: &JoinResponse,
    mut stopped: watch::Receiver<bool>,
) -> Result<(), Failure> {
    let Feed {
        mut video,
        mut audio,
        mut metadata,
        signals,
    } = feed;
    if let Some(metadata) = &config.metadata {
        signal.send(update_metadata(metadata.clone())).await?;
    }
    // The tracks are announced before they are offered, as the reference client does: the server files each by its
    // cid, and the offer's tracks are matched to them.
    signal
        .send(signal::add_video(
            VIDEO_CID,
            config.width,
            config.height,
            config.max_bitrate,
            config.video_source,
        ))
        .await?;
    if config.audio {
        signal.send(signal::add_audio(AUDIO_CID)).await?;
    }
    let mut viewers = Viewers::new(join);
    let tracks = 1 + usize::from(config.audio);
    let published = async {
        let mut published = 0;
        while published < tracks {
            match signal.recv().await? {
                signal_response::Message::TrackPublished(track) => {
                    debug!(cid = track.cid, sid = ?track.track.map(|track| track.sid), "livekit: track published");
                    published += 1;
                }
                signal_response::Message::Leave(leave) => return Err(signal::left(&leave)),
                signal_response::Message::Update(update) => {
                    viewers.update(&update.participants);
                }
                _ => {}
            }
        }
        Ok(())
    };
    tokio::time::timeout(signal::JOIN_TIMEOUT, published)
        .await
        .map_err(|_| Failure::Endpoint("the server did not take the tracks".to_owned()))??;

    let mut peer = Peer::open(dc_whip::codecs(config.audio, None), join).await?;
    let (offer, pending, video_mid, audio_mid) = offer(&mut peer.rtc, config.audio)?;
    let mut pending = Some(pending);
    signal
        .send(signal_request::Message::Offer(signal::description(
            "offer", offer,
        )))
        .await?;
    for candidate in peer.candidates.clone() {
        signal
            .send(signal::trickle(&candidate, SignalTarget::Publisher))
            .await?;
    }

    let mut out = Out::default();
    let mut keepalive = Keepalive::new(join);
    let connect_by = Instant::now() + dc_whip::CONNECT_TIMEOUT;
    let (mut video_pt, mut audio_pt) = (None, None);
    let mut clock = Clock::default();
    let mut need_keyframe = true;
    // A closed channel must not be polled again: it would answer at once, forever.
    let (mut video_open, mut audio_open) = (true, audio.is_some());
    let result = loop {
        let mut rtc = Vec::new();
        let step: Result<(), Failure> = tokio::select! {
            biased;
            _ = until_stopped(&mut stopped) => break Ok(()),
            message = signal.recv() => match message {
                Ok(message) => {
                    keepalive.heard();
                    match message {
                        signal_response::Message::Answer(answer) => match pending.take() {
                            Some(pending) => accept(&mut peer.rtc, pending, &answer.sdp).and_then(|()| {
                                video_pt = Some(settled(&mut peer.rtc, video_mid, Codec::H264)?);
                                audio_pt = audio_mid.map(|mid| settled(&mut peer.rtc, mid, Codec::Opus)).transpose()?;
                                Ok(())
                            }),
                            None => Ok(()),
                        },
                        signal_response::Message::Trickle(trickle) if trickle.target() == SignalTarget::Publisher => {
                            if let Some(candidate) = signal::candidate(&trickle) {
                                peer.rtc.add_remote_candidate(candidate);
                            }
                            Ok(())
                        }
                        signal_response::Message::Update(update) => {
                            if let Some((before, after)) = viewers.update(&update.participants) {
                                let _ = events.send(Event::Viewers { before, after });
                            }
                            if signals.connected.load(Ordering::Acquire) {
                                let _ = events.send(Event::ViewerPresence(viewers.names()));
                            }
                            Ok(())
                        }
                        signal_response::Message::Leave(leave) => break Err(signal::left(&leave)),
                        _ => Ok(()),
                    }
                    // A time goes in with every change from the signaling, not only a drain: str0m's ICE agent sends
                    // no check before its first timeout, and without one it would wait for the server's checks,
                    // which a NAT or a firewall in front of this machine never lets in.
                    .and(peer.input(Input::Timeout(Instant::now()), &mut rtc).await)
                }
                Err(failure) => break Err(failure),
            },
            frame = video.recv(), if video_open => match frame {
                Some(frame) => {
                    let after_break = signals.broken.load(Ordering::Acquire);
                    if !out.connected || ((need_keyframe || after_break) && !frame.keyframe) {
                        Ok(())
                    } else {
                        if frame.keyframe {
                            need_keyframe = false;
                            signals.broken.store(false, Ordering::Release);
                        }
                        let time = clock.video(frame.timestamp);
                        write(&mut peer, video_mid, video_pt, time, frame.data, &mut rtc).await
                    }
                }
                None => { video_open = false; Ok(()) }
            },
            packet = next_packet(&mut audio), if audio_open => match packet {
                Some((packet, duration)) => match audio_mid {
                    Some(mid) if out.connected => {
                        let time = clock.audio();
                        clock.advance_audio(duration);
                        write(&mut peer, mid, audio_pt, time, packet.into_vec(), &mut rtc).await
                    }
                    _ => Ok(()),
                },
                None => { audio_open = false; Ok(()) }
            },
            Some(metadata) = metadata.recv() => signal.send(update_metadata(metadata)).await,
            _ = peer.socket.readable() => peer.receive(&mut rtc).await,
            _ = tokio::time::sleep_until(peer.wake(out.connected, connect_by).into()) => {
                if !out.connected && Instant::now() >= connect_by {
                    break Err(Failure::ConnectTimeout);
                }
                peer.input(Input::Timeout(Instant::now()), &mut rtc).await
            },
            _ = keepalive.tick() => keepalive.ping(signal).await,
        };
        if let Err(failure) = step.and_then(|()| out.take(rtc)) {
            break Err(failure);
        }
        if out.connected && !signals.connected.swap(true, Ordering::AcqRel) {
            info!(room = config.room, path = ?peer.path, "livekit: publishing");
            // The chain opens on the first keyframe after the connection, and the encoder is asked for it.
            signals.wanted.store(true, Ordering::Release);
            let _ = events.send(Event::Connected);
            let _ = events.send(Event::ViewerPresence(viewers.names()));
        }
        if std::mem::take(&mut out.keyframe) {
            signals.wanted.store(true, Ordering::Release);
            let _ = events.send(Event::KeyframeRequested);
        }
    };
    peer.close().await;
    result
}

fn update_metadata(metadata: String) -> signal_request::Message {
    signal_request::Message::UpdateMetadata(UpdateParticipantMetadata {
        metadata,
        ..Default::default()
    })
}

/// The next Opus packet; `None` once the channel is closed (or there is none).
async fn next_packet(audio: &mut Option<mpsc::Receiver<Opus>>) -> Option<Opus> {
    audio.as_mut()?.recv().await
}

/// One frame on `mid`, once the answer settled its payload type.
async fn write(
    peer: &mut Peer,
    mid: Mid,
    pt: Option<Pt>,
    time: MediaTime,
    data: Vec<u8>,
    rtc: &mut Vec<RtcEvent>,
) -> Result<(), Failure> {
    let (Some(pt), Some(writer)) = (pt, peer.rtc.writer(mid)) else {
        return Ok(());
    };
    writer
        .write(pt, Instant::now(), time, data)
        .map_err(|error| Failure::Session(error.to_string()))?;
    peer.drain(rtc).await
}

/// The offer: audio first when there is one, then video, both sendonly, their track ids the announced cids.
fn offer(
    rtc: &mut Rtc,
    audio: bool,
) -> Result<(String, SdpPendingOffer, Mid, Option<Mid>), Failure> {
    let mut change = rtc.sdp_api();
    let stream = Some("gravecord".to_owned());
    let audio_mid = audio.then(|| {
        change.add_media(
            MediaKind::Audio,
            Direction::SendOnly,
            stream.clone(),
            Some(AUDIO_CID.to_owned()),
            None,
        )
    });
    let video_mid = change.add_media(
        MediaKind::Video,
        Direction::SendOnly,
        stream,
        Some(VIDEO_CID.to_owned()),
        None,
    );
    let (offer, pending) = change
        .apply()
        .ok_or_else(|| Failure::Session("the offer could not be made".to_owned()))?;
    Ok((offer.to_sdp_string(), pending, video_mid, audio_mid))
}

fn accept(rtc: &mut Rtc, pending: SdpPendingOffer, sdp: &str) -> Result<(), Failure> {
    let answer = SdpAnswer::from_sdp_string(sdp)
        .map_err(|error| Failure::Session(format!("the answer is not SDP: {error}")))?;
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .map_err(|error| Failure::Session(format!("the answer could not be used: {error}")))
}

/// The payload type the answer left `codec` on `mid`.
fn settled(rtc: &mut Rtc, mid: Mid, codec: Codec) -> Result<Pt, Failure> {
    rtc.writer(mid)
        .and_then(|writer| {
            writer
                .payload_params()
                .find(|params| params.spec().codec == codec)
                .map(|params| params.pt())
        })
        .ok_or_else(|| Failure::Session(format!("the answer took no {codec:?} on {mid}")))
}

/// One watching session, from the token to the goodbye.
async fn subscribe(
    config: &SubscribeConfig,
    events: &mpsc::UnboundedSender<SubEvent>,
    keyframes: mpsc::UnboundedReceiver<()>,
    mut stopped: watch::Receiver<bool>,
) -> Result<(), Failure> {
    let mut refusal = None;
    let joined = join(
        &config.client,
        &config.base_url,
        &config.room,
        false,
        config.viewer.as_deref(),
        |status, reason| refusal = Some(Failure::Endpoint(format!("{status}: {reason}"))),
        &mut stopped,
    )
    .await?;
    let Some((mut signal, join)) = joined else {
        return refusal.map_or(Ok(()), Err);
    };
    let result = watching(events, keyframes, &mut signal, &join, stopped).await;
    signal.leave().await;
    result
}

async fn watching(
    events: &mpsc::UnboundedSender<SubEvent>,
    mut keyframes: mpsc::UnboundedReceiver<()>,
    signal: &mut Signal,
    join: &JoinResponse,
    mut stopped: watch::Receiver<bool>,
) -> Result<(), Failure> {
    let mut peer = Peer::open(viewer(), join).await?;
    let mut room = Room::default();
    let mut viewers = Viewers::new(join);
    for participant in &join.other_participants {
        room.update(participant);
    }
    let mut out = Out::default();
    let mut keepalive = Keepalive::new(join);
    // Set by the first offer: ICE and DTLS have their time from there.
    let mut connect_by = None;
    let mut told_connected = false;
    let result = loop {
        let mut rtc = Vec::new();
        let wake = peer.wake(
            out.connected,
            connect_by.unwrap_or_else(|| Instant::now() + Duration::from_secs(3_600)),
        );
        let step: Result<(), Failure> = tokio::select! {
            biased;
            _ = until_stopped(&mut stopped) => break Ok(()),
            message = signal.recv() => match message {
                Ok(message) => {
                    keepalive.heard();
                    match message {
                        signal_response::Message::Offer(offer) => {
                            room.offered = offer.mid_to_track_id.clone();
                            match answer(&mut peer.rtc, &offer.sdp) {
                                Ok(answer) => {
                                    let first = connect_by.is_none();
                                    connect_by.get_or_insert(Instant::now() + dc_whip::CONNECT_TIMEOUT);
                                    let mut sent = signal
                                        .send(signal_request::Message::Answer(signal::description("answer", answer)))
                                        .await;
                                    if first {
                                        for candidate in peer.candidates.clone() {
                                            sent = sent.and(
                                                signal.send(signal::trickle(&candidate, SignalTarget::Subscriber)).await,
                                            );
                                        }
                                    }
                                    sent
                                }
                                Err(failure) => Err(failure),
                            }
                        }
                        signal_response::Message::Trickle(trickle) if trickle.target() == SignalTarget::Subscriber => {
                            if let Some(candidate) = signal::candidate(&trickle) {
                                peer.rtc.add_remote_candidate(candidate);
                            }
                            Ok(())
                        }
                        signal_response::Message::Update(update) => {
                            for participant in &update.participants {
                                if room.update(participant) {
                                    let _ = events.send(SubEvent::PublisherLeft);
                                }
                            }
                            if !room.publisher_left
                                && let Some((before, after)) = viewers.update(&update.participants)
                            {
                                let _ = events.send(SubEvent::Viewers { before, after });
                            }
                            Ok(())
                        }
                        // The room closes when its publisher leaves: the live is over, not failed.
                        signal_response::Message::Leave(_) if room.publisher_left => break Ok(()),
                        signal_response::Message::Leave(leave) => break Err(signal::left(&leave)),
                        _ => Ok(()),
                    }
                    // A time goes in with every change from the signaling, not only a drain: str0m's ICE agent sends
                    // no check before its first timeout, and without one it would wait for the server's checks,
                    // which a NAT or a firewall in front of this machine never lets in.
                    .and(peer.input(Input::Timeout(Instant::now()), &mut rtc).await)
                }
                Err(failure) => break Err(failure),
            },
            _ = peer.socket.readable() => peer.receive(&mut rtc).await,
            _ = tokio::time::sleep_until(wake.into()) => {
                if !out.connected && connect_by.is_some_and(|by| Instant::now() >= by) {
                    break Err(Failure::ConnectTimeout);
                }
                peer.input(Input::Timeout(Instant::now()), &mut rtc).await
            },
            Some(()) = keyframes.recv() => {
                room.request_keyframes(&mut peer.rtc);
                peer.drain(&mut rtc).await
            },
            _ = keepalive.tick() => keepalive.ping(signal).await,
        };
        if let Err(failure) = step.and_then(|()| out.take(rtc)) {
            break Err(failure);
        }
        if out.connected && !told_connected {
            told_connected = true;
            info!(path = ?peer.path, "livekit: watching");
            let _ = events.send(SubEvent::Connected);
        }
        for data in std::mem::take(&mut out.media) {
            room.frame(&mut peer.rtc, data, events);
        }
    };
    peer.close().await;
    result
}

/// A viewer's engine. What the server offers: Opus, and the video track's own codec, H.264 (str0m's profiles, all in
/// packetization mode 1 among them) or VP8. The answer keeps this order, so H.264 is preferred when both are offered.
fn viewer() -> Rtc {
    Rtc::builder()
        .clear_codecs()
        .enable_opus(true, false)
        .enable_h264(true)
        .enable_vp8(true)
        .build(Instant::now())
}

/// Answers the server's offer.
fn answer(rtc: &mut Rtc, sdp: &str) -> Result<String, Failure> {
    let offer = SdpOffer::from_sdp_string(sdp)
        .map_err(|error| Failure::Session(format!("the offer is not SDP: {error}")))?;
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|error| Failure::Session(format!("the offer could not be taken: {error}")))?;
    Ok(answer.to_sdp_string())
}

/// Active viewers in a LiveKit room, excluding this connection and the publisher.
struct Viewers {
    own_sid: Option<String>,
    active: HashMap<String, Option<String>>,
}

impl Viewers {
    fn new(join: &JoinResponse) -> Self {
        let mut viewers = Self {
            own_sid: join.participant.as_ref().map(|participant| participant.sid.clone()),
            active: HashMap::new(),
        };
        viewers.update(&join.other_participants);
        viewers
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.active.values().flatten().cloned().collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    fn update(&mut self, participants: &[ParticipantInfo]) -> Option<(usize, usize)> {
        let before = self.active.len();
        for participant in participants {
            if participant.identity == PUBLISHER_IDENTITY
                || self.own_sid.as_ref() == Some(&participant.sid)
            {
                continue;
            }
            match participant.state() {
                participant_info::State::Active => {
                    // FockyTV assigns a random viewer identity and puts the username in the name claim.
                    // Controller sessions share the room but do not represent viewers.
                    let name = (!participant.identity.starts_with("controller-")
                        && !participant.name.is_empty())
                        .then(|| participant.name.to_ascii_lowercase());
                    self.active.insert(participant.sid.clone(), name);
                }
                participant_info::State::Disconnected => {
                    self.active.remove(&participant.sid);
                }
                _ => {}
            }
        }
        let after = self.active.len();
        (before != after).then_some((before, after))
    }
}

/// What a viewer knows of the room: whose each track is, and which track each line carries.
#[derive(Default)]
struct Room {
    /// Each published track by sid, with its participant's identity.
    tracks: HashMap<String, (String, TrackInfo)>,
    /// The last offer's own map of lines to track sids, when the server sent one.
    offered: HashMap<String, String>,
    /// The track each line was last told to carry.
    lines: HashMap<Mid, String>,
    publisher_left: bool,
}

impl Room {
    /// Takes a participant's news; true when it is the publisher leaving.
    fn update(&mut self, participant: &ParticipantInfo) -> bool {
        for track in &participant.tracks {
            self.tracks.insert(
                track.sid.clone(),
                (participant.identity.clone(), track.clone()),
            );
        }
        let left = participant.identity == PUBLISHER_IDENTITY
            && participant.state() == participant_info::State::Disconnected;
        if left && !self.publisher_left {
            self.publisher_left = true;
            return true;
        }
        false
    }

    /// The track sid a line carries: the offer's map, or the line's msid track id (LiveKit names a subscribed track
    /// `<participant sid>|<track sid> <track sid>`).
    fn track_of(&self, rtc: &Rtc, mid: Mid) -> Option<String> {
        self.offered
            .get(&mid.to_string())
            .cloned()
            .or_else(|| rtc.media(mid).map(|media| media.track_id().to_owned()))
            .filter(|sid| !sid.is_empty())
    }

    fn size(&self, sid: &str) -> Option<(u32, u32)> {
        self.tracks
            .get(sid)
            .map(|(_, track)| (track.width, track.height))
            .filter(|(width, height)| *width > 0 && *height > 0)
    }

    /// One frame for the owner, its track told first if it is new on its line.
    fn frame(
        &mut self,
        rtc: &mut Rtc,
        data: str0m::media::MediaData,
        events: &mpsc::UnboundedSender<SubEvent>,
    ) {
        let Some(sid) = self.track_of(rtc, data.mid) else {
            return;
        };
        let kind = rtc
            .media(data.mid)
            .map_or(MediaKind::Video, |media| media.kind());
        if self.lines.get(&data.mid) != Some(&sid) {
            self.lines.insert(data.mid, sid.clone());
            let participant = self
                .tracks
                .get(&sid)
                .map(|(who, _)| who.clone())
                .unwrap_or_default();
            let _ = events.send(SubEvent::Track {
                participant,
                sid: sid.clone(),
                kind,
                size: self.size(&sid),
            });
        }
        if kind == MediaKind::Audio {
            let _ = events.send(SubEvent::Audio {
                track: sid,
                rtp_time: data.time.numer(),
                opus: data.data.to_vec(),
            });
            return;
        }
        // A gap the retransmissions did not fill leaves the pictures after it undecodable until a keyframe.
        if !data.contiguous
            && let Some(mut writer) = rtc.writer(data.mid)
        {
            let _ = writer.request_keyframe(None, KeyframeRequestKind::Pli);
        }
        let (codec, keyframe) = match data.params.spec().codec {
            Codec::Vp8 => (VideoCodec::Vp8, vp8_keyframe(&data.data)),
            _ => (VideoCodec::H264, data.is_keyframe()),
        };
        let _ = events.send(SubEvent::Video {
            size: self.size(&sid),
            track: sid,
            codec,
            keyframe,
            rtp_time: data.time.numer(),
            data: data.data.to_vec(),
        });
    }

    /// A PLI on every line that carries video.
    fn request_keyframes(&self, rtc: &mut Rtc) {
        for mid in self.lines.keys() {
            if rtc
                .media(*mid)
                .is_some_and(|media| media.kind() == MediaKind::Video)
                && let Some(mut writer) = rtc.writer(*mid)
            {
                let _ = writer.request_keyframe(None, KeyframeRequestKind::Pli);
            }
        }
    }
}

/// Whether a whole VP8 frame is a keyframe: bit 0 of its frame tag is 0 on one (RFC 6386, 9.1).
fn vp8_keyframe(frame: &[u8]) -> bool {
    frame.first().is_some_and(|tag| tag & 1 == 0)
}

/// What the engine's events amount to for the session.
#[derive(Default)]
struct Out {
    connected: bool,
    keyframe: bool,
    media: Vec<str0m::media::MediaData>,
}

impl Out {
    fn take(&mut self, events: Vec<RtcEvent>) -> Result<(), Failure> {
        for event in events {
            match event {
                RtcEvent::Connected => self.connected = true,
                RtcEvent::KeyframeRequest(_) => self.keyframe = true,
                RtcEvent::MediaData(data) => self.media.push(data),
                RtcEvent::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                    return Err(Failure::Disconnected);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// The signaling's keepalive: a ping every `ping_interval`, and the session given up when the server has said
/// nothing for `ping_timeout`.
struct Keepalive {
    every: Option<tokio::time::Interval>,
    timeout: Duration,
    heard: Instant,
}

impl Keepalive {
    fn new(join: &JoinResponse) -> Self {
        let every = u64::try_from(join.ping_interval)
            .ok()
            .filter(|seconds| *seconds > 0)
            .map(|seconds| tokio::time::interval(Duration::from_secs(seconds)));
        let timeout = u64::try_from(join.ping_timeout)
            .ok()
            .filter(|seconds| *seconds > 0)
            .unwrap_or(30);
        Self {
            every,
            timeout: Duration::from_secs(timeout),
            heard: Instant::now(),
        }
    }

    fn heard(&mut self) {
        self.heard = Instant::now();
    }

    async fn tick(&mut self) {
        match &mut self.every {
            Some(every) => {
                every.tick().await;
            }
            None => std::future::pending().await,
        }
    }

    /// Both pings, the legacy one and the one with the round trip: the server answers whichever it knows.
    async fn ping(&self, signal: &mut Signal) -> Result<(), Failure> {
        if self.heard.elapsed() > self.timeout {
            return Err(Failure::Endpoint("the signaling went silent".to_owned()));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as i64);
        signal.send(signal_request::Message::Ping(now)).await?;
        signal
            .send(signal_request::Message::PingReq(livekit_protocol::Ping {
                timestamp: now,
                rtt: 0,
            }))
            .await
    }
}

/// The publisher's two clocks.
#[derive(Default)]
struct Clock {
    /// The last picture's timestamp, to measure the next step from.
    last: Option<u32>,
    /// The video clock in 90 kHz ticks, kept past the encoder's 32 bits.
    ticks: u64,
    /// Audio written so far, in 48 kHz samples.
    samples: u64,
}

impl Clock {
    fn video(&mut self, timestamp: u32) -> MediaTime {
        if let Some(last) = self.last.replace(timestamp) {
            self.ticks += u64::from(timestamp.wrapping_sub(last));
        }
        MediaTime::from_90khz(self.ticks)
    }

    fn audio(&self) -> MediaTime {
        MediaTime::new(self.samples, Frequency::FORTY_EIGHT_KHZ)
    }

    fn advance_audio(&mut self, duration: Duration) {
        self.samples += (duration.as_micros() * 48 / 1_000) as u64;
    }
}

/// One peer connection: its socket, its candidates and its engine.
struct Peer {
    socket: UdpSocket,
    /// The socket's own address, on every interface: a datagram is said to have arrived on the interface that
    /// routes to its sender.
    local: SocketAddr,
    routes: HashMap<SocketAddr, SocketAddr>,
    buffer: Vec<u8>,
    rtc: Rtc,
    candidates: Vec<Candidate>,
    /// When the engine next wants to be woken: its last [`Output::Timeout`].
    wake: Option<Instant>,
    /// The last datagram's way in, ours and the server's: once connected, the pair ICE settled on.
    path: Option<(SocketAddr, SocketAddr)>,
}

impl Peer {
    /// Binds a socket on every interface and gives `rtc` its candidates: a host candidate per running IPv4
    /// interface, and the server-reflexive one when a STUN server answers in time.
    async fn open(mut rtc: Rtc, join: &JoinResponse) -> Result<Self, Failure> {
        let socket_error = |error: std::io::Error| Failure::Socket(error.to_string());
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .map_err(socket_error)?;
        let local = socket.local_addr().map_err(socket_error)?;
        let stun = signal::stun_servers(join);
        let stun: Vec<&str> = if stun.is_empty() {
            dc_whip::STUN_SERVERS.to_vec()
        } else {
            stun.iter().map(String::as_str).collect()
        };
        // Nothing but the STUN servers' replies reaches the socket before the media loop takes it over.
        let reflexive = dc_whip::reflexive(&socket, &stun).await;
        let mut candidates: Vec<Candidate> = dc_whip::host_addresses()
            .into_iter()
            .filter_map(|ip| Candidate::host(SocketAddr::new(ip.into(), local.port()), "udp").ok())
            .collect();
        if let Some((public, base)) = reflexive
            && let Ok(candidate) = Candidate::server_reflexive(public, base, "udp")
        {
            candidates.push(candidate);
        }
        if candidates.is_empty() {
            return Err(Failure::Socket("no local address to offer".to_owned()));
        }
        for candidate in &candidates {
            debug!(candidate = %candidate.to_sdp_string(), "livekit: local candidate");
            rtc.add_local_candidate(candidate.clone());
        }
        Ok(Self {
            socket,
            local,
            routes: HashMap::new(),
            buffer: vec![0; DATAGRAM],
            rtc,
            candidates,
            wake: None,
            path: None,
        })
    }

    /// When the loop must next wake: the engine's deadline, or the connection's.
    fn wake(&self, connected: bool, connect_by: Instant) -> Instant {
        match (self.wake, connected) {
            (Some(wake), true) => wake,
            (Some(wake), false) => wake.min(connect_by),
            (None, false) => connect_by,
            (None, true) => Instant::now() + Duration::from_secs(86_400),
        }
    }

    /// One input to the engine, and then everything the engine has to say about it.
    async fn input(&mut self, input: Input<'_>, events: &mut Vec<RtcEvent>) -> Result<(), Failure> {
        self.rtc
            .handle_input(input)
            .map_err(|error| Failure::Session(error.to_string()))?;
        self.drain(events).await
    }

    /// Everything the socket has, one datagram at a time.
    async fn receive(&mut self, events: &mut Vec<RtcEvent>) -> Result<(), Failure> {
        for _ in 0..DATAGRAMS_AT_ONCE {
            let (length, source) = match self.socket.try_recv_from(&mut self.buffer) {
                Ok(received) => received,
                Err(error) if dc_whip::nothing_arrived(&error) => {
                    // A complaint (Windows' ICMP errors for a candidate that is not there) is given a moment, so one
                    // that comes back at once is not spun on.
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        debug!("livekit: the media socket said: {error}");
                        tokio::time::sleep(dc_whip::SOCKET_COMPLAINT_PAUSE).await;
                    }
                    return Ok(());
                }
                Err(error) => {
                    return Err(Failure::Session(format!(
                        "the media socket failed: {error}"
                    )));
                }
            };
            // A datagram that is none of STUN, DTLS, RTP or RTCP (a late public STUN reply) is no business of the
            // engine's.
            let Ok(contents) = (&self.buffer[..length]).try_into() else {
                continue;
            };
            let destination = dc_whip::arrived_at(self.local, source, &mut self.routes);
            self.path = Some((destination, source));
            let receive = Receive {
                proto: Protocol::Udp,
                source,
                destination,
                contents,
            };
            self.rtc
                .handle_input(Input::Receive(Instant::now(), receive))
                .map_err(|error| Failure::Session(error.to_string()))?;
            self.drain(events).await?;
        }
        Ok(())
    }

    /// Sends what the engine has to send and takes its events, until it names its next deadline.
    async fn drain(&mut self, events: &mut Vec<RtcEvent>) -> Result<(), Failure> {
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(wake)) => {
                    self.wake = Some(wake);
                    return Ok(());
                }
                Ok(Output::Transmit(transmit)) => {
                    // A datagram the system would not send is lost, as one the network drops: ICE and the
                    // retransmissions deal with it.
                    if let Err(error) = self
                        .socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await
                    {
                        debug!(to = %transmit.destination, "livekit: a datagram could not be sent: {error}");
                    }
                }
                Ok(Output::Event(event)) => events.push(event),
                Err(error) => {
                    warn!("livekit: the engine failed: {error}");
                    return Err(Failure::Session(error.to_string()));
                }
            }
        }
    }

    /// Says goodbye, and gives the server [`CLOSE_TIMEOUT`] to take it.
    async fn close(&mut self) {
        if self.rtc.close().is_err() {
            return;
        }
        let by = Instant::now() + CLOSE_TIMEOUT;
        while self.rtc.is_alive() {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(wake)) if wake > by => break,
                Ok(Output::Timeout(wake)) => {
                    tokio::time::sleep_until(wake.into()).await;
                    if self
                        .rtc
                        .handle_input(Input::Timeout(Instant::now()))
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Output::Transmit(transmit)) => {
                    let _ = self
                        .socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await;
                }
                Ok(Output::Event(_)) => {}
                Err(_) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_direct_subscriber_receives_camera_video_from_the_publisher() {
        use openh264::{OpenH264API, encoder::{Encoder, EncoderConfig}, formats::YUVSlices};
        use tokio::sync::oneshot;

        let (offer, offered) = oneshot::channel();
        let (answer, answered) = oneshot::channel();
        let (watching, mut watched) = mpsc::unbounded_channel();
        let viewer = Subscriber::direct(
            tokio::runtime::Handle::current(), DirectConfig::CAMERA, offer, answered, watching,
        );
        let offer = tokio::time::timeout(Duration::from_secs(5), offered).await.unwrap().unwrap();
        assert!(offer.contains("a=recvonly") && offer.contains("a=candidate:"));
        assert!(!offer.contains("m=audio"));
        let (publishing, mut published) = mpsc::unbounded_channel();
        let (sdp, publisher) = dc_whip::Publisher::answer(
            &offer, "camera test".to_owned(), None, publishing,
        ).await.unwrap();
        answer.send(sdp).unwrap();
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                match published.recv().await.expect("publisher event") {
                    dc_whip::Event::Connected { .. } => break,
                    other => panic!("publisher failed before connecting: {other:?}"),
                }
            }
        }).await.unwrap();
        let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).unwrap();
        let y = [48u8; 32 * 32];
        let uv = [128u8; 16 * 16];
        let picture = YUVSlices::new((&y, &uv, &uv), (32, 32), (32, 16, 16));
        let encoded = encoder.encode(&picture).unwrap().to_vec();
        assert!(publisher.video(VideoFrame { data: encoded, timestamp: 0, keyframe: true }));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match watched.recv().await.expect("viewer event") {
                    SubEvent::Video { codec: VideoCodec::H264, keyframe: true, data, .. } => {
                        assert!(!data.is_empty());
                        break;
                    }
                    SubEvent::Connected | SubEvent::Track { .. } => {}
                    other => panic!("unexpected camera event: {other:?}"),
                }
            }
        }).await.unwrap();
        viewer.stop().await;
    }

    #[test]
    fn viewer_changes_count_active_peers_once_and_exclude_our_connection() {
        use participant_info::State;
        let participant = |identity: &str, state: State| ParticipantInfo {
            sid: identity.to_owned(),
            identity: identity.to_owned(),
            state: state as i32,
            ..Default::default()
        };
        let mut existing = participant("viewer-existing", State::Active);
        existing.name = "Alice".to_owned();
        let own = participant("us", State::Active);
        let mut viewers = Viewers::new(&JoinResponse {
            participant: Some(own.clone()),
            other_participants: vec![existing.clone()],
            ..Default::default()
        });
        assert_eq!(viewers.names(), ["alice"]);
        assert_eq!(viewers.update(&[existing, own, participant(PUBLISHER_IDENTITY, State::Active)]), None);
        assert_eq!(viewers.update(&[participant("new", State::Joining)]), None);
        assert_eq!(viewers.update(&[participant("new", State::Active)]), Some((1, 2)));
        assert_eq!(viewers.update(&[participant("new", State::Active)]), None);
        assert_eq!(viewers.update(&[participant("new", State::Disconnected)]), Some((2, 1)));

        let mut controller = participant("controller-1", State::Active);
        controller.name = "Bob".to_owned();
        viewers.update(&[controller]);
        assert_eq!(viewers.names(), ["alice"]);
        viewers.update(&[participant("viewer-existing", State::Disconnected)]);
        assert!(viewers.names().is_empty());
    }

    #[test]
    fn the_offer_names_the_announced_tracks() {
        let mut rtc = dc_whip::codecs(true, None);
        rtc.add_local_candidate(
            Candidate::host("192.168.1.20:5000".parse().unwrap(), "udp").unwrap(),
        );
        let (sdp, _, _, audio) = offer(&mut rtc, true).unwrap();
        assert!(audio.is_some());
        assert!(
            sdp.contains(&format!("a=msid:gravecord {AUDIO_CID}")),
            "{sdp}"
        );
        assert!(
            sdp.contains(&format!("a=msid:gravecord {VIDEO_CID}")),
            "{sdp}"
        );
        assert!(
            sdp.contains("profile-level-id=42e01f") && sdp.contains("packetization-mode=1"),
            "{sdp}"
        );
        assert!(
            sdp.contains("stereo=1") && sdp.contains("sprop-stereo=1"),
            "{sdp}"
        );
        assert_eq!(sdp.matches("a=sendonly").count(), 2, "{sdp}");
    }

    /// The video line's payload types in the answer to a server's offer of `codecs`, by name, in the answer's order.
    fn answered(codecs: &[Codec]) -> Vec<String> {
        let mut server = Rtc::builder().clear_codecs();
        for codec in codecs {
            server = match codec {
                Codec::Vp8 => server.enable_vp8(true),
                _ => server.enable_h264(true),
            };
        }
        let mut server = server.build(Instant::now());
        server.add_local_candidate(Candidate::host("192.168.1.20:5000".parse().unwrap(), "udp").unwrap());
        let mut change = server.sdp_api();
        change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
        let (offer, _) = change.apply().unwrap();
        let sdp = answer(&mut viewer(), &offer.to_sdp_string()).unwrap();
        let line = sdp.lines().find(|line| line.starts_with("m=video")).unwrap();
        line.split(' ')
            .skip(3)
            .filter_map(|pt| {
                let rtpmap = format!("a=rtpmap:{pt} ");
                let name = sdp.lines().find_map(|line| line.strip_prefix(&rtpmap))?;
                Some(name.split('/').next()?.to_owned())
            })
            .filter(|name| name != "rtx")
            .collect()
    }

    #[test]
    fn the_viewer_takes_vp8_and_prefers_h264() {
        let both = answered(&[Codec::Vp8, Codec::H264]);
        assert_eq!(both.first().map(String::as_str), Some("H264"), "{both:?}");
        assert!(both.iter().any(|name| name == "VP8"), "{both:?}");
        assert_eq!(answered(&[Codec::Vp8]), ["VP8"]);
    }

    #[test]
    fn a_vp8_keyframe_is_told_by_its_frame_tag() {
        // A keyframe's tag and start code (9d 01 2a), and a delta's tag.
        assert!(vp8_keyframe(&[0x50, 0x0f, 0x00, 0x9d, 0x01, 0x2a]));
        assert!(!vp8_keyframe(&[0x51, 0x07, 0x00]));
        assert!(!vp8_keyframe(&[]));
    }

    #[test]
    fn the_audio_clock_moves_by_each_packet_s_duration() {
        let mut clock = Clock::default();
        clock.advance_audio(Duration::from_millis(20));
        clock.advance_audio(Duration::from_millis(10));
        assert_eq!(clock.audio().numer(), 1_440);
        assert_eq!(clock.video(u32::MAX - 1_499).numer(), 0);
        assert_eq!(
            clock.video(1_500).numer(),
            3_000,
            "the 32-bit clock wraps, this one does not"
        );
    }

    #[test]
    fn the_publisher_leaving_is_told_once() {
        let mut room = Room::default();
        let mut publisher = ParticipantInfo {
            identity: PUBLISHER_IDENTITY.to_owned(),
            tracks: vec![TrackInfo {
                sid: "TR_1".to_owned(),
                width: 1280,
                height: 720,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(!room.update(&publisher));
        assert_eq!(room.size("TR_1"), Some((1280, 720)));
        publisher.state = participant_info::State::Disconnected as i32;
        assert!(room.update(&publisher));
        assert!(!room.update(&publisher));
    }
}
