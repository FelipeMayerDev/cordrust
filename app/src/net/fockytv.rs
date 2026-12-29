//! FockyTV's live of a Go Live of ours, on the network side (the plugin itself is `plugins::fockytv`): the publisher's
//! session on the server, fed by the stream through a mirror, what the server is told of it, and the live's watch
//! room, where the soundboard travels. Nothing here runs in an inert run or a harness run: the request that starts a
//! live is refused in both (`Request::inert`, and the capture check where `net` handles it), and so is the sound a
//! live plays for it.
//!
//! With the experimental P2P switch on, the watch room also carries protocol v1 of `dc_fockytv::jam`: the live tells
//! the members it takes offers, and up to [`P2P_VIEWERS`] of them get the stream straight from here, the same frames
//! and packets the server's session gets (`dc_whip::Publisher::answer`), while the server's session goes on for
//! everyone else.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use dc_fockytv::jam::{self, Out};
use dc_livekit::{Handle as LiveSession, PublishConfig};
use dc_whip::{Event, Handle as Session, Publisher, VideoFrame};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use super::Update;
use crate::plugins::fockytv::{Notice, Settings, Share};

mod camera;
pub(super) use camera::camera;
pub(crate) use camera::{CameraMode, CameraRequest};

/// How long the watch room has to take the socket (`connect_within`): the live carries on without its room when it
/// is slow, and the room tries again on its own.
const ROOM_CONNECT: Duration = Duration::from_secs(10);
/// The watch room's heartbeat, as the original keeps it (`ping` every 25 s).
const ROOM_PING: Duration = Duration::from_secs(25);
/// One 20 ms stereo frame of Opus silence, as the stream's own encoder makes it (48 kHz, 128 kb/s, FEC): what a
/// share with sound feeds its live while its soundshare has said nothing yet.
const SILENCE: [u8; 92] = [
    0x7c, 0x07, 0xfd, 0x87, 0x3d, 0x83, 0x1b, 0xd7, 0xb1, 0x71, 0x55, 0xa0, 0x02, 0x58, 0x4c, 0x35,
    0xe9, 0x79, 0x3f, 0x4e, 0x66, 0xe3, 0x24, 0xf3, 0x18, 0x44, 0xee, 0x86, 0xca, 0x9c, 0xff, 0xbd,
    0xfc, 0xa5, 0x0e, 0x6a, 0x88, 0x87, 0x18, 0xd2, 0x4e, 0x0f, 0x73, 0x8a, 0x41, 0x72, 0xaf, 0x41,
    0xab, 0x5e, 0xa9, 0xf4, 0x28, 0xc9, 0x15, 0x55, 0xc3, 0xa2, 0xc0, 0x69, 0x6d, 0xe3, 0x28, 0x08,
    0x01, 0x51, 0xbb, 0x90, 0x6e, 0x41, 0xb9, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb9, 0x04, 0x00,
    0x0f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xf0, 0x00, 0x00,
];
/// How long a share's audio line may stay quiet before the guard speaks for it: the server's media gives a
/// session up when an announced line has said nothing for ten seconds.
const SILENCE_AFTER: Duration = Duration::from_millis(600);
/// The share's Opus packets are 20 ms each, as its encoder makes them.
const OPUS_FRAME: Duration = Duration::from_millis(20);
/// How often the server's lives are read: a live started in the call shows within this.
const LIVES_POLL: Duration = Duration::from_secs(5);
/// How many viewers a live carries peer to peer at once (protocol v1).
const P2P_VIEWERS: usize = 3;
/// How often a live looks at the P2P switch.
const P2P_SWITCH_POLL: Duration = Duration::from_secs(1);

/// What a live is told while it goes.
enum Told {
    /// The Go Live continues under a new Discord stream, at another quality or from another screen.
    Quality(dc_fockytv::Quality),
}

/// What the stream feeds ([`dc_voice::StreamMirror`]), and the session behind it.
struct Mirror {
    /// The live's key on the server.
    key: String,
    /// The voice channel the Go Live is in.
    channel: u64,
    /// The session, once it is opened: a live waits for the one before it to have told its server it is over.
    session: watch::Sender<Option<Arc<LiveSession>>>,
    /// The live's task.
    told: mpsc::UnboundedSender<Told>,
    /// The stream was asked for a thumbnail and has given none yet.
    preview_asked: AtomicBool,
    /// The last thumbnail the stream gave, if it gave one.
    previews: watch::Sender<Option<Arc<[u8]>>>,
    /// What goes to the live's room: a sound the live played, and the P2P signaling. The room may not be up yet (or
    /// any more); what is told then is lost, as the original loses a sound sent while it is still connecting.
    sounds: mpsc::UnboundedSender<Out>,
    /// The P2P viewers' sessions, fed as the server's is. Dropped with the mirror, so they end with the stream.
    viewers: Arc<Mutex<Vec<Viewer>>>,
    server_viewer_names: Mutex<Vec<String>>,
    /// When the stream's sound last spoke, for the guard that keeps an announced audio line from staying quiet
    /// while the soundshare has not started.
    last_real_audio: Mutex<Option<Instant>>,
}

/// One P2P viewer's session.
struct Viewer {
    /// The viewer's nick in the room: its Discord id.
    nick: String,
    /// Which of the live's sessions this is, so the end of one a new offer replaced is not taken for this one's.
    id: u64,
    session: Arc<Session>,
    connected: bool,
}

/// The live of our Go Live, while one is going.
static LIVE: Mutex<Option<Weak<Mirror>>> = Mutex::new(None);
/// The live that went before, until it has told its server it is over.
static ENDING: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Starts the live of a Go Live of ours: the stream's mirror is set on `controls`. With `carried`, the Go Live
/// continues under a new Discord stream (a change of quality or of screen, a move to another server): the live it had
/// goes on, and is told what it now is. What becomes of a live is told on `updates`.
pub(crate) fn go_live(
    controls: &dc_voice::StreamControls,
    share: Share,
    settings: Settings,
    carried: Option<Arc<dyn dc_voice::StreamMirror>>,
    updates: mpsc::UnboundedSender<Update>,
) {
    if let Some(mirror) = continuing(&share, carried) {
        controls.set_mirror(Some(mirror.clone()));
        let _ = mirror.told.send(Told::Quality(share.quality));
        return;
    }
    let Ok(key) = dc_fockytv::stream_key(&share.username) else {
        tell(&updates, Notice::no_key());
        return;
    };
    let (told, told_rx) = mpsc::unbounded_channel();
    let (sounds, sounds_rx) = mpsc::unbounded_channel();
    let mirror = Arc::new(Mirror {
        key: key.clone(),
        channel: share.channel,
        session: watch::channel(None).0,
        told,
        preview_asked: AtomicBool::new(false),
        previews: watch::channel(None).0,
        sounds,
        viewers: Arc::default(),
        server_viewer_names: Mutex::default(),
        last_real_audio: Mutex::new(None),
    });
    controls.set_mirror(Some(mirror.clone()));
    let weak = Arc::downgrade(&mirror);
    *locked(&LIVE) = Some(weak.clone());
    let task = tokio::spawn(live(
        weak,
        told_rx,
        locked(&ENDING).take(),
        key,
        share,
        settings,
        updates,
        sounds_rx,
    ));
    *locked(&ENDING) = Some(task);
    // From here the Go Live's stream holds the mirror, and no one else for long: when it lets go, the session ends.
    drop(mirror);
}

/// The live a continued Go Live keeps: the one that is going, if it is this owner's in the same channel and is still
/// alive (the stream that was carried held it over the Discord stream's change).
fn continuing(
    share: &Share,
    carried: Option<Arc<dyn dc_voice::StreamMirror>>,
) -> Option<Arc<Mirror>> {
    carried?;
    let live = locked(&LIVE).as_ref().and_then(Weak::upgrade)?;
    let key = dc_fockytv::stream_key(&share.username).ok()?;
    (live.key == key && live.channel == share.channel).then_some(live)
}

/// Connected viewers of our FockyTV live in this voice channel.
pub(crate) fn viewer_presence(channel: u64) -> (Vec<String>, Vec<u64>) {
    let Some(live) = locked(&LIVE)
        .as_ref()
        .and_then(Weak::upgrade)
        .filter(|live| live.channel == channel)
    else {
        return Default::default();
    };
    let names = locked(&live.server_viewer_names).clone();
    let ids = locked(&live.viewers)
        .iter()
        .filter(|viewer| viewer.connected)
        .filter_map(|viewer| viewer.nick.parse().ok())
        .collect();
    (names, ids)
}

/// A soundboard sound a live of ours played: it goes to the live, for its room. With no live going, the sound has
/// nowhere to go.
pub(crate) fn played(clip: dc_fockytv::jam::Clip) {
    if let Some(live) = locked(&LIVE).as_ref().and_then(Weak::upgrade) {
        let _ = live.sounds.send(Out::Sound(clip));
    }
}

/// The life of a live: its session once the live before it is over, then what the publisher says of it and what the
/// Go Live tells it, and the watch room beside it, where the soundboard travels. The task holds the mirror weakly,
/// so the session lasts exactly as long as the stream feeds it.
#[allow(clippy::too_many_arguments)]
async fn live(
    mirror: Weak<Mirror>,
    mut told: mpsc::UnboundedReceiver<Told>,
    previous: Option<JoinHandle<()>>,
    key: String,
    share: Share,
    settings: Settings,
    updates: mpsc::UnboundedSender<Update>,
    room_clicks: mpsc::UnboundedReceiver<Out>,
) {
    // The server refuses a second session for a key while the first is still its host, and the live before this one
    // may still be saying goodbye to it.
    if let Some(previous) = previous {
        let _ = previous.await;
    }
    let Some(owner) = mirror.upgrade() else {
        // The Go Live ended while this live waited.
        return;
    };
    let (events, mut received) = mpsc::unbounded_channel();
    // What the live says of itself: what it was started as, or what a restart made it if that came first.
    let mut quality = share.quality;
    // Straight into FockyTV's LiveKit, as the Vencord plugin publishes (its SFU's ports take a publisher from outside
    // the LAN, which the WHIP ingress never did). The live announces the sound only when the share has one.
    let server = dc_fockytv::server(&settings.channel);
    let session = dc_livekit::Publisher::start(
        tokio::runtime::Handle::current(),
        PublishConfig {
            base_url: server.to_owned(),
            room: key.clone(),
            audio: share.audio,
            video_source: dc_livekit::VideoSource::Screen,
            width: share.width,
            height: share.height,
            max_bitrate: share.bitrate,
            metadata: metadata(quality),
            client: client(),
        },
        events,
    );
    owner.session.send_replace(Some(session));
    // The live's own way to the room, for the P2P signaling: it keeps the room open until the live has told the
    // members it is over.
    let (ended, mut p2p_ended) = mpsc::unbounded_channel();
    let mut p2p = P2pRoom {
        viewers: Arc::downgrade(&owner.viewers),
        room: owner.sounds.clone(),
        members: Vec::new(),
        on: crate::plugins::fockytv::p2p_on(),
        opened: 0,
        ended,
    };
    let mut p2p_switch = tokio::time::interval(P2P_SWITCH_POLL);
    drop(owner);

    // The share says it has sound: until its soundshare speaks, the guard keeps the line from staying quiet, for
    // the server's media not to give a session up over an announced line that never says a word.
    if share.audio {
        tokio::spawn(silence_guard(mirror.clone()));
    }

    let (mut connected, mut told_closed) = (false, false);
    let mut server_viewers = 0;
    let viewer_change = |before, after| {
        if before != after && mirror.strong_count() != 0 {
            let _ = updates.send(Update::PluginFockyTvViewers {
                channel: share.channel, before, after,
            });
        }
    };
    // The room comes with the live, and its side of the talk comes here. The clicks go with the room once it is
    // up; the ones told before ride in the channel until then.
    let (room_told, mut room_receive) = mpsc::unbounded_channel();
    let (mut room, mut room_clicks) = (None, Some(room_clicks));
    loop {
        let direct_before = p2p.active_viewers();
        tokio::select! {
            event = received.recv() => match event {
                Some(dc_livekit::Event::Connected) => {
                    connected = true;
                    tell(&updates, Notice::live(&key));
                    // Neither of these holds up what the publisher says next (the live may end meanwhile), nor the
                    // live that follows this one. The quality went with the join, as the participant's metadata.
                    tokio::spawn(announce(
                        mirror.clone(),
                        format!("{server}/api/livekit"),
                        key.clone(),
                        share.clone(),
                        settings.clone(),
                    ));
                    // The watch room of the voice channel: the soundboard's way in and out.
                    if let Some(clicks) = room_clicks.take() {
                        room = Some(tokio::spawn(dc_fockytv::jam::run(
                            dc_fockytv::jam::url(
                                dc_fockytv::server(&settings.channel),
                                share.channel,
                                &share.owner_id,
                            ),
                            share.owner_id.clone(),
                            clicks,
                            room_told.clone(),
                            ROOM_CONNECT,
                            ROOM_PING,
                        )));
                    }
                }
                Some(dc_livekit::Event::Refused { status, reason }) => {
                    tell(&updates, Notice::refused(status, &reason));
                    let _ = updates.send(Update::PluginFockyTvFell);
                }
                Some(dc_livekit::Event::Failed(failure)) => {
                    let notice = if connected {
                        Notice::fell()
                    } else {
                        Notice::failed(&failure)
                    };
                    tell(&updates, notice);
                    // No Discord stream goes on behind it: the Go Live ends with its live.
                    let _ = updates.send(Update::PluginFockyTvFell);
                }
                // The mirror's own requests are polled (`take_keyframe_request`); this one needs nothing here.
                Some(dc_livekit::Event::KeyframeRequested) => {}
                Some(dc_livekit::Event::ViewerPresence(names)) => {
                    if let Some(live) = mirror.upgrade() {
                        let mut current = locked(&live.server_viewer_names);
                        if *current != names {
                            *current = names;
                            let _ = updates.send(Update::PluginFockyTvPresence);
                        }
                    }
                }
                Some(dc_livekit::Event::Viewers { before, after }) => {
                    server_viewers = after;
                    if connected {
                        viewer_change(before + direct_before, after + direct_before);
                    }
                }
                Some(dc_livekit::Event::Ended) | None => break,
            },
            told = told.recv(), if !told_closed => match told {
                Some(Told::Quality(at_another)) => {
                    quality = at_another;
                    if let (Some(text), Some(session)) = (metadata(quality), mirror.upgrade().and_then(|m| m.session.borrow().clone())) {
                        session.set_metadata(text);
                    }
                }
                None => told_closed = true,
            },
            from_room = room_receive.recv(), if room.is_some() => match from_room {
                // A viewer's sound: the app hears of it, and plays it as its guards allow.
                Some(dc_fockytv::jam::Event::Sound { clip, from }) => {
                    let _ = updates.send(Update::PluginFockyTvSound {
                        sound_id: clip.sound_id,
                        volume: clip.volume,
                        from,
                    });
                }
                Some(dc_fockytv::jam::Event::P2p(signal)) => p2p.signal(signal).await,
                // The clicks ended with the live: the room is done.
                Some(dc_fockytv::jam::Event::Ended) | None => {
                    room = None;
                }
            },
            Some((nick, id, event)) = p2p_ended.recv() => p2p.session_event(&nick, id, event),
            _ = p2p_switch.tick() => p2p.switched(crate::plugins::fockytv::p2p_on()),
        }
        if connected {
            viewer_change(server_viewers + direct_before, server_viewers + p2p.active_viewers());
        }
    }
    p2p.switched(false);
    if let Some(live) = mirror.upgrade() {
        locked(&live.server_viewer_names).clear();
        let _ = updates.send(Update::PluginFockyTvPresence);
    }
}

/// A live's P2P side (protocol v1, `dc_fockytv::jam`): the room's members, whether the live takes offers, and its way
/// to the room.
struct P2pRoom {
    viewers: Weak<Mutex<Vec<Viewer>>>,
    room: mpsc::UnboundedSender<Out>,
    /// The room's members but us, as the room tells them.
    members: Vec<String>,
    /// The switch as the live last read it.
    on: bool,
    /// Sessions opened so far: the next one's number.
    opened: u64,
    /// What becomes of each session: its viewer, its number, and the publisher's event.
    ended: mpsc::UnboundedSender<(String, u64, Event)>,
}

impl P2pRoom {
    fn active_viewers(&self) -> usize {
        self.viewers.upgrade().map_or(0, |viewers| {
            locked(&viewers).iter().filter(|viewer| viewer.connected).count()
        })
    }

    fn send(&self, line: String) {
        let _ = self.room.send(Out::Line(line));
    }

    /// The switch moved, or the live is over (`false`): every member is told, and with the switch off every session
    /// ends.
    fn switched(&mut self, on: bool) {
        if on == self.on {
            return;
        }
        self.on = on;
        info!(on, members = self.members.len(), "fockytv p2p: switched");
        let kind = if on { "p2p-ready" } else { "p2p-gone" };
        for member in &self.members {
            self.send(jam::p2p(kind, member));
        }
        if !on && let Some(viewers) = self.viewers.upgrade() {
            locked(&viewers).clear();
        }
    }

    /// What the room said for the P2P signaling.
    async fn signal(&mut self, signal: jam::P2p) {
        match signal {
            // A (re)connection's greeting: everyone in the room is told, even the ones told before.
            jam::P2p::Peers(members) => {
                self.members = members;
                if self.on {
                    for member in &self.members {
                        self.send(jam::p2p("p2p-ready", member));
                    }
                }
            }
            jam::P2p::Joined(nick) => {
                if self.on {
                    self.send(jam::p2p("p2p-ready", &nick));
                }
                if !self.members.contains(&nick) {
                    self.members.push(nick);
                }
            }
            jam::P2p::Left(nick) => {
                self.members.retain(|member| *member != nick);
                if self.end_session(&nick, None) {
                    info!(viewer = %nick, "fockytv p2p: the viewer left the room, its session is dropped");
                }
            }
            jam::P2p::Offer { from, sdp } => self.offer(from, sdp).await,
            jam::P2p::Bye { from } => {
                if self.end_session(&from, None) {
                    info!(viewer = %from, "fockytv p2p: bye from the viewer, its session is dropped");
                }
            }
            jam::P2p::Ready { .. } | jam::P2p::Answer { .. } | jam::P2p::Unavailable { .. } => {}
        }
    }

    /// A viewer's offer: answered with a session of its own, or refused. A viewer that had a session has it
    /// replaced.
    ///
    /// ponytail: answered inline, so the live's loop waits for the STUN servers (1.5 s at most) and offers never
    /// race for the last place; a task per offer if that wait ever shows.
    async fn offer(&mut self, from: String, sdp: String) {
        info!(viewer = %from, length = sdp.len(), "fockytv p2p: offer received");
        if !self.on {
            return self.refuse(&from, "off");
        }
        let Some(viewers) = self.viewers.upgrade() else {
            return self.refuse(&from, "no-live");
        };
        self.end_session(&from, None);
        let full = locked(&viewers).len() >= P2P_VIEWERS;
        // The stream holds the mirror; the answer's wait must not.
        drop(viewers);
        if full {
            return self.refuse(&from, "full");
        }
        let (events, mut told) = mpsc::unbounded_channel();
        let label = format!("p2p:{from}");
        let (answer, session) = match Publisher::answer(&sdp, label, None, events).await {
            Ok(answered) => answered,
            Err(failure) => {
                info!(viewer = %from, ?failure, "fockytv p2p: the offer could not be answered");
                return self.refuse(&from, "error");
            }
        };
        let Some(viewers) = self.viewers.upgrade() else {
            return self.refuse(&from, "no-live");
        };
        self.opened += 1;
        let id = self.opened;
        locked(&viewers).push(Viewer {
            nick: from.clone(),
            id,
            session,
            connected: false,
        });
        drop(viewers);
        info!(viewer = %from, length = answer.len(), "fockytv p2p: answer sent");
        self.send(jam::p2p_answer(&from, &answer));
        let ended = self.ended.clone();
        tokio::spawn(async move {
            while let Some(event) = told.recv().await {
                if ended.send((from.clone(), id, event)).is_err() {
                    return;
                }
            }
        });
    }

    fn refuse(&self, to: &str, reason: &str) {
        info!(viewer = %to, reason, "fockytv p2p: offer refused");
        self.send(jam::p2p_refused(to, reason));
    }

    /// Drops `nick`'s session (only session `id`, when given): whether there was one. Dropping the handle ends it.
    fn end_session(&self, nick: &str, id: Option<u64>) -> bool {
        let Some(viewers) = self.viewers.upgrade() else {
            return false;
        };
        let mut viewers = locked(&viewers);
        let before = viewers.len();
        viewers.retain(|viewer| viewer.nick != nick || id.is_some_and(|id| viewer.id != id));
        viewers.len() != before
    }

    /// What became of a viewer's session. One that ended on its own (ICE or DTLS failed or timed out) is dropped and
    /// the viewer told; the end of one already dropped says nothing more.
    fn session_event(&self, nick: &str, id: u64, event: Event) {
        match event {
            Event::Connected { .. } => {
                if let Some(viewers) = self.viewers.upgrade()
                    && let Some(viewer) = locked(&viewers).iter_mut().find(|viewer| viewer.id == id)
                {
                    viewer.connected = true;
                    info!(viewer = %nick, "fockytv p2p: the viewer is connected");
                }
            }
            Event::Failed(failure) => info!(viewer = %nick, ?failure, "fockytv p2p: the session failed"),
            Event::Ended { .. } => {
                if self.end_session(nick, Some(id)) {
                    info!(viewer = %nick, "fockytv p2p: the session ended, bye sent");
                    self.send(jam::p2p("p2p-bye", nick));
                }
            }
            // Its viewers have no data channel: the shared controller goes through the live's room.
            Event::Refused { .. } | Event::ControlOpen | Event::Control(_) => {}
        }
    }
}

/// What the live says of itself, as the publisher's LiveKit metadata (the plugin's `setMetadata`): the server reads
/// `{resolution, fps, style}` and takes nothing else. An invalid quality says nothing, and costs only the badge.
fn metadata(quality: dc_fockytv::Quality) -> Option<String> {
    quality.valid().then(|| {
        serde_json::json!({"resolution": quality.resolution, "fps": quality.fps, "style": quality.style}).to_string()
    })
}

/// The guard of a share with sound: every 20 ms, while the stream keeps the mirror and the session is up, a
/// silence goes out unless the soundshare has spoken within [`SILENCE_AFTER`]. A real packet resets it, and the
/// guard ends with the stream, the way the mirror does.
async fn silence_guard(mirror: Weak<Mirror>) {
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(live) = mirror.upgrade() else {
            return;
        };
        let Some(session) = live.session.borrow().clone() else {
            continue;
        };
        if !session.connected() {
            // Before the endpoint's answer, what is queued waits for the session: a silence now would take a
            // real packet's place in the line.
            continue;
        }
        let quiet = locked(&live.last_real_audio)
            .map_or(true, |at| at.elapsed() > SILENCE_AFTER);
        if quiet {
            session.opus(&SILENCE, OPUS_FRAME);
        }
    }
}

/// The bot's post in the voice channel (`announceLive` in the original): four seconds after the live is up, then two
/// more tries two seconds apart while the server says to try again. A failure is only logged, as in the original.
async fn announce(
    mirror: Weak<Mirror>,
    location: String,
    key: String,
    share: Share,
    settings: Settings,
) {
    if share.guild.is_none() {
        return;
    }
    let title = crate::plugins::fockytv::title(&settings, &share.display_name);
    let detail = dc_fockytv::detail(dc_fockytv::activity_of(&share.source), &share.source);
    for attempt in 0..3 {
        tokio::time::sleep(Duration::from_secs(if attempt == 0 { 4 } else { 2 })).await;
        let announcement = dc_fockytv::Announcement {
            channel: share.channel,
            title: title.clone(),
            detail: detail.clone(),
            thumbnail: thumbnail(&mirror).await,
        };
        match dc_fockytv::announce(&client(), &location, &key, &announcement).await {
            Ok(()) => return,
            // Nothing a retry changes: the server would say the same again.
            Err(
                error @ (dc_fockytv::Error::Invalid
                | dc_fockytv::Error::Forbidden
                | dc_fockytv::Error::Gone),
            ) => {
                debug!(%error, "fockytv: the announcement was not made");
                return;
            }
            Err(error) => debug!(attempt, %error, "fockytv: the announcement is tried again"),
        }
    }
}

/// A thumbnail of the share: the stream is asked until it gives one, for three seconds at most.
async fn thumbnail(mirror: &Weak<Mirror>) -> Option<Vec<u8>> {
    let mirror = mirror.upgrade()?;
    // The last one, if there was one, is not what is shared now.
    mirror.previews.send_replace(None);
    let mut previews = mirror.previews.subscribe();
    let waited = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            // The stream gives one only once it has a picture, so it is asked again until then.
            mirror.preview_asked.store(true, Ordering::Release);
            tokio::select! {
                _ = previews.changed() => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            if let Some(jpeg) = previews.borrow_and_update().clone() {
                return jpeg.to_vec();
            }
        }
    })
    .await;
    waited.ok()
}

impl dc_voice::StreamMirror for Mirror {
    fn video(&self, frame: &dc_media::EncodedFrame) {
        let picture = || VideoFrame {
            data: frame.data.clone(),
            keyframe: frame.keyframe,
            timestamp: frame.timestamp,
        };
        if let Some(session) = self.session.borrow().clone() {
            let _ = session.video(picture());
        }
        for viewer in locked(&self.viewers).iter() {
            let _ = viewer.session.video(picture());
        }
    }

    fn opus(&self, packet: &[u8]) {
        *locked(&self.last_real_audio) = Some(Instant::now());
        if let Some(session) = self.session.borrow().clone() {
            let _ = session.opus(packet, OPUS_FRAME);
        }
        for viewer in locked(&self.viewers).iter() {
            let _ = viewer.session.audio(packet.to_vec().into_boxed_slice());
        }
    }

    /// Any session's request, the server's or a P2P viewer's: there is one encoder for all of them. Every one is
    /// taken, so none is left to ask again.
    fn take_keyframe_request(&self) -> bool {
        let server = self
            .session
            .borrow()
            .as_ref()
            .is_some_and(|session| session.take_keyframe_request());
        locked(&self.viewers)
            .iter()
            .fold(server, |asked, viewer| viewer.session.take_keyframe_request() | asked)
    }

    fn take_preview_request(&self) -> bool {
        self.preview_asked.swap(false, Ordering::AcqRel)
    }

    fn preview(&self, jpeg: Vec<u8>) {
        self.previews.send_replace(Some(jpeg.into()));
    }
}

/// The client of the session and of its announcements: the one every host that is not Discord's gets
/// (`dc_http::plain`), and it follows no redirect, as the original's `redirect: "error"`: the key rides on the request.
pub(super) fn client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            dc_http::plain::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default()
        })
        .clone()
}

fn tell(updates: &mpsc::UnboundedSender<Update>, notice: Notice) {
    let _ = updates.send(Update::PluginFockyTv(Box::new(notice)));
}

/// The presence poll (`refreshPresence` of the original): every 30 s, while the plugin is on, both channels'
/// `/api/presence` are read, and this user is registered (`?user=`) on its own channel's only. The list goes to
/// `plugins::fockytv::PRESENCE`; a change asks the app to redraw. One poll at a time: a new READY replaces it.
pub(crate) fn presence(username: String, updates: mpsc::UnboundedSender<Update>) {
    lives(updates.clone());
    static POLL: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
    let task = tokio::spawn(async move {
        let me = username.to_lowercase();
        loop {
            let on = !crate::plugins::bypassed() && crate::plugin_on!("FockyTV");
            let mine = crate::plugins::with(|state| {
                state.value("FockyTV", "updateBranch").as_str() == Some(dc_fockytv::INSIDER)
            });
            let mut next = std::collections::BTreeMap::new();
            if on {
                for (channel, server) in dc_fockytv::SERVERS {
                    let insider = channel == dc_fockytv::INSIDER;
                    let query = if insider == mine { format!("?user={me}") } else { String::new() };
                    // A server without the endpoint, or down, gives no tags.
                    let users = async {
                        client().get(format!("{server}/api/presence{query}")).send().await?.error_for_status()?.json::<Vec<String>>().await
                    };
                    match tokio::time::timeout(Duration::from_secs(10), users).await {
                        Ok(Ok(users)) => next.extend(users.into_iter().map(|user| (user.to_lowercase(), insider))),
                        Ok(Err(error)) => debug!(channel, error = %error.without_url(), "fockytv presence"),
                        Err(_) => debug!(channel, "fockytv presence timed out"),
                    }
                }
            }
            let changed = {
                let mut presence = locked(&crate::plugins::fockytv::PRESENCE);
                let changed = *presence != next;
                *presence = next;
                changed
            };
            if changed && updates.send(Update::PluginFockyTvPresence).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
    if let Some(old) = locked(&POLL).replace(task) {
        old.abort();
    }
}

/// The lives poll (`refreshLives` of the original): every 5 s, while the plugin is on, the `/api/status` of the
/// plugin's channel's server. LiveKit lives with video go to `plugins::fockytv::LIVES`, which turns their owners' Go
/// Live tiles into FockyTV ones; a change asks the app to redraw. Started with the presence poll, replaced with it.
fn lives(updates: mpsc::UnboundedSender<Update>) {
    static POLL: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
    #[derive(serde::Deserialize)]
    struct Status {
        #[serde(rename = "streamKey")]
        key: String,
        #[serde(default)]
        engine: String,
        #[serde(default, rename = "videoTracks")]
        video: Vec<serde_json::Value>,
        #[serde(default)]
        quality: Option<StatusQuality>,
    }
    #[derive(serde::Deserialize)]
    struct StatusQuality {
        resolution: u32,
        fps: u32,
    }
    let task = tokio::spawn(async move {
        loop {
            let on = !crate::plugins::bypassed() && crate::plugin_on!("FockyTV");
            let mut next = std::collections::BTreeMap::new();
            if on {
                let channel = crate::plugins::with(|state| {
                    state.value("FockyTV", "updateBranch").as_str().map(str::to_owned)
                });
                let server = dc_fockytv::server(channel.as_deref().unwrap_or(dc_fockytv::INSIDER));
                let status = async {
                    client().get(format!("{server}/api/status")).send().await?.error_for_status()?.json::<Vec<Status>>().await
                };
                match tokio::time::timeout(Duration::from_secs(10), status).await {
                    Ok(Ok(lives)) => next.extend(lives.into_iter().filter(|live| live.engine == "livekit" && !live.video.is_empty()).map(|live| {
                        let quality = live.quality.map(|quality| (quality.resolution, quality.fps));
                        (live.key.to_lowercase(), crate::plugins::fockytv::Live { key: live.key, quality })
                    })),
                    // A server down keeps what was seen: a live does not vanish from the call over one failed poll.
                    Ok(Err(error)) => {
                        debug!(error = %error.without_url(), "fockytv lives");
                        tokio::time::sleep(LIVES_POLL).await;
                        continue;
                    }
                    Err(_) => {
                        debug!("fockytv lives timed out");
                        tokio::time::sleep(LIVES_POLL).await;
                        continue;
                    }
                }
            }
            let added = {
                let mut lives = locked(&crate::plugins::fockytv::LIVES);
                if *lives == next {
                    None
                } else {
                    let added = next.keys().filter(|key| !lives.contains_key(*key)).cloned().collect();
                    *lives = next;
                    Some(added)
                }
            };
            if let Some(added) = added
                && updates.send(Update::PluginFockyTvLives(added)).is_err()
            {
                return;
            }
            tokio::time::sleep(LIVES_POLL).await;
        }
    });
    if let Some(old) = locked(&POLL).replace(task) {
        old.abort();
    }
}

/// Watching a FockyTV live in the call (the plugin's `watchLive`): its LiveKit room into the owner's stream tile,
/// through the same decode and playout as a Discord stream (`dc_voice::ExternalStream`), with the stream's volume and
/// mute. What becomes of it goes back as [`Update::Stream`]; it ends when the tile's `controls` stop, or with the live.
#[allow(clippy::too_many_arguments)]
pub(crate) fn watch(
    key: dc_voice::streams::StreamKey,
    room: String,
    quality: Option<(u32, u32)>,
    viewer: Option<String>,
    hub: dc_voice::VideoHub,
    controls: dc_voice::StreamControls,
    generation: u64,
    updates: mpsc::UnboundedSender<Update>,
) {
    use dc_livekit::SubEvent;
    use dc_voice::{DisconnectReason, StreamEvent};
    tokio::spawn(async move {
        let send = |event| updates.send(Update::Stream { generation, key, event }).is_ok();
        let external = dc_voice::ExternalStream::new(&hub, key.owner());
        let channel = crate::plugins::with(|state| state.value("FockyTV", "updateBranch").as_str().map(str::to_owned));
        let server = dc_fockytv::server(channel.as_deref().unwrap_or(dc_fockytv::INSIDER));
        let (events, mut received) = mpsc::unbounded_channel();
        let session = dc_livekit::Subscriber::start(
            tokio::runtime::Handle::current(),
            dc_livekit::SubscribeConfig { base_url: server.to_owned(), room, viewer, client: client() },
            events,
        );
        // What the live says it sends at most, for the tile's quality pill (0 is the source's own size).
        if let Some((height, fps)) = quality {
            send(StreamEvent::Quality { height: (height > 0).then_some(height), fps });
        }
        let (mut live, mut sequence) = (false, 0u16);
        let reason = loop {
            tokio::select! {
                () = controls.stopped() => break DisconnectReason::Requested,
                event = received.recv() => match event {
                    Some(SubEvent::Connected) => { send(StreamEvent::Connected); }
                    Some(SubEvent::Viewers { before, after }) => {
                        send(StreamEvent::Viewers { before, after });
                    }
                    Some(SubEvent::Video { codec, data, rtp_time, keyframe, .. }) => {
                        if !live && keyframe {
                            live = true;
                            send(StreamEvent::Live { privacy_code: None });
                        }
                        let codec = match codec {
                            dc_livekit::VideoCodec::H264 => dc_media::decode::Codec::H264,
                            dc_livekit::VideoCodec::Vp8 => dc_media::decode::Codec::Vp8,
                        };
                        if external.video(codec, &data, rtp_time as u32, keyframe) {
                            session.request_keyframe();
                        }
                    }
                    Some(SubEvent::Audio { opus, rtp_time, .. }) => {
                        sequence = sequence.wrapping_add(1);
                        external.opus(&opus, sequence, rtp_time as u32);
                    }
                    Some(SubEvent::Track { .. } | SubEvent::Control(_)) => {}
                    // The owner stopped: the live is over, as a Discord stream that ends.
                    Some(SubEvent::PublisherLeft | SubEvent::Ended) | None => break DisconnectReason::Requested,
                    Some(SubEvent::Failed(failure)) => {
                        debug!(?failure, "fockytv: watching failed");
                        break DisconnectReason::Failed("fockytv live");
                    }
                },
            }
        };
        session.stop().await;
        drop(external);
        send(StreamEvent::Ended { reason });
    });
}
