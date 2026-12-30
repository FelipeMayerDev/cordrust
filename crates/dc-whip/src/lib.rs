//! Publishing one H.264 video track and one Opus audio track to a WHIP endpoint (RFC 9725), and ending the session.
//!
//! The WebRTC underneath (ICE, DTLS, SRTP, the H.264 and Opus packetization, NACK and the RTCP the endpoint sends
//! back) is str0m, a sans-io implementation: it opens no socket and starts no thread. A [`Publisher`] binds one UDP
//! socket and drives one str0m instance from a single Tokio task, by str0m's rule that every change to the instance is
//! followed by a complete drain of its output.
//!
//! A session is three calls on the endpoint's HTTP API:
//!
//! 1. `POST <endpoint>` with the offer: one video line and, with [`Config::audio`], one audio line before it, both
//!    sendonly, the host candidate inside (nothing trickles after the offer). `201 Created` carries the answer and the
//!    session's address in `Location`.
//! 2. The media, until the handle is stopped or dropped, the endpoint goes silent, or the engine fails.
//! 3. `DELETE <Location>`.
//!
//! What leaves this machine goes to the endpoint's own host only. The HTTP client is the caller's ([`Config::client`]):
//! gravecord hands in the one without its pinned header set, so nothing of a Discord identity travels with it.
//!
//! [`Publisher::answer`] is the same session without an endpoint: a viewer's own offer (recvonly, its candidates
//! inside) is answered here, and the same pictures and sound go straight to it. The answer carries a host candidate
//! for each IPv4 interface and, when a public STUN server answers in time, the server-reflexive one; the media loop,
//! the handle and the events are the publisher's.
//!
//! The codec set ([`codecs`]) and the pieces of the media socket ([`host_addresses`], [`reflexive`], [`arrived_at`],
//! [`nothing_arrived`]) are public for `dc-livekit`, whose peer connections are made the same way.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, LOCATION};
use str0m::bwe::Bitrate;
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::{Codec, FormatParams};
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::channel::ChannelId;
use str0m::{Candidate, Event as RtcEvent, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use url::Url;

/// How long ICE and DTLS have to take once the answer is in, unless [`Config::connecting_within`] says otherwise.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the endpoint has to take the goodbye (RTCP BYE, DTLS close_notify) after the session is closed.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
/// Each HTTP call of the session, the POST and the DELETE, has this long whatever the client's own timeouts say.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// Pictures waiting for the publisher. A full queue drops the picture, and the chain restarts from a keyframe.
const VIDEO_QUEUE: usize = 2;
/// Opus packets waiting for the publisher.
const AUDIO_QUEUE: usize = 32;
/// One Opus packet: 20 ms of 48 kHz audio.
pub const OPUS_FRAME_SAMPLES: u64 = 960;
/// The offer's H.264: constrained baseline in packetization mode 1, on the payload types str0m gives it by default
/// (108, retransmissions on 109). Every WebRTC receiver takes this profile whatever the encoder really sends: the
/// bitstream says its own profile, and a receiver decodes from that.
const H264_PT: u8 = 108;
const H264_RTX_PT: u8 = 109;
const H264_PROFILE: u32 = 0x42e01f;
/// The offer's Opus, on str0m's own payload type. The stream audio is mixed and encoded in stereo, so the
/// configuration announces it: `stereo=1` tells the receiver to decode two channels, `sprop-stereo=1` is the
/// sender's hint. Without them LiveKit's ingress files the track as mono and viewers hear half the mix.
const OPUS_PT: u8 = 111;
/// Datagrams are cut off here, as in str0m's own examples.
const DATAGRAM: usize = 2000;
/// How many datagrams one wake of the socket takes before the loop looks at everything else again.
const DATAGRAMS_AT_ONCE: usize = 64;
/// The public STUN servers a P2P answer learns its public address from, the first to answer winning. They are the
/// ones the viewers' own offers use.
pub const STUN_SERVERS: [&str; 2] = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"];
/// How long a P2P answer waits for its public address: without one it still works on a LAN.
const STUN_TIMEOUT: Duration = Duration::from_millis(1_500);
/// How often a session logs what it has sent.
const REPORT_EVERY: Duration = Duration::from_secs(10);

/// One encoded picture: an H.264 access unit in Annex B form, as the encoders hand it over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub data: Vec<u8>,
    /// An IDR picture: a viewer can start decoding here.
    pub keyframe: bool,
    /// 90 kHz ticks since the capture started, wrapping like an RTP timestamp.
    pub timestamp: u32,
}

/// What a session needs from the caller.
#[derive(Debug)]
pub struct Config {
    /// The address the offer is POSTed to: `https://…/api/livekit/whip` on FockyTV.
    pub endpoint: String,
    /// The session's bearer, on the POST and on the DELETE.
    pub bearer: String,
    /// The client both HTTP calls go through. The caller's, so it carries the headers the caller chose.
    pub client: reqwest::Client,
    /// An Opus audio line beside the video.
    pub audio: bool,
    /// Bits a second the endpoint's feedback starts from: the pacer opens at twice it. `None` sends unpaced, every
    /// picture's packets back to back.
    pub initial_bitrate: Option<u64>,
    /// How long ICE and DTLS may take once the answer is in.
    pub connect_timeout: Duration,
}

impl Config {
    /// Video and audio, unpaced, [`CONNECT_TIMEOUT`] to connect.
    pub fn new(
        endpoint: impl Into<String>,
        bearer: impl Into<String>,
        client: reqwest::Client,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            bearer: bearer.into(),
            client,
            audio: true,
            initial_bitrate: None,
            connect_timeout: CONNECT_TIMEOUT,
        }
    }

    /// ICE and DTLS have this long once the answer is in.
    pub fn connecting_within(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Without the audio line.
    pub fn without_audio(mut self) -> Self {
        self.audio = false;
        self
    }

    /// Paced from `bits` a second, and steered by the endpoint's feedback from there.
    pub fn paced_from(mut self, bits: u64) -> Self {
        self.initial_bitrate = Some(bits);
        self
    }
}

/// What becomes of a session. Each arrives once, and every session ends with [`Event::Ended`]: whatever came before
/// it, a session that connected ([`Event::Connected`]), was refused ([`Event::Refused`]) or failed
/// ([`Event::Failed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// ICE and DTLS are up: media written from now on goes out. `location` is the session's address.
    Connected { location: String },
    /// The viewer's data channel is open ([`Handle::control`]). Only a viewer that offered one has it.
    ControlOpen,
    /// A message from the viewer, over its data channel. Any number of these arrive.
    Control(Vec<u8>),
    /// The endpoint understood the offer and would not take it: its status and its reason.
    Refused { status: u16, reason: String },
    /// The session did not come up, or fell once it was up.
    Failed(Failure),
    /// The session is over. `released` is whether the endpoint let it go (2xx, or 404: it had none left); false when
    /// there never was one, or when it could not be told.
    Ended { released: bool },
}

/// Why a session did not carry media.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// No ICE connection and DTLS within [`CONNECT_TIMEOUT`].
    ConnectTimeout,
    /// ICE gave the endpoint up: it stopped answering the session's checks for some twenty seconds. That is a fall,
    /// not a stutter; a stutter is absorbed before this.
    Disconnected,
    /// The endpoint could not be reached, or its `201` was not an answer a session can be made of.
    Endpoint(String),
    /// The UDP socket for the media, or a local address to put in the offer, could not be had.
    Socket(String),
    /// The WebRTC engine refused something: the answer, an input, its own output.
    Session(String),
}

/// A running session's sending end, shared between the capture that feeds it and the owner that ends it.
///
/// The session ends when the handle is stopped, or when the last reference to it is dropped.
pub struct Handle {
    control: mpsc::Sender<Vec<u8>>,
    video: mpsc::Sender<VideoFrame>,
    audio: Option<mpsc::Sender<Box<[u8]>>>,
    signals: Arc<Signals>,
    stop: watch::Sender<bool>,
    done: watch::Receiver<bool>,
}

/// What the two sides tell each other. The publisher never clears `wanted`, and no handle ever clears `dropped`.
#[derive(Default)]
struct Signals {
    /// A keyframe is wanted from the encoder: the endpoint asked for one, the session just came up, or the chain
    /// broke.
    wanted: AtomicBool,
    /// The timestamp of the last picture dropped on the way in, until a keyframe after it has gone out.
    dropped: Mutex<Option<u32>>,
    /// The session took the endpoint's answer and the media is going.
    connected: AtomicBool,
}

impl Signals {
    /// Whether `timestamp` is the picture of a break or one after it. The clock wraps: a step of less than half the
    /// range is a step forward.
    fn after_drop(&self, timestamp: u32) -> bool {
        self.dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|at| timestamp.wrapping_sub(at) < 0x8000_0000)
    }

    /// A picture was dropped here.
    fn dropped(&self, at: u32) {
        *self
            .dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
    }

    /// A keyframe after the break went out: the chain is whole again.
    fn repaired(&self) {
        *self
            .dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

impl Handle {
    /// Queues one picture. `false` when the publisher is behind and the picture was dropped: the pictures after it
    /// are held back until a keyframe, and the encoder is asked for one.
    pub fn video(&self, frame: VideoFrame) -> bool {
        let at = frame.timestamp;
        let taken = self.video.try_send(frame).is_ok();
        if !taken {
            self.signals.dropped(at);
        }
        taken
    }

    /// Queues one Opus packet: [`OPUS_FRAME_SAMPLES`] at 48 kHz. The publisher's audio clock moves only on a packet
    /// it takes, so what follows stays in time after a dropped one.
    pub fn audio(&self, packet: Box<[u8]>) -> bool {
        self.audio
            .as_ref()
            .is_none_or(|audio| audio.try_send(packet).is_ok())
    }

    /// Queues one message for the viewer's data channel. It is lost when there is none, or no room in it.
    pub fn control(&self, message: Vec<u8>) -> bool {
        self.control.try_send(message).is_ok()
    }

    /// Whether the session took the endpoint's answer and the media is going. Before that, what a feed queues stays
    /// in its queue, and a quiet line is better left alone than filled.
    pub fn connected(&self) -> bool {
        self.signals.connected.load(Ordering::Acquire)
    }

    /// Whether a keyframe is wanted since the last call.
    pub fn take_keyframe_request(&self) -> bool {
        self.signals.wanted.swap(false, Ordering::AcqRel)
    }

    /// Ends the session, and returns once the endpoint has been told or has failed to be.
    pub async fn stop(&self) {
        self.stop.send_replace(true);
        // The publisher answers on `done` however its session ended, and already has if it ended early.
        let mut done = self.done.clone();
        while !*done.borrow_and_update() {
            if done.changed().await.is_err() {
                break;
            }
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // The publisher task outlives its handles; without this it would run until the endpoint went away.
        self.stop
            .send_if_modified(|stop| !std::mem::replace(stop, true));
    }
}

/// Starts sessions.
pub struct Publisher;

impl Publisher {
    /// Starts a session on `config` and returns its sending end. What becomes of the session arrives on `events`; so
    /// do the calls that can fail at once (binding the socket, the POST).
    pub fn start(
        on: tokio::runtime::Handle,
        config: Config,
        events: mpsc::UnboundedSender<Event>,
    ) -> Arc<Handle> {
        let (handle, feed) = feed(config.audio);
        on.spawn(run(config, events, feed));
        handle
    }

    /// Answers a viewer's own offer, peer to peer: no endpoint, no HTTP. The offer is complete (recvonly lines, its
    /// candidates inside); the answer returned is too, so nothing trickles after it. `label` names the session in the
    /// logs and in [`Event::Connected`]; `initial_bitrate` paces it as [`Config::paced_from`] does. What becomes of
    /// the session arrives on `events` as a publisher's does, ending with [`Event::Ended`] (never `released`: there is
    /// nothing to release). An `Err` is an offer no session can be made of, or no socket.
    pub async fn answer(
        offer: &str,
        label: String,
        initial_bitrate: Option<u64>,
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<(String, Arc<Handle>), Failure> {
        answer_on(
            offer,
            label,
            initial_bitrate,
            events,
            &host_addresses(),
            &STUN_SERVERS,
        )
        .await
    }
}

/// Messages waiting for the data channel.
const CONTROL_QUEUE: usize = 64;

/// The publisher's end of a [`Handle`].
struct Feed {
    control: mpsc::Receiver<Vec<u8>>,
    video: mpsc::Receiver<VideoFrame>,
    audio: Option<mpsc::Receiver<Box<[u8]>>>,
    signals: Arc<Signals>,
    stopped: watch::Receiver<bool>,
    finished: watch::Sender<bool>,
}

/// A handle, and the publisher's end of it.
fn feed(audio: bool) -> (Arc<Handle>, Feed) {
    let (control, control_rx) = mpsc::channel(CONTROL_QUEUE);
    let (video, video_rx) = mpsc::channel(VIDEO_QUEUE);
    let (audio, audio_rx) = audio.then(|| mpsc::channel(AUDIO_QUEUE)).unzip();
    let signals = Arc::new(Signals::default());
    let (stop, stopped) = watch::channel(false);
    let (finished, done) = watch::channel(false);
    let handle = Arc::new(Handle {
        control,
        video,
        audio,
        signals: signals.clone(),
        stop,
        done,
    });
    let feed = Feed {
        control: control_rx,
        video: video_rx,
        audio: audio_rx,
        signals,
        stopped,
        finished,
    };
    (handle, feed)
}

/// [`Publisher::answer`] on the given interface addresses and STUN servers.
async fn answer_on(
    offer: &str,
    label: String,
    initial_bitrate: Option<u64>,
    events: mpsc::UnboundedSender<Event>,
    hosts: &[Ipv4Addr],
    stun: &[&str],
) -> Result<(String, Arc<Handle>), Failure> {
    let (mut media, answer) = Media::answering(offer, initial_bitrate, hosts, stun).await?;
    let (handle, feed) = feed(media.engine.audio.is_some());
    tokio::spawn(async move {
        let Feed {
            control,
            video,
            audio,
            signals,
            stopped,
            finished,
        } = feed;
        let failure = media
            .carry(&events, &signals, &label, control, video, audio, stopped)
            .await;
        media.close().await;
        info!(location = label, bytes = media.engine.sent, ?failure, "whip: P2P session over");
        let released = false;
        end(&events, Outcome { released, failure }, &finished);
    });
    Ok((answer, handle))
}

/// How one session ended for its owner.
struct Outcome {
    /// The endpoint let the session go, or had none left.
    released: bool,
    /// Why the media stopped before it was asked to.
    failure: Option<Failure>,
}

async fn run(config: Config, events: mpsc::UnboundedSender<Event>, feed: Feed) {
    let Feed {
        control,
        video,
        audio,
        signals,
        stopped,
        finished,
    } = feed;
    let outcome = session(&config, &events, control, video, audio, &signals, stopped).await;
    end(&events, outcome, &finished);
}

/// The last word of a session: its failure if it had one, its end, and the sign `stop` waits on.
fn end(events: &mpsc::UnboundedSender<Event>, outcome: Outcome, finished: &watch::Sender<bool>) {
    if let Some(failure) = outcome.failure {
        let _ = events.send(Event::Failed(failure));
    }
    let _ = events.send(Event::Ended {
        released: outcome.released,
    });
    // `stop` waits on this, whatever became of the session.
    let _ = finished.send(true);
}

/// One session: the socket, the offer and its answer, the media, the release. Never fails: what goes wrong is told on
/// `events`, and a session the endpoint opened is always released.
async fn session(
    config: &Config,
    events: &mpsc::UnboundedSender<Event>,
    control: mpsc::Receiver<Vec<u8>>,
    video: mpsc::Receiver<VideoFrame>,
    audio: Option<mpsc::Receiver<Box<[u8]>>>,
    signals: &Signals,
    stopped: watch::Receiver<bool>,
) -> Outcome {
    let no_session = Outcome {
        released: false,
        failure: None,
    };
    let mut media = match Media::open(config).await {
        Ok(opened) => opened,
        Err(failure) => {
            let _ = events.send(Event::Failed(failure));
            return no_session;
        }
    };
    let Answer { sdp, location } =
        match post_offer(&config.client, config, &media.engine.offer).await {
            Ok(answer) => answer,
            Err(refusal) => {
                let _ = events.send(refusal.into_event());
                return no_session;
            }
        };
    // From here on the endpoint holds a session, whatever goes wrong with it below.
    debug!(%location, "whip: session opened");
    let failure = match media.engine.accept(sdp) {
        Ok(()) => {
            media
                .carry(events, signals, &location, control, video, audio, stopped)
                .await
        }
        Err(error) => {
            warn!("whip: the endpoint's answer could not be used: {error}");
            Some(Failure::Session(error))
        }
    };
    media.close().await;
    Outcome {
        released: release(&config.client, &location, &config.bearer).await,
        failure,
    }
}

/// The endpoint's answer to the offer: its SDP and the session's address.
struct Answer {
    sdp: String,
    location: String,
}

/// Why the offer did not become a session.
enum Refusal {
    /// The endpoint answered, and not with a `201`.
    Answered { status: u16, reason: String },
    /// No answer a session can be made of: the endpoint could not be reached, it timed out, or its `201` had no
    /// usable answer.
    NoSession(String),
}

impl Refusal {
    fn into_event(self) -> Event {
        match self {
            Self::Answered { status, reason } => Event::Refused { status, reason },
            Self::NoSession(reason) => Event::Failed(Failure::Endpoint(reason)),
        }
    }
}

/// `POST <endpoint>` with the offer.
async fn post_offer(
    client: &reqwest::Client,
    config: &Config,
    offer: &str,
) -> Result<Answer, Refusal> {
    let call = async {
        client
            .post(&config.endpoint)
            .header(AUTHORIZATION, format!("Bearer {}", config.bearer))
            .header(CONTENT_TYPE, "application/sdp")
            .body(offer.to_owned())
            .send()
            .await
    };
    let response = timed(call, "the endpoint did not answer the offer in time")
        .await
        .map_err(Refusal::NoSession)?;
    let status = response.status().as_u16();
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = read(response).await?;
    debug!(status, "whip: the offer is answered");
    if status != 201 {
        return Err(Refusal::Answered {
            status,
            reason: body.chars().take(300).collect(),
        });
    }
    let location =
        location.ok_or_else(|| Refusal::NoSession("the 201 names no session".to_owned()))?;
    let location = session_url(&config.endpoint, &location).map_err(Refusal::NoSession)?;
    Ok(Answer {
        sdp: body,
        location,
    })
}

/// `DELETE <location>`: whether the endpoint let the session go, or had none left.
async fn release(client: &reqwest::Client, location: &str, bearer: &str) -> bool {
    let call = async {
        client
            .delete(location)
            .header(AUTHORIZATION, format!("Bearer {bearer}"))
            .send()
            .await
    };
    match timed(call, "timed out").await {
        Ok(response) => {
            let status = response.status().as_u16();
            debug!(status, "whip: the session is released");
            (200..300).contains(&status) || status == 404
        }
        Err(reason) => {
            warn!("whip: the session could not be released: {reason}");
            false
        }
    }
}

/// An HTTP call with [`HTTP_TIMEOUT`] to answer. A failure keeps only its class, never the address: some endpoints
/// carry a secret in their query.
async fn timed<T>(
    call: impl std::future::Future<Output = Result<T, reqwest::Error>>,
    on_timeout: &str,
) -> Result<T, String> {
    match tokio::time::timeout(HTTP_TIMEOUT, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.without_url().to_string()),
        Err(_) => Err(on_timeout.to_owned()),
    }
}

/// The body as text, whatever its encoding: `text` would refuse a body compressed without being asked to be.
async fn read(response: reqwest::Response) -> Result<String, Refusal> {
    timed(
        async {
            response
                .bytes()
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        },
        "the answer's body did not arrive in time",
    )
    .await
    .map_err(Refusal::NoSession)
}

/// The session's address: `location` as the endpoint names it, resolved against the endpoint. It has to stay on the
/// endpoint's origin and under its path, as the original plugin's `sessionUrl` insists: the bearer goes only there.
pub fn session_url(endpoint: &str, location: &str) -> Result<String, String> {
    let base = Url::parse(endpoint).map_err(|_| "the endpoint is not a URL".to_owned())?;
    let url = base
        .join(location)
        .map_err(|_| "the session address is not a URL".to_owned())?;
    let under = url
        .path()
        .starts_with(&format!("{}/", base.path().trim_end_matches('/')));
    let clean = url.username().is_empty() && url.password().is_none();
    if url.origin() != base.origin() || !under || !clean {
        return Err("the endpoint named a session address somewhere else".to_owned());
    }
    Ok(url.into())
}

/// One session's WebRTC: what goes on the wire, and the engine with what the answer settled for it.
struct Media {
    /// Kept beside the engine, not inside it: the loop holds the socket's read open across a wake, and works on the
    /// engine meanwhile.
    socket: UdpSocket,
    /// The socket's own address: every datagram read is said to be addressed to it. A P2P answer's socket listens on
    /// every interface (`0.0.0.0`), and a datagram is said to be addressed to the interface that routes to its sender.
    local: SocketAddr,
    /// That interface by sender, for a socket on every interface.
    routes: HashMap<SocketAddr, SocketAddr>,
    buffer: Vec<u8>,
    /// ICE and DTLS have this long once the answer is in.
    connect_timeout: Duration,
    engine: Engine,
}

/// What the owner is told while the media flows.
struct Told<'a> {
    events: &'a mpsc::UnboundedSender<Event>,
    signals: &'a Signals,
    location: &'a str,
}

/// What one step of the media loop ends with.
enum Step {
    /// The engine named its next deadline, and the loop goes back to waiting.
    Waiting,
    /// The session is over, and why if it is anybody's fault.
    Over(Option<Failure>),
}

impl Media {
    /// Binds the socket, builds the engine and makes the offer. The answer is taken later ([`Engine::accept`]).
    async fn open(config: &Config) -> Result<Self, Failure> {
        let (socket, local) = bind(&config.endpoint).await?;
        let engine = Engine::new(config, local)?;
        debug!(%local, "whip: the offer is made");
        Ok(Self {
            socket,
            local,
            routes: HashMap::new(),
            buffer: vec![0; DATAGRAM],
            connect_timeout: config.connect_timeout,
            engine,
        })
    }

    /// Binds a socket on every interface, gathers the candidates (one host candidate per address of `hosts`, and
    /// the server-reflexive one when a server of `stun` answers in time) and answers `offer` with them.
    async fn answering(
        offer: &str,
        initial_bitrate: Option<u64>,
        hosts: &[Ipv4Addr],
        stun: &[&str],
    ) -> Result<(Self, String), Failure> {
        let socket_error = |error: std::io::Error| Failure::Socket(error.to_string());
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .map_err(socket_error)?;
        let local = socket.local_addr().map_err(socket_error)?;
        // The viewer has no answer yet, so nothing but the STUN servers' replies reaches the socket before the
        // media loop takes it over.
        let reflexive = reflexive(&socket, stun).await;
        let mut rtc = codecs(true, initial_bitrate);
        let mut candidates = Vec::new();
        for ip in hosts {
            if let Ok(candidate) = Candidate::host(SocketAddr::new((*ip).into(), local.port()), "udp") {
                candidates.push(candidate);
            }
        }
        if let Some((public, base)) = reflexive
            && let Ok(candidate) = Candidate::server_reflexive(public, base, "udp")
        {
            candidates.push(candidate);
        }
        for candidate in candidates {
            info!(candidate = %candidate.to_sdp_string(), "p2p: local candidate");
            rtc.add_local_candidate(candidate);
        }
        let (engine, answer) = Engine::answering(rtc, offer)?;
        let media = Self {
            socket,
            local,
            routes: HashMap::new(),
            buffer: vec![0; DATAGRAM],
            connect_timeout: CONNECT_TIMEOUT,
            engine,
        };
        Ok((media, answer))
    }

    /// The media loop: until the handle stops the session, the endpoint goes silent, or the engine fails.
    #[allow(clippy::too_many_arguments)]
    async fn carry(
        &mut self,
        events: &mpsc::UnboundedSender<Event>,
        signals: &Signals,
        location: &str,
        mut control: mpsc::Receiver<Vec<u8>>,
        mut video: mpsc::Receiver<VideoFrame>,
        mut audio: Option<mpsc::Receiver<Box<[u8]>>>,
        mut stopped: watch::Receiver<bool>,
    ) -> Option<Failure> {
        let told = Told {
            events,
            signals,
            location,
        };
        let connect_timeout = self.connect_timeout;
        let connect_by = Instant::now() + connect_timeout;
        let Self {
            socket,
            local,
            routes,
            buffer,
            engine,
            ..
        } = self;
        // The answer set the engine to work: the first checks go out now. They go out on a timeout, not on a drain:
        // str0m's ICE agent has no clock until its first timeout, and names no deadline before it, so a drain alone
        // left it waiting for the endpoint's own checks. Those reach this machine on a LAN and never through a NAT or
        // a firewall, which is why a session from outside the endpoint's LAN sent it nothing at all.
        if let Step::Over(failure) = engine.feed(Input::Timeout(Instant::now()), socket, &told).await {
            return failure;
        }
        // A closed channel must not be polled again: it would answer at once, forever.
        let (mut video_open, mut audio_open) = (true, audio.is_some());
        loop {
            if *stopped.borrow_and_update() {
                return None;
            }
            let wake = match (engine.wake, engine.connected) {
                (Some(wake), true) => wake,
                (Some(wake), false) => wake.min(connect_by),
                (None, false) => connect_by,
                (None, true) => Instant::now() + Duration::from_secs(86_400),
            };
            let readable = socket.readable();
            tokio::pin!(readable);
            tokio::select! {
                biased;
                _ = stopped.changed() => return None,
                Some(message) = control.recv() => if let Step::Over(failure) = engine.say(message, socket, &told).await {
                    return failure;
                },
                frame = video.recv(), if video_open => match frame {
                    Some(frame) => if let Step::Over(failure) = engine.picture(frame, socket, &told).await {
                        return failure;
                    },
                    None => video_open = false,
                },
                packet = next_packet(&mut audio), if audio_open => match packet {
                    Some(Ok(packet)) => if let Step::Over(failure) = engine.sound(packet, socket, &told).await {
                        return failure;
                    },
                    Some(Err(())) | None => audio_open = false,
                },
                _ = &mut readable => {
                    if let Step::Over(failure) = engine.take_datagrams(socket, *local, routes, buffer, &told).await {
                        return failure;
                    }
                },
                _ = tokio::time::sleep_until(wake.into()) => {
                    if !engine.connected && Instant::now() >= connect_by {
                        return Some(Failure::ConnectTimeout);
                    }
                    if let Step::Over(failure) = engine.feed(Input::Timeout(Instant::now()), socket, &told).await {
                        return failure;
                    }
                },
            }
        }
    }

    /// Says goodbye, and gives the endpoint [`CLOSE_TIMEOUT`] to take it.
    async fn close(&mut self) {
        let Self { socket, engine, .. } = self;
        engine.close(socket).await;
    }
}

/// str0m's engine for one session, and what the answer settled on it.
struct Engine {
    rtc: Rtc,
    /// The viewer's data channel, once open.
    control: Option<ChannelId>,
    /// The offer as sent, and what its answer is handed to.
    offer: String,
    pending: Option<SdpPendingOffer>,
    video: Mid,
    audio: Option<Mid>,
    video_pt: Pt,
    audio_pt: Option<Pt>,
    clock: Clock,
    /// When the engine next wants to be woken: its last [`Output::Timeout`].
    wake: Option<Instant>,
    /// ICE and DTLS came up, so media can leave.
    connected: bool,
    /// Nothing is written before the next keyframe: at the start, and after the endpoint asks for one.
    need_keyframe: bool,
    /// The encoder was asked for a keyframe after a break, and none has come since.
    repair_asked: bool,
    /// Bytes sent so far, and when that was last logged.
    sent: u64,
    reported: Instant,
    /// The last datagram's way in, ours and the peer's: at the connection, the pair ICE settled on.
    path: Option<(SocketAddr, SocketAddr)>,
}

impl Engine {
    /// The engine with the host candidate, and the offer.
    fn new(config: &Config, local: SocketAddr) -> Result<Self, Failure> {
        let mut rtc = engine(config, local)?;
        let (offer, pending, video, audio) = negotiate(&mut rtc, config.audio)?;
        Ok(Self::with(rtc, offer, Some(pending), video, audio))
    }

    fn with(rtc: Rtc, offer: String, pending: Option<SdpPendingOffer>, video: Mid, audio: Option<Mid>) -> Self {
        Self {
            rtc,
            control: None,
            offer,
            pending,
            video,
            audio,
            video_pt: Pt::new_with_value(0),
            audio_pt: None,
            clock: Clock::default(),
            wake: None,
            connected: false,
            need_keyframe: true,
            repair_asked: false,
            sent: 0,
            reported: Instant::now(),
            path: None,
        }
    }

    /// Takes a viewer's offer: the answer, and the one payload type it settled on for each line. The first video
    /// line carries the pictures and the first audio line, if any, the sound; the offer's own payload types are
    /// kept (a recvonly offer names what its receiver decodes), so the H.264 is the one in packetization mode 1.
    fn answering(mut rtc: Rtc, offer: &str) -> Result<(Self, String), Failure> {
        let offer = SdpOffer::from_sdp_string(offer)
            .map_err(|error| Failure::Session(format!("the offer is not SDP: {error}")))?;
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|error| Failure::Session(format!("the offer could not be taken: {error}")))?;
        let mids: Vec<Mid> = answer.media_lines.iter().map(|line| line.mid()).collect();
        let first = |rtc: &Rtc, kind: MediaKind| {
            mids.iter()
                .copied()
                .find(|mid| rtc.media(*mid).is_some_and(|media| media.kind() == kind))
        };
        let video = first(&rtc, MediaKind::Video)
            .ok_or_else(|| Failure::Session("the offer has no video line".to_owned()))?;
        let audio = first(&rtc, MediaKind::Audio);
        let mut engine = Self::with(rtc, String::new(), None, video, audio);
        engine.settle().map_err(Failure::Session)?;
        Ok((engine, answer.to_sdp_string()))
    }

    /// Takes the endpoint's answer, and the one payload type it settled on for each line.
    fn accept(&mut self, sdp: String) -> Result<(), String> {
        let answer = SdpAnswer::from_sdp_string(&sdp)
            .map_err(|error| format!("the answer is not SDP: {error}"))?;
        let pending = self
            .pending
            .take()
            .ok_or_else(|| "the offer was already answered".to_owned())?;
        self.rtc
            .sdp_api()
            .accept_answer(pending, answer)
            .map_err(|error| format!("the answer could not be used: {error}"))?;
        self.settle()
    }

    /// The one payload type the negotiation left each line.
    fn settle(&mut self) -> Result<(), String> {
        let settled = |rtc: &mut Rtc, mid: Mid| -> Result<Pt, String> {
            let writer = rtc
                .writer(mid)
                .ok_or_else(|| format!("the answer left the {mid} line nothing to send on"))?;
            let mut params = writer.payload_params();
            let one = params.next();
            if let (Some(one), Some(two)) = (&one, params.next()) {
                return Err(format!(
                    "the answer left two codecs to choose from: {:?} and {two:?}",
                    one.pt()
                ));
            }
            one.map(|param| param.pt())
                .ok_or_else(|| "the answer took neither codec".to_owned())
        };
        self.video_pt = settled(&mut self.rtc, self.video)?;
        if let Some(mid) = self.audio {
            self.audio_pt = Some(settled(&mut self.rtc, mid)?);
        }
        Ok(())
    }

    /// Everything the socket has, one datagram at a time.
    async fn take_datagrams(
        &mut self,
        socket: &UdpSocket,
        local: SocketAddr,
        routes: &mut HashMap<SocketAddr, SocketAddr>,
        buffer: &mut [u8],
        told: &Told<'_>,
    ) -> Step {
        for _ in 0..DATAGRAMS_AT_ONCE {
            let (length, source) = match socket.try_recv_from(buffer) {
                Ok(received) => received,
                Err(error) if nothing_arrived(&error) => {
                    // Nothing more at the moment: a later datagram wakes the socket again. When the socket
                    // complained rather than said nothing, it is given a moment, so a complaint that comes
                    // back at once is not spun on.
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        debug!("whip: the media socket said: {error}");
                        tokio::time::sleep(SOCKET_COMPLAINT_PAUSE).await;
                    }
                    return Step::Waiting;
                }
                Err(error) => {
                    return Step::Over(Some(Failure::Session(format!(
                        "the media socket failed: {error}"
                    ))));
                }
            };
            // A datagram that is none of STUN, DTLS, RTP or RTCP (or a STUN reply without integrity: a public STUN
            // server's, arriving late) is no business of the engine's.
            let Ok(contents) = (&buffer[..length]).try_into() else {
                debug!(%source, length, "whip: a datagram the engine does not take was dropped");
                continue;
            };
            let destination = arrived_at(local, source, routes);
            self.path = Some((destination, source));
            let input = Input::Receive(
                Instant::now(),
                Receive {
                    proto: Protocol::Udp,
                    source,
                    destination,
                    contents,
                },
            );
            if let Step::Over(failure) = self.feed(input, socket, told).await {
                return Step::Over(failure);
            }
        }
        Step::Waiting
    }

    /// One input to the engine, and then everything the engine has to say about it.
    async fn feed(&mut self, input: Input<'_>, socket: &UdpSocket, told: &Told<'_>) -> Step {
        if let Err(error) = self.rtc.handle_input(input) {
            warn!("whip: the engine refused an input: {error}");
            return Step::Over(Some(Failure::Session(error.to_string())));
        }
        self.drain(socket, told).await
    }

    /// One picture, when the session can carry it.
    async fn picture(&mut self, frame: VideoFrame, socket: &UdpSocket, told: &Told<'_>) -> Step {
        // A picture dropped on the way in leaves the ones after it undecodable until a keyframe. The pictures from
        // before it, still in the queue, are whole and go out; the ones after it wait for the keyframe the encoder is
        // asked for.
        let after_drop = told.signals.after_drop(frame.timestamp);
        if !self.connected || ((self.need_keyframe || after_drop) && !frame.keyframe) {
            if after_drop && !frame.keyframe && !self.repair_asked {
                self.repair_asked = true;
                told.signals.wanted.store(true, Ordering::Release);
            }
            return Step::Waiting;
        }
        let Some(writer) = self.rtc.writer(self.video) else {
            return Step::Over(Some(Failure::Session(
                "the engine has no writer for the video line".to_owned(),
            )));
        };
        let time = self.clock.video(frame.timestamp);
        if let Err(error) = writer.write(self.video_pt, Instant::now(), time, frame.data) {
            return Step::Over(Some(Failure::Session(error.to_string())));
        }
        self.need_keyframe = false;
        if frame.keyframe && after_drop {
            // Only a keyframe from after the break mends the chain; one from before it is already behind it.
            told.signals.repaired();
            self.repair_asked = false;
        }
        self.drain(socket, told).await
    }

    /// One Opus packet, when the session can carry it.
    async fn sound(&mut self, packet: Box<[u8]>, socket: &UdpSocket, told: &Told<'_>) -> Step {
        let (Some(mid), Some(pt)) = (self.audio, self.audio_pt) else {
            return Step::Waiting;
        };
        if !self.connected {
            return Step::Waiting;
        }
        let Some(writer) = self.rtc.writer(mid) else {
            return Step::Over(Some(Failure::Session(
                "the engine has no writer for the audio line".to_owned(),
            )));
        };
        if let Err(error) = writer.write(pt, Instant::now(), self.clock.audio(), packet) {
            return Step::Over(Some(Failure::Session(error.to_string())));
        }
        self.clock.advance_audio();
        self.drain(socket, told).await
    }

    /// One message on the viewer's data channel, lost when that has no room.
    async fn say(&mut self, message: Vec<u8>, socket: &UdpSocket, told: &Told<'_>) -> Step {
        let Some(mut channel) = self.control.and_then(|id| self.rtc.channel(id)) else {
            return Step::Waiting;
        };
        if !matches!(channel.write(true, &message), Ok(true)) {
            debug!("whip: a control message was dropped");
        }
        self.drain(socket, told).await
    }

    /// Sends what the engine has to send and takes its events, until it names its next deadline.
    async fn drain(&mut self, socket: &UdpSocket, told: &Told<'_>) -> Step {
        self.wake = None;
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(wake)) => {
                    self.wake = Some(wake);
                    return Step::Waiting;
                }
                Ok(Output::Transmit(transmit)) => {
                    // A datagram the system would not send is lost, as one the network drops: the engine's
                    // checks and retransmissions deal with that. A peer's being absent, or a route's being
                    // down, shows here first, and is no reason to end the session.
                    match socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await
                    {
                        Ok(length) => self.sent += length as u64,
                        Err(error) => debug!("whip: a datagram could not be sent: {error}"),
                    }
                    if self.reported.elapsed() >= REPORT_EVERY {
                        self.reported = Instant::now();
                        debug!(location = told.location, bytes = self.sent, "whip: sent so far");
                    }
                }
                Ok(Output::Event(event)) => match event {
                    RtcEvent::Connected => {
                        let (local, remote) = self.path.unzip();
                        info!(
                            location = told.location,
                            ?local,
                            ?remote,
                            "whip: ICE and DTLS connected"
                        );
                        self.connected = true;
                        told.signals.connected.store(true, Ordering::Release);
                        // The chain opens on the first keyframe after the connection, and the encoder is asked for it.
                        self.need_keyframe = true;
                        told.signals.wanted.store(true, Ordering::Release);
                        let _ = told.events.send(Event::Connected {
                            location: told.location.to_owned(),
                        });
                    }
                    RtcEvent::ChannelOpen(id, _) => {
                        self.control = Some(id);
                        let _ = told.events.send(Event::ControlOpen);
                    }
                    RtcEvent::ChannelData(data) => {
                        let _ = told.events.send(Event::Control(data.data));
                    }
                    RtcEvent::KeyframeRequest(request) => {
                        debug!(location = told.location, kind = ?request.kind, "whip: keyframe asked");
                        self.need_keyframe = true;
                        told.signals.wanted.store(true, Ordering::Release);
                    }
                    RtcEvent::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        info!(location = told.location, bytes = self.sent, "whip: ICE disconnected");
                        return Step::Over(Some(Failure::Disconnected));
                    }
                    _ => {}
                },
                Err(error) => {
                    warn!("whip: the engine failed: {error}");
                    return Step::Over(Some(Failure::Session(error.to_string())));
                }
            }
        }
    }

    /// Says goodbye, and gives the endpoint [`CLOSE_TIMEOUT`] to take it.
    async fn close(&mut self, socket: &UdpSocket) {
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
                    let _ = socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await;
                }
                Ok(Output::Event(_)) => {}
                Err(_) => break,
            }
        }
    }
}

/// The next Opus packet, or `None` when the session has no audio line.
///
/// `Err(())` is a closed channel, which the loop must stop polling: a closed channel answers at once, forever.
async fn next_packet(
    audio: &mut Option<mpsc::Receiver<Box<[u8]>>>,
) -> Option<Result<Box<[u8]>, ()>> {
    match audio {
        Some(audio) => Some(audio.recv().await.ok_or(())),
        None => None,
    }
}

/// How long the loop waits after the media socket reported an error that is not its death.
pub const SOCKET_COMPLAINT_PAUSE: Duration = Duration::from_millis(50);

/// Whether a failed read of the media socket means only that nothing arrived.
///
/// `WouldBlock` does. And so do the errors a Windows UDP socket reports for a datagram it sent earlier to a peer
/// that was not there: an ICMP "port unreachable" comes back from `recvfrom` as `ConnectionReset`, and its kin.
/// The socket is whole; one of the endpoint's candidates is not, which is what the checks are for. Linux reports
/// none of these, so a session that worked there failed at once on Windows until this was told apart.
///
/// An ICMP "time exceeded" (a candidate whose private address a provider routes in circles) comes back as
/// `WSAENETRESET`, which the standard library gives no kind of its own.
pub fn nothing_arrived(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    const WSAENETRESET: i32 = 10_052;
    error.raw_os_error() == Some(WSAENETRESET) || matches!(
        error.kind(),
        ErrorKind::WouldBlock
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::TimedOut
    )
}

/// The two clocks the media is written on.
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
    /// The encoder's timestamp on a clock that does not wrap: each step from the last one is added up.
    fn video(&mut self, timestamp: u32) -> MediaTime {
        if let Some(last) = self.last.replace(timestamp) {
            self.ticks += u64::from(timestamp.wrapping_sub(last));
        }
        MediaTime::from_90khz(self.ticks)
    }

    /// Where the next Opus packet starts.
    fn audio(&self) -> MediaTime {
        MediaTime::new(self.samples, Frequency::FORTY_EIGHT_KHZ)
    }

    fn advance_audio(&mut self) {
        self.samples += OPUS_FRAME_SAMPLES;
    }
}

/// The media socket, bound to this machine's address on the way to the endpoint: that address is the offer's one
/// candidate.
async fn bind(endpoint: &str) -> Result<(UdpSocket, SocketAddr), Failure> {
    let url = Url::parse(endpoint)
        .map_err(|_| Failure::Socket("the endpoint is not a URL".to_owned()))?;
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| Failure::Socket("the endpoint names no host".to_owned()))?
        .to_owned();
    let port = url.port_or_known_default().unwrap_or(443);
    let lookup = tokio::task::spawn_blocking(move || {
        (host, port)
            .to_socket_addrs()
            .map(|addrs| addrs.collect::<Vec<_>>())
    });
    let peers = lookup
        .await
        .map_err(|_| Failure::Socket("the endpoint's address lookup was stopped".to_owned()))?
        .map_err(|error| Failure::Socket(format!("the endpoint's address is unknown: {error}")))?;
    // IPv4 first: the endpoint's media port is on that address on FockyTV, behind Docker's port mapping.
    let peer = peers
        .iter()
        .find(|peer| peer.is_ipv4())
        .or_else(|| peers.first())
        .ok_or_else(|| Failure::Socket("the endpoint names no address".to_owned()))?
        .to_owned();
    let socket_error = |error: std::io::Error| Failure::Socket(error.to_string());
    // A probe socket "connected" to the endpoint reports the address its datagrams would leave by.
    let wildcard = if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let probe = UdpSocket::bind(wildcard).await.map_err(socket_error)?;
    probe.connect(peer).await.map_err(socket_error)?;
    let address = probe.local_addr().map_err(socket_error)?;
    let ip = address.ip();
    if ip.is_unspecified() {
        return Err(Failure::Socket(
            "no local address goes to the endpoint".to_owned(),
        ));
    }
    let socket = UdpSocket::bind(SocketAddr::new(ip, 0))
        .await
        .map_err(socket_error)?;
    let local = socket.local_addr().map_err(socket_error)?;
    Ok((socket, local))
}

/// The engine with the two codecs, the host candidate, and (when asked) bandwidth estimation fed by the endpoint's
/// feedback.
fn engine(config: &Config, local: SocketAddr) -> Result<Rtc, Failure> {
    let mut rtc = codecs(config.audio, config.initial_bitrate);
    let candidate = Candidate::host(local, "udp")
        .map_err(|error| Failure::Session(format!("the local address is no candidate: {error}")))?;
    rtc.add_local_candidate(candidate);
    Ok(rtc)
}

/// The engine with the two codecs (Opus only with `audio`), and bandwidth estimation from `initial_bitrate` if any.
pub fn codecs(audio: bool, initial_bitrate: Option<u64>) -> Rtc {
    let mut builder = Rtc::builder().clear_codecs();
    if audio {
        // The same configuration str0m's `enable_opus` lays down, plus the stereo announcement. That helper has
        // no way to set format parameters, and a second `add_config` on the payload type would leave two Opus
        // entries for the answer to pick between.
        builder.codec_config().add_config(
            Pt::new_with_value(OPUS_PT),
            None,
            Codec::Opus,
            Frequency::FORTY_EIGHT_KHZ,
            Some(2),
            FormatParams {
                min_p_time: Some(10),
                use_inband_fec: Some(true),
                stereo: Some(true),
                sprop_stereo: Some(true),
                ..Default::default()
            },
        );
    }
    builder.codec_config().add_h264(
        Pt::new_with_value(H264_PT),
        Some(Pt::new_with_value(H264_RTX_PT)),
        true,
        H264_PROFILE,
    );
    if let Some(bits) = initial_bitrate {
        builder = builder.enable_bwe(Some(Bitrate::bps(bits)));
    }
    builder.build(Instant::now())
}

/// This machine's IPv4 addresses on running interfaces, but the loopback and link-local ones: a P2P answer's host
/// candidates. An interface without carrier (an idle Docker bridge, an unplugged port) reaches no viewer.
pub fn host_addresses() -> Vec<Ipv4Addr> {
    let interfaces = if_addrs::get_if_addrs().unwrap_or_else(|error| {
        warn!("p2p: the interfaces could not be listed: {error}");
        Vec::new()
    });
    let mut addresses: Vec<Ipv4Addr> = interfaces
        .iter()
        .filter(|interface| interface.is_oper_up())
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() => Some(ip),
            _ => None,
        })
        .collect();
    addresses.sort();
    addresses.dedup();
    addresses
}

/// The local address a datagram from `source` arrived on. A socket bound to one address says so itself; one bound to
/// every interface cannot, and the interface that routes to the sender stands for it (the way back is the way in on
/// any machine that is not routing asymmetrically, and str0m tolerates one that is).
pub fn arrived_at(
    local: SocketAddr,
    source: SocketAddr,
    routes: &mut HashMap<SocketAddr, SocketAddr>,
) -> SocketAddr {
    if !local.ip().is_unspecified() {
        return local;
    }
    // ponytail: a flood from many sources only refills the map; a bounded LRU if that ever matters.
    if routes.len() > 64 {
        routes.clear();
    }
    *routes
        .entry(source)
        .or_insert_with(|| SocketAddr::new(route_to(source).unwrap_or(local.ip()), local.port()))
}

/// The local address the system would send to `peer` from: a UDP socket "connected" to it says so, and nothing is
/// sent.
fn route_to(peer: SocketAddr) -> Option<IpAddr> {
    let probe = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe.connect(peer).ok()?;
    let ip = probe.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// The STUN magic cookie (RFC 5389).
const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

/// The socket's public address as the first of `servers` to answer within [`STUN_TIMEOUT`] sees it, with the local
/// address the request left from: a server-reflexive candidate and its base. The requests go out of the session's
/// own socket, so the address is the one the viewer's checks reach. None answering is no candidate, not a failure.
pub async fn reflexive(socket: &UdpSocket, servers: &[&str]) -> Option<(SocketAddr, SocketAddr)> {
    if servers.is_empty() {
        return None;
    }
    let port = socket.local_addr().ok()?.port();
    let ask = async {
        let mut asked = Vec::new();
        for server in servers {
            let Ok(mut found) = tokio::net::lookup_host(*server).await else {
                continue;
            };
            let Some(address) = found.find(SocketAddr::is_ipv4) else {
                continue;
            };
            let id = transaction_id();
            if socket.send_to(&binding_request(&id), address).await.is_ok() {
                asked.push((address, id));
            }
        }
        if asked.is_empty() {
            return None;
        }
        let mut buffer = [0; 512];
        loop {
            let (length, from) = match socket.recv_from(&mut buffer).await {
                Ok(received) => received,
                Err(error) if nothing_arrived(&error) => continue,
                Err(_) => return None,
            };
            let reply = asked
                .iter()
                .find(|(server, _)| *server == from)
                .and_then(|(_, id)| mapped_address(&buffer[..length], id));
            if let Some(public) = reply {
                return Some((public, from));
            }
        }
    };
    let Ok(Some((public, server))) = tokio::time::timeout(STUN_TIMEOUT, ask).await else {
        info!("p2p: no STUN server answered, the answer has host candidates only");
        return None;
    };
    let base = SocketAddr::new(route_to(server)?, port);
    info!(%public, %base, %server, "p2p: public address learned");
    Some((public, base))
}

/// Twelve bytes for a STUN transaction: unguessable enough for a request that lives a second and a half.
fn transaction_id() -> [u8; 12] {
    use std::hash::BuildHasher;
    let state = std::collections::hash_map::RandomState::new();
    let mut id = [0; 12];
    id[..8].copy_from_slice(&state.hash_one(Instant::now()).to_be_bytes());
    id[8..].copy_from_slice(&state.hash_one(std::process::id()).to_be_bytes()[..4]);
    id
}

/// A STUN Binding request (RFC 5389): the header alone, no attributes.
fn binding_request(id: &[u8; 12]) -> Vec<u8> {
    let mut request = vec![0x00, 0x01, 0x00, 0x00];
    request.extend_from_slice(&STUN_COOKIE);
    request.extend_from_slice(id);
    request
}

/// The XOR-MAPPED-ADDRESS of a Binding success response to transaction `id`, when it is an IPv4 one.
fn mapped_address(response: &[u8], id: &[u8; 12]) -> Option<SocketAddr> {
    if response.get(..2)? != [0x01, 0x01] || response.get(4..8)? != STUN_COOKIE || response.get(8..20)? != id {
        return None;
    }
    let mut rest = &response[20..];
    while rest.len() >= 4 {
        let kind = u16::from_be_bytes([rest[0], rest[1]]);
        let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        let value = rest.get(4..4 + length)?;
        if kind == 0x0020 && length == 8 && value[1] == 0x01 {
            let port = u16::from_be_bytes([value[2], value[3]]) ^ 0x2112;
            let ip = u32::from_be_bytes([value[4], value[5], value[6], value[7]]) ^ 0x2112_A442;
            return Some(SocketAddr::new(Ipv4Addr::from(ip).into(), port));
        }
        rest = rest.get(4 + length.next_multiple_of(4)..)?;
    }
    None
}

/// The offer: audio first when there is one, then video, both sendonly, one stream.
fn negotiate(
    rtc: &mut Rtc,
    audio: bool,
) -> Result<(String, SdpPendingOffer, Mid, Option<Mid>), Failure> {
    let mut change = rtc.sdp_api();
    let stream = Some("fockytv".to_owned());
    let audio_mid = audio.then(|| {
        change.add_media(
            MediaKind::Audio,
            Direction::SendOnly,
            stream.clone(),
            Some("audio".to_owned()),
            None,
        )
    });
    let video_mid = change.add_media(
        MediaKind::Video,
        Direction::SendOnly,
        stream,
        Some("screen".to_owned()),
        None,
    );
    let (offer, pending) = change
        .apply()
        .ok_or_else(|| Failure::Session("the offer could not be made".to_owned()))?;
    Ok((offer.to_sdp_string(), pending, video_mid, audio_mid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    #[test]
    fn the_session_address_stays_on_the_endpoint() {
        let endpoint = "https://fockytv.example/api/livekit/whip";
        for (given, expected) in [
            (
                "/api/livekit/whip/abc",
                "https://fockytv.example/api/livekit/whip/abc",
            ),
            (
                "https://fockytv.example/api/livekit/whip/abc?x=1",
                "https://fockytv.example/api/livekit/whip/abc?x=1",
            ),
            (
                "https://fockytv.example/api/livekit/whip/abc",
                "https://fockytv.example/api/livekit/whip/abc",
            ),
        ] {
            assert_eq!(
                session_url(endpoint, given).as_deref(),
                Ok(expected),
                "{given}"
            );
        }
        // Another host, another scheme, a path beside the endpoint's own, or credentials in the address.
        for other in [
            "https://evil.example/api/livekit/whip/abc",
            "http://fockytv.example/api/livekit/whip/abc",
            "/api/whep/abc",
            "/api/livekit/whip",
            // A relative reference is a sibling of the endpoint by URL rules, not a child of it.
            "abc",
            "../whip/abc",
            "https://user:pass@fockytv.example/api/livekit/whip/abc",
            "https://fockytv.example.evil/api/livekit/whip/abc",
            "//fockytv.example.evil/api/livekit/whip/abc",
        ] {
            assert!(session_url(endpoint, other).is_err(), "{other}");
        }
    }

    #[test]
    fn the_offer_is_sendonly_lines_with_the_candidate_inside() {
        let local: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        for audio in [true, false] {
            let config = Config::new("https://fockytv.example/api/livekit/whip", "room", plain())
                .paced_from(2_500_000);
            let config = if audio {
                config
            } else {
                config.without_audio()
            };
            let mut rtc = engine(&config, local).unwrap();
            let (offer, _pending, video_mid, audio_mid) =
                negotiate(&mut rtc, config.audio).unwrap();

            // Audio first, as every client offers it; video is the last line.
            let audio_mid = audio_mid.as_deref();
            assert_eq!(audio_mid.is_some(), audio);
            let lines: Vec<&str> = offer
                .lines()
                .filter(|line| line.starts_with("m="))
                .collect();
            assert_eq!(lines.len(), if audio { 2 } else { 1 }, "{offer}");
            assert!(
                lines[0].starts_with(if audio { "m=audio" } else { "m=video" }),
                "{offer}"
            );
            assert!(lines.last().unwrap().starts_with("m=video"), "{offer}");
            assert!(offer.contains("a=group:BUNDLE"), "{offer}");
            assert!(
                offer.contains("a=ice-ufrag:") && offer.contains("a=ice-pwd:"),
                "{offer}"
            );
            assert!(offer.contains("a=fingerprint:sha-256"), "{offer}");
            assert!(offer.contains("a=setup:actpass"), "{offer}");
            assert!(
                offer.contains("a=candidate:"),
                "the host candidate is in the offer: {offer}"
            );
            assert!(offer.contains(" typ host"), "{offer}");
            assert_eq!(offer.matches(" typ ").count(), 1, "one candidate: {offer}");
            let section = |mid: &str| {
                let after = offer
                    .split(&format!("a=mid:{mid}"))
                    .nth(1)
                    .unwrap_or_default();
                after.split("m=").next().unwrap_or_default().to_owned()
            };
            let video_section = section(&video_mid);
            assert!(video_section.contains("H264/90000"), "{video_section}");
            assert!(video_section.contains("a=sendonly"), "{video_section}");
            assert!(
                video_section.contains("a=msid:fockytv screen"),
                "{video_section}"
            );
            if let Some(audio_mid) = audio_mid {
                let audio_section = section(audio_mid);
                assert!(audio_section.contains("opus/48000/2"), "{audio_section}");
                assert!(
                    audio_section.contains("stereo=1;sprop-stereo=1"),
                    "{audio_section}"
                );
                assert!(audio_section.contains("a=sendonly"), "{audio_section}");
                assert!(
                    audio_section.contains("a=msid:fockytv audio"),
                    "{audio_section}"
                );
            }

            assert!(offer.contains("a=rtpmap:108 H264/90000"), "{offer}");
            assert!(
                offer.contains(
                    "a=fmtp:108 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                ),
                "{offer}"
            );
            assert_eq!(
                offer.contains("a=rtpmap:111 opus/48000/2"),
                audio,
                "{offer}"
            );
            assert!(
                !offer.contains("sendrecv") && !offer.contains("recvonly"),
                "{offer}"
            );
            assert!(!offer.contains("m=application"), "no data channel: {offer}");
            // Only the codecs that were asked for (H.264 and its retransmissions, Opus): nothing else for the answer to
            // pick between.
            let payload_types = offer.matches("a=rtpmap:").count();
            assert_eq!(payload_types, if audio { 3 } else { 2 }, "{offer}");
        }
    }

    #[test]
    fn the_video_clock_does_not_wrap() {
        let mut clock = Clock::default();
        assert_eq!(clock.video(100), MediaTime::from_90khz(0));
        assert_eq!(clock.video(200), MediaTime::from_90khz(100));
        // 90 kHz ticks wrap every 13 hours and 15 minutes; the step across the wrap is 101.
        let ticks = u64::from(u32::MAX) - 110;
        assert_eq!(clock.video(u32::MAX - 10), MediaTime::from_90khz(ticks));
        assert_eq!(clock.video(90), MediaTime::from_90khz(ticks + 101));
    }

    #[test]
    fn the_audio_clock_moves_one_packet_at_a_time() {
        let mut clock = Clock::default();
        assert_eq!(clock.audio(), MediaTime::new(0, Frequency::FORTY_EIGHT_KHZ));
        clock.advance_audio();
        assert_eq!(
            clock.audio(),
            MediaTime::new(960, Frequency::FORTY_EIGHT_KHZ)
        );
    }

    #[test]
    fn a_socket_s_complaints_about_an_absent_peer_are_not_its_death() {
        use std::io::ErrorKind;
        assert!(nothing_arrived(&std::io::Error::from(
            ErrorKind::WouldBlock
        )));
        // What Windows answers a read with after a datagram went to a peer that was not there (os error 10054).
        assert!(nothing_arrived(&std::io::Error::from(
            ErrorKind::ConnectionReset
        )));
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkUnreachable,
            ErrorKind::TimedOut,
        ] {
            assert!(nothing_arrived(&std::io::Error::from(kind)), "{kind:?}");
        }
        assert!(!nothing_arrived(&std::io::Error::from(
            ErrorKind::PermissionDenied
        )));
        assert!(nothing_arrived(&std::io::Error::from_raw_os_error(10_052)), "WSAENETRESET");
        assert!(!nothing_arrived(&std::io::Error::other("anything else")));
    }

    #[test]
    fn a_refusal_is_told_as_what_it_was() {
        assert_eq!(
            Refusal::Answered {
                status: 400,
                reason: "session already has a host (active)".to_owned(),
            }
            .into_event(),
            Event::Refused {
                status: 400,
                reason: "session already has a host (active)".to_owned(),
            }
        );
        assert_eq!(
            Refusal::NoSession("timed out".to_owned()).into_event(),
            Event::Failed(Failure::Endpoint("timed out".to_owned()))
        );
    }

    /// RFC 5769's IPv4 Binding success response (its SOFTWARE and XOR-MAPPED-ADDRESS; the integrity and the
    /// fingerprint are not read here).
    #[test]
    fn the_public_address_is_read_from_a_binding_response() {
        let id = [
            0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6, 0x86, 0xfa, 0x87, 0xdf, 0xae,
        ];
        let mut response = vec![0x01, 0x01, 0x00, 0x18, 0x21, 0x12, 0xa4, 0x42];
        response.extend_from_slice(&id);
        response.extend_from_slice(&[0x80, 0x22, 0x00, 0x0b]);
        response.extend_from_slice(b"test vector ");
        response.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47]);
        response.extend_from_slice(&[0xe1, 0x12, 0xa6, 0x43]);
        assert_eq!(
            mapped_address(&response, &id),
            Some("192.0.2.1:32853".parse().unwrap())
        );
        // Another transaction's, a request, or cut short: none is ours.
        assert_eq!(mapped_address(&response, &[0; 12]), None);
        let mut request = response.clone();
        request[1] = 0x01;
        request[0] = 0x00;
        assert_eq!(mapped_address(&request, &id), None);
        assert_eq!(mapped_address(&response[..30], &id), None);
        // What we send: the header alone, with the cookie and the transaction.
        let sent = binding_request(&id);
        assert_eq!(&sent[..8], &[0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42]);
        assert_eq!(&sent[8..], &id);
    }

    /// A recvonly offer in Chromium's shape: audio first, then video with every H.264 Chromium offers (baseline and
    /// constrained baseline, packetization modes 0 and 1, main) around VP8 and VP9, and an mDNS host candidate that
    /// str0m cannot use.
    const CHROMIUM_OFFER: &str = "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=extmap-allow-mixed\r\n\
a=msid-semantic: WMS\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111 63 9 0 8 13 110 126\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=candidate:1 1 udp 2122260223 4f3c2a1e-1111-4a2b-9c3d-123456789abc.local 50000 typ host generation 0 network-id 1\r\n\
a=candidate:2 1 udp 1686052607 203.0.113.7 50000 typ srflx raddr 0.0.0.0 rport 0 generation 0 network-id 1\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\n\
a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=rtcp-fb:111 transport-cc\r\n\
a=fmtp:111 minptime=10;useinbandfec=1\r\n\
a=rtpmap:63 red/48000/2\r\n\
a=fmtp:63 111/111\r\n\
a=rtpmap:9 G722/8000\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=rtpmap:13 CN/8000\r\n\
a=rtpmap:110 telephone-event/48000\r\n\
a=rtpmap:126 telephone-event/8000\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97 102 103 104 105 106 107 108 109 127 125 98 99\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
a=extmap:4 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtcp-rsize\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtcp-fb:96 transport-cc\r\n\
a=rtcp-fb:96 ccm fir\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtcp-fb:96 nack pli\r\n\
a=rtpmap:97 rtx/90000\r\n\
a=fmtp:97 apt=96\r\n\
a=rtpmap:102 H264/90000\r\n\
a=rtcp-fb:102 transport-cc\r\n\
a=rtcp-fb:102 ccm fir\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n\
a=rtpmap:103 rtx/90000\r\n\
a=fmtp:103 apt=102\r\n\
a=rtpmap:104 H264/90000\r\n\
a=rtcp-fb:104 nack pli\r\n\
a=fmtp:104 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f\r\n\
a=rtpmap:105 rtx/90000\r\n\
a=fmtp:105 apt=104\r\n\
a=rtpmap:106 H264/90000\r\n\
a=rtcp-fb:106 transport-cc\r\n\
a=rtcp-fb:106 ccm fir\r\n\
a=rtcp-fb:106 nack\r\n\
a=rtcp-fb:106 nack pli\r\n\
a=fmtp:106 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:107 rtx/90000\r\n\
a=fmtp:107 apt=106\r\n\
a=rtpmap:108 H264/90000\r\n\
a=rtcp-fb:108 nack pli\r\n\
a=fmtp:108 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f\r\n\
a=rtpmap:109 rtx/90000\r\n\
a=fmtp:109 apt=108\r\n\
a=rtpmap:127 H264/90000\r\n\
a=fmtp:127 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f\r\n\
a=rtpmap:125 rtx/90000\r\n\
a=fmtp:125 apt=127\r\n\
a=rtpmap:98 VP9/90000\r\n\
a=fmtp:98 profile-id=0\r\n\
a=rtpmap:99 rtx/90000\r\n\
a=fmtp:99 apt=98\r\n";

    #[test]
    fn a_chromium_offer_gets_the_mode_1_constrained_baseline_and_stereo_opus() {
        let mut rtc = codecs(true, None);
        rtc.add_local_candidate(Candidate::host("192.168.1.5:40000".parse().unwrap(), "udp").unwrap());
        let (engine, answer) = Engine::answering(rtc, CHROMIUM_OFFER).unwrap();
        // The offer's own payload type for 42e01f in mode 1, not ours (108 is mode 0 in this offer).
        assert_eq!(*engine.video_pt, 106, "{answer}");
        assert_eq!(engine.audio_pt.map(|pt| *pt), Some(111), "{answer}");
        assert_eq!(engine.video.to_string(), "1");
        assert_eq!(engine.audio.map(|mid| mid.to_string()).as_deref(), Some("0"));
        assert!(answer.contains("a=rtpmap:106 H264/90000"), "{answer}");
        assert!(
            answer.contains("packetization-mode=1;profile-level-id=42e01f"),
            "{answer}"
        );
        assert_eq!(answer.matches("H264/90000").count(), 1, "one H.264: {answer}");
        assert!(!answer.contains("VP8") && !answer.contains("VP9"), "{answer}");
        assert!(answer.contains("a=rtpmap:111 opus/48000/2"), "{answer}");
        assert!(answer.contains("stereo=1;sprop-stereo=1"), "{answer}");
        assert_eq!(answer.matches("a=sendonly").count(), 2, "{answer}");
        assert!(answer.contains("192.168.1.5 40000 typ host"), "{answer}");
    }

    /// The answerer end to end on this machine: a str0m viewer offers (recvonly, as a browser does), the answer comes
    /// back on 127.0.0.1, ICE and DTLS come up, and pictures and sound fed to the handle come out of the viewer.
    #[tokio::test]
    async fn a_viewer_s_offer_is_answered_and_the_media_reaches_it() {
        if std::env::var_os("DC_WHIP_LOG").is_some() {
            let _ = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_test_writer()
                .try_init();
        }
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let viewer_at = socket.local_addr().unwrap();
        let mut viewer = Rtc::builder()
            .clear_codecs()
            .enable_opus(true, false)
            .enable_h264(true)
            .build(Instant::now());
        viewer.add_local_candidate(Candidate::host(viewer_at, "udp").unwrap());
        let mut change = viewer.sdp_api();
        change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = change.apply().unwrap();

        let (events, mut told) = mpsc::unbounded_channel();
        let localhost = [Ipv4Addr::LOCALHOST];
        let (answer, handle) = answer_on(
            &offer.to_sdp_string(),
            "p2p:test".to_owned(),
            None,
            events,
            &localhost,
            &[],
        )
        .await
        .unwrap();
        assert!(answer.contains("127.0.0.1"), "{answer}");
        viewer
            .sdp_api()
            .accept_answer(pending, SdpAnswer::from_sdp_string(&answer).unwrap())
            .unwrap();

        // The viewer's loop, in the shape of str0m's examples, counting what comes out of it.
        let (mut pictures, mut sounds) = (0, 0);
        let mut buffer = vec![0; DATAGRAM];
        let mut timestamp = 0u32;
        let mut feed = tokio::time::interval(Duration::from_millis(33));
        let by = Instant::now() + Duration::from_secs(15);
        while pictures < 3 || sounds < 3 {
            assert!(Instant::now() < by, "{pictures} pictures and {sounds} sounds arrived");
            let wake = loop {
                match viewer.poll_output().unwrap() {
                    Output::Timeout(wake) => break wake,
                    Output::Transmit(transmit) => {
                        let _ = socket.send_to(&transmit.contents, transmit.destination).await;
                    }
                    Output::Event(RtcEvent::MediaData(data)) => {
                        if data.params.spec().codec == Codec::Opus {
                            sounds += 1;
                        } else {
                            assert_eq!(data.params.spec().codec, Codec::H264);
                            pictures += 1;
                        }
                    }
                    Output::Event(_) => {}
                }
            };
            tokio::select! {
                received = socket.recv_from(&mut buffer) => {
                    let (length, source) = received.unwrap();
                    viewer.handle_input(Input::Receive(Instant::now(), Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: viewer_at,
                        contents: (&buffer[..length]).try_into().unwrap(),
                    })).unwrap();
                }
                _ = tokio::time::sleep_until(wake.into()) => {
                    viewer.handle_input(Input::Timeout(Instant::now())).unwrap();
                }
                _ = feed.tick() => if handle.connected() {
                    // Every picture a keyframe, so the first one the session takes opens the chain.
                    let mut data = vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80];
                    data.extend([0, 0, 0, 1, 0x65]);
                    data.extend(std::iter::repeat_n(0x11, 3_000));
                    handle.video(VideoFrame { data, keyframe: true, timestamp });
                    timestamp = timestamp.wrapping_add(3_000);
                    handle.audio(vec![0xF8, 0xFF, 0xFE].into_boxed_slice());
                },
            }
        }
        assert_eq!(
            told.recv().await,
            Some(Event::Connected {
                location: "p2p:test".to_owned()
            })
        );
        handle.stop().await;
        assert_eq!(told.recv().await, Some(Event::Ended { released: false }));
    }
}
