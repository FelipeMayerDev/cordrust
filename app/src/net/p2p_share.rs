//! The P2P share plugin on the network side: the screen and the camera of the call's members, straight from one PC to
//! another. No server of ours takes part. The peers find each other over the call's side channel
//! (`dc_voice::side_channel`), and the media goes over a WebRTC connection of its own for each viewer. A public STUN
//! server tells each side its own address; it sees no media and nothing of who talks to whom.
//!
//! Who shares says so to the whole call ([`Line::State`]), again every few seconds. Who watches sends an offer and
//! repeats it until it is answered. There is no relay: a pair of networks that cannot reach each other gets no picture.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use dc_livekit::{
    CONTROL_MAX, ControlEvent, ControlSession, DirectConfig, Outgoing, Participant, SubEvent, SubHandle, Subscriber,
};
use dc_voice::side_channel::SideChannel;
use dc_whip::{Event, Handle as Session, Publisher, VideoFrame};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info};

use super::Update;

/// How often who shares says so again.
const ANNOUNCE: Duration = Duration::from_secs(3);
/// How long a share lasts without being said again.
const FORGET: Duration = Duration::from_secs(30);
/// How often an unanswered offer goes out again.
const OFFER_AGAIN: Duration = Duration::from_secs(2);
/// How long a connection has, from the offer to the first media.
const START: Duration = Duration::from_secs(20);
/// The longest message once inflated: an SDP is some 3 KB.
const LINE_MAX: u64 = 64 * 1024;

/// A screen being shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Live {
    pub id: u32,
    /// What it sends at most: lines (0 for the source's own size) and pictures a second.
    pub height: u32,
    pub fps: u32,
}

/// What the clients say to each other. Everyone in the call hears every line; `to` names whose it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Line {
    /// Someone just came: whoever shares says so at once.
    Hello,
    /// Everything the sender shares now.
    State { screen: Option<Live>, camera: Option<u32> },
    Offer { to: u64, live: u32, session: u32, sdp: String },
    Answer { to: u64, session: u32, sdp: String },
    /// The offer is not taken; `full` when there is no place left.
    Refused { to: u64, session: u32, full: bool },
    /// The viewer stopped watching.
    Bye { to: u64, session: u32 },
}

fn pack(line: &Line) -> Vec<u8> {
    let json = serde_json::to_vec(line).unwrap_or_default();
    let mut deflate = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    // Writing to memory does not fail.
    let _ = deflate.write_all(&json);
    deflate.finish().unwrap_or_default()
}

fn unpack(message: &[u8]) -> Option<Line> {
    let mut json = Vec::new();
    flate2::read::DeflateDecoder::new(message)
        .take(LINE_MAX)
        .read_to_end(&mut json)
        .ok()?;
    serde_json::from_slice(&json).ok()
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One share of ours, fed by the capture: the same encoded pictures and sound go to each viewer.
pub(crate) struct Feed {
    live: Mutex<Live>,
    viewers: Mutex<Vec<Viewer>>,
}

struct Viewer {
    user: u64,
    session: u32,
    /// `None` while the offer is being answered.
    up: Option<(Arc<Session>, String)>,
}

impl Feed {
    pub(crate) fn new(height: u32, fps: u32) -> Arc<Self> {
        Arc::new(Self {
            live: Mutex::new(Live { id: rand::random(), height, fps }),
            viewers: Mutex::default(),
        })
    }

    /// The same share goes on at another quality or from another source.
    pub(crate) fn set_quality(&self, height: u32, fps: u32) {
        let mut live = locked(&self.live);
        (live.height, live.fps) = (height, fps);
    }

    fn live(&self) -> Live {
        *locked(&self.live)
    }

    /// Who watches now.
    fn watching(&self) -> Vec<u64> {
        locked(&self.viewers)
            .iter()
            .filter(|viewer| viewer.up.as_ref().is_some_and(|(session, _)| session.connected()))
            .map(|viewer| viewer.user)
            .collect()
    }

    fn each(&self, mut to: impl FnMut(&Session)) {
        for (session, _) in locked(&self.viewers).iter().filter_map(|viewer| viewer.up.as_ref()) {
            if session.connected() {
                to(session);
            }
        }
    }

    fn end(&self, session: u32) {
        locked(&self.viewers).retain(|viewer| viewer.session != session);
    }
}

impl dc_voice::StreamMirror for Feed {
    fn video(&self, frame: &dc_media::EncodedFrame) {
        self.each(|session| {
            let _ = session.video(VideoFrame {
                data: frame.data.clone(),
                keyframe: frame.keyframe,
                timestamp: frame.timestamp,
            });
        });
    }

    fn opus(&self, packet: &[u8]) {
        self.each(|session| {
            let _ = session.audio(packet.into());
        });
    }

    fn take_keyframe_request(&self) -> bool {
        // Every request is taken: one keyframe answers all of them.
        let mut wanted = false;
        self.each(|session| wanted |= session.take_keyframe_request());
        wanted
    }

    fn take_preview_request(&self) -> bool {
        false
    }

    fn preview(&self, _: Vec<u8>) {}
}

/// What a member of the call shares.
struct Member {
    screen: Option<Live>,
    camera: Option<u32>,
    seen: Instant,
}

/// What goes over a screen share's data channel: whether the sharer lends its game to a controller, and the shared
/// controller's own messages (`dc_shared_controller::protocol`) behind their mark.
const LENDS_NOT: u8 = 0;
const LENDS: u8 = 1;
const MESSAGE: u8 = 2;

/// The shared controller session of this side, as the sharer (`host` is us) or as `host`'s viewer.
struct Controller {
    id: u32,
    host: u64,
    events: mpsc::UnboundedSender<ControlEvent>,
}

/// Whose screen we watch, and whether it takes a controller.
struct Host {
    session: u32,
    handle: Weak<SubHandle>,
    lends: bool,
}

/// How the shared controller knows a member. The call vouches for who `user` is: the side channel names the sender of
/// every line, and with it whose connection this is.
fn identity(user: u64) -> String {
    format!("controller-{}", uuid::Uuid::from_u128(user.into()))
}

/// The two ends of a shared controller session, as `dc_livekit::start_control` gives them.
pub(crate) type ControllerEnds = (ControlSession, mpsc::UnboundedReceiver<ControlEvent>);

/// The answer to an offer of ours, or whether it was refused for being full.
type Reply = Result<String, bool>;

#[derive(Default)]
struct State {
    screen: Weak<Feed>,
    camera: Weak<Feed>,
    members: BTreeMap<u64, Member>,
    /// Our offers without an answer, by session: who has to answer, and where the answer goes.
    waiting: HashMap<u32, (u64, mpsc::UnboundedSender<Reply>)>,
    /// The shares whose failure was already told.
    told: HashSet<u32>,
    controller: Option<Controller>,
    /// Who watches our screen with a data channel, by member.
    guests: BTreeMap<u64, (u32, Weak<Session>)>,
    hosts: BTreeMap<u64, Host>,
}

/// The plugin's side of one call. It ends when its call drops it.
pub(crate) struct Hub {
    side: Arc<SideChannel>,
    channel: u64,
    me: u64,
    updates: OnceLock<mpsc::UnboundedSender<Update>>,
    state: Mutex<State>,
}

impl Hub {
    /// The hub, and what the call's members say to it, for [`Command::Open`].
    pub(crate) fn new(side: Arc<SideChannel>, channel: u64, me: u64) -> (Arc<Self>, Inbox) {
        let inbox = side.listen();
        let hub = Arc::new(Self {
            side,
            channel,
            me,
            updates: OnceLock::new(),
            state: Mutex::default(),
        });
        (hub, inbox)
    }

    /// The screen `user` shares.
    pub(crate) fn screen_of(&self, user: u64) -> Option<Live> {
        locked(&self.state).members.get(&user)?.screen
    }

    /// Who shares a screen.
    pub(crate) fn sharing_screen(&self) -> Vec<u64> {
        let state = locked(&self.state);
        state.members.iter().filter(|(_, member)| member.screen.is_some()).map(|(user, _)| *user).collect()
    }

    /// The camera `user` shares.
    pub(crate) fn camera_of(&self, user: u64) -> Option<u32> {
        locked(&self.state).members.get(&user)?.camera
    }

    /// Our screen's feed, while it goes.
    pub(crate) fn own_screen(&self) -> Option<Arc<Feed>> {
        locked(&self.state).screen.upgrade()
    }

    pub(crate) fn share_screen(&self, feed: &Arc<Feed>) {
        locked(&self.state).screen = Arc::downgrade(feed);
    }

    /// Our screen, while it goes.
    pub(crate) fn own_live(&self) -> Option<Live> {
        self.own_screen().map(|feed| feed.live())
    }

    /// Opens a shared controller session with `host`'s share: ours, or one we watch. It takes the place of the one
    /// before it, and ends when it is dropped.
    fn controller(self: &Arc<Self>, host: u64) -> ControllerEnds {
        let (session, mut outgoing) = ControlSession::carried();
        let (events, received) = mpsc::unbounded_channel();
        let id = rand::random();
        let _ = events.send(ControlEvent::Connected { identity: identity(self.me) });
        locked(&self.state).controller = Some(Controller { id, host, events });
        self.tell_guests();
        self.tell_controller();
        let hub = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(message) = outgoing.recv().await {
                let Some(hub) = hub.upgrade() else {
                    return;
                };
                hub.pass(message);
            }
            let Some(hub) = hub.upgrade() else {
                return;
            };
            let mut state = locked(&hub.state);
            if state.controller.as_ref().is_some_and(|controller| controller.id == id) {
                state.controller = None;
                drop(state);
                hub.tell_guests();
            }
        });
        (session, received)
    }

    /// Tells the viewers of our screen whether it takes a controller.
    fn tell_guests(&self) {
        let state = locked(&self.state);
        let lends = state.controller.as_ref().is_some_and(|controller| controller.host == self.me);
        for guest in state.guests.values().filter_map(|(_, guest)| guest.upgrade()) {
            guest.control(vec![if lends { LENDS } else { LENDS_NOT }]);
        }
    }

    /// Tells the controller session who is at the other end: the viewers for the sharer, the sharer for a viewer.
    fn tell_controller(&self) {
        let state = locked(&self.state);
        let Some(controller) = &state.controller else {
            return;
        };
        let others = if controller.host == self.me {
            let guest = |user: &u64| Participant { identity: identity(*user), name: user.to_string() };
            state.guests.keys().map(guest).collect()
        } else {
            let host = controller.host;
            let lends = state.hosts.get(&host).is_some_and(|host| host.lends);
            lends.then(|| Participant { identity: identity(host), name: format!("host-{host}") }).into_iter().collect()
        };
        let _ = controller.events.send(ControlEvent::Participants(others));
    }

    /// Carries a controller session's message to who it is for.
    fn pass(&self, message: Outgoing) {
        let state = locked(&self.state);
        let Some(controller) = &state.controller else {
            return;
        };
        let mut data = vec![MESSAGE];
        data.extend(message.payload);
        if controller.host == self.me {
            for (user, (_, guest)) in &state.guests {
                if message.to.contains(&identity(*user))
                    && let Some(guest) = guest.upgrade()
                {
                    guest.control(data.clone());
                }
            }
        } else if let Some(host) = state.hosts.get(&controller.host).and_then(|host| host.handle.upgrade()) {
            host.control(data);
        }
    }

    /// `from` said something over the data channel of `host`'s screen.
    fn control_said(&self, host: u64, from: u64, data: &[u8]) {
        let mut state = locked(&self.state);
        match data {
            [MESSAGE, payload @ ..] if payload.len() <= CONTROL_MAX => {
                if let Some(controller) = state.controller.as_ref().filter(|controller| controller.host == host) {
                    let message = ControlEvent::Message { from: identity(from), payload: payload.to_vec() };
                    let _ = controller.events.send(message);
                }
            }
            [lends @ (LENDS | LENDS_NOT)] if from == host => {
                if let Some(host) = state.hosts.get_mut(&host) {
                    host.lends = *lends == LENDS;
                }
                drop(state);
                self.tell_controller();
            }
            _ => {}
        }
    }

    /// Who watches our screen.
    pub(crate) fn screen_viewers(&self) -> Vec<u64> {
        self.own_screen().map_or_else(Vec::new, |feed| feed.watching())
    }

    /// Forgets the shares of who left the call.
    pub(crate) fn keep_members(&self, here: impl Fn(u64) -> bool) {
        locked(&self.state).members.retain(|user, _| here(*user));
    }

    fn tell(&self, update: Update) {
        if let Some(updates) = self.updates.get() {
            let _ = updates.send(update);
        }
    }

    fn say(&self, line: &Line) {
        if !self.side.send(&pack(line)) {
            debug!("p2p share: a line was not sent");
        }
    }

    fn ours(&self) -> (Option<Live>, Option<u32>) {
        let state = locked(&self.state);
        (
            state.screen.upgrade().map(|feed| feed.live()),
            state.camera.upgrade().map(|feed| feed.live().id),
        )
    }

    fn announce(&self) {
        let (screen, camera) = self.ours();
        self.say(&Line::State { screen, camera });
    }

    fn heard(self: &Arc<Self>, from: u64, line: Line) {
        match line {
            Line::Hello => {
                if self.ours() != (None, None) {
                    self.announce();
                }
            }
            Line::State { screen, camera } => self.shares(from, screen, camera),
            Line::Offer { to, live, session, sdp } if to == self.me => self.offered(from, live, session, sdp),
            Line::Answer { to, session, sdp } if to == self.me => self.replied(from, session, Ok(sdp)),
            Line::Refused { to, session, full } if to == self.me => self.replied(from, session, Err(full)),
            Line::Bye { to, session } if to == self.me => {
                let feeds = {
                    let state = locked(&self.state);
                    [state.screen.upgrade(), state.camera.upgrade()]
                };
                for feed in feeds.into_iter().flatten() {
                    locked(&feed.viewers).retain(|viewer| (viewer.user, viewer.session) != (from, session));
                }
            }
            _ => {}
        }
    }

    fn shares(&self, from: u64, screen: Option<Live>, camera: Option<u32>) {
        let mut state = locked(&self.state);
        let before = state.members.get(&from).map_or((None, None), |member| (member.screen, member.camera));
        if (screen, camera) == (None, None) {
            state.members.remove(&from);
        } else {
            state.members.insert(from, Member { screen, camera, seen: Instant::now() });
        }
        drop(state);
        if before != (screen, camera) {
            let started = screen.is_some() && before.0.map(|live| live.id) != screen.map(|live| live.id);
            self.tell(Update::PluginP2pShare { started: started.then_some(from) });
        }
    }

    fn replied(&self, from: u64, session: u32, reply: Reply) {
        let state = locked(&self.state);
        if let Some((owner, waiting)) = state.waiting.get(&session)
            && *owner == from
        {
            let _ = waiting.send(reply);
        }
    }

    /// A viewer's offer: answered with a session of its own, which takes the place of the one it had, or refused. An
    /// offer heard again gets the same answer again.
    fn offered(self: &Arc<Self>, from: u64, live: u32, session: u32, sdp: String) {
        let feed = {
            let state = locked(&self.state);
            [state.screen.upgrade(), state.camera.upgrade()]
                .into_iter()
                .flatten()
                .find(|feed| feed.live().id == live)
        };
        let refuse = |full| self.say(&Line::Refused { to: from, session, full });
        let Some(feed) = feed else {
            return refuse(false);
        };
        {
            let mut viewers = locked(&feed.viewers);
            if let Some(viewer) = viewers.iter().find(|viewer| (viewer.user, viewer.session) == (from, session)) {
                if let Some((_, sdp)) = &viewer.up {
                    self.say(&Line::Answer { to: from, session, sdp: sdp.clone() });
                }
                return;
            }
            viewers.retain(|viewer| viewer.user != from);
            if viewers.len() >= max_viewers() {
                drop(viewers);
                return refuse(true);
            }
            viewers.push(Viewer { user: from, session, up: None });
        }
        let (hub, feed) = (self.clone(), Arc::downgrade(&feed));
        tokio::spawn(async move {
            let (events, mut told) = mpsc::unbounded_channel();
            let answered = Publisher::answer(&sdp, format!("p2p-share:{from}"), None, events).await;
            let Some(sharing) = feed.upgrade() else {
                return;
            };
            match answered {
                Ok((sdp, handle)) => {
                    let mut viewers = locked(&sharing.viewers);
                    // The viewer may have gone, or offered anew, while this one was being answered.
                    let Some(viewer) = viewers.iter_mut().find(|viewer| viewer.session == session) else {
                        return;
                    };
                    viewer.up = Some((handle, sdp.clone()));
                    drop(viewers);
                    hub.say(&Line::Answer { to: from, session, sdp });
                }
                Err(failure) => {
                    info!(?failure, "p2p share: an offer could not be answered");
                    sharing.end(session);
                    return hub.say(&Line::Refused { to: from, session, full: false });
                }
            }
            drop(sharing);
            let mut watched = false;
            while let Some(event) = told.recv().await {
                match event {
                    Event::Connected { .. } => {
                        info!("p2p share: a viewer is connected");
                        watched = true;
                        hub.viewer_changed(&feed, true);
                    }
                    Event::ControlOpen => {
                        let handle = feed.upgrade().and_then(|feed| {
                            let viewers = locked(&feed.viewers);
                            let viewer = viewers.iter().find(|viewer| viewer.session == session)?;
                            viewer.up.as_ref().map(|(handle, _)| Arc::downgrade(handle))
                        });
                        if let Some(handle) = handle {
                            locked(&hub.state).guests.insert(from, (session, handle));
                            hub.tell_guests();
                            hub.tell_controller();
                        }
                    }
                    Event::Control(data) => hub.control_said(hub.me, from, &data),
                    Event::Failed(failure) => info!(?failure, "p2p share: a viewer's session failed"),
                    Event::Refused { .. } => {}
                    Event::Ended { .. } => break,
                }
            }
            if let Some(feed) = feed.upgrade() {
                feed.end(session);
            }
            let mut state = locked(&hub.state);
            if state.guests.get(&from).is_some_and(|(guest, _)| *guest == session) {
                state.guests.remove(&from);
                drop(state);
                hub.tell_controller();
            } else {
                drop(state);
            }
            if watched {
                hub.viewer_changed(&feed, false);
            }
        });
    }

    /// A viewer of our screen came or went.
    fn viewer_changed(&self, feed: &Weak<Feed>, came: bool) {
        let Some(feed) = feed.upgrade().filter(|feed| {
            self.own_screen().is_some_and(|screen| Arc::ptr_eq(&screen, feed))
        }) else {
            return;
        };
        let after = feed.watching().len();
        let before = if came { after.saturating_sub(1) } else { after + 1 };
        self.tell(Update::PluginP2pShareViewers { channel: self.channel, before, after });
    }

    /// Whether `owner` still shares `live`.
    fn goes_on(&self, owner: u64, live: u32) -> bool {
        locked(&self.state).members.get(&owner).is_some_and(|member| {
            member.camera == Some(live) || member.screen.is_some_and(|screen| screen.id == live)
        })
    }

    /// Tells once for each share why it cannot be watched.
    fn failed(&self, live: u32, reason: &'static str) {
        if locked(&self.state).told.insert(live) {
            self.tell(Update::PluginP2pShareNotice(reason));
        }
    }

    /// Asks `owner` for its share `live`: with `screen`, one with sound and the shared controller's data channel.
    fn connect(self: &Arc<Self>, owner: u64, live: u32, screen: bool) -> Peer {
        let session = rand::random();
        let (offer, offered) = oneshot::channel();
        let (mut answer, answered) = oneshot::channel();
        let (sender, events) = mpsc::unbounded_channel();
        let (reply, mut replies) = mpsc::unbounded_channel();
        locked(&self.state).waiting.insert(session, (owner, reply));
        let config = DirectConfig { audio: screen, control: screen, start: START, idle: None };
        let handle = Subscriber::direct(tokio::runtime::Handle::current(), config, offer, answered, sender);
        if screen {
            let host = Host { session, handle: Arc::downgrade(&handle), lends: false };
            locked(&self.state).hosts.insert(owner, host);
        }
        let hub = self.clone();
        tokio::spawn(async move {
            let Ok(sdp) = offered.await else {
                return;
            };
            let line = Line::Offer { to: owner, live, session, sdp };
            let mut again = tokio::time::interval(OFFER_AGAIN);
            loop {
                tokio::select! {
                    () = answer.closed() => return,
                    _ = again.tick() => hub.say(&line),
                    reply = replies.recv() => {
                        match reply {
                            Some(Ok(sdp)) => { let _ = answer.send(sdp); }
                            Some(Err(true)) => hub.failed(live, "Todas as vagas dessa transmissão P2P estão ocupadas."),
                            Some(Err(false)) | None => {}
                        }
                        return;
                    }
                }
            }
        });
        Peer { hub: self.clone(), owner, session, handle, events }
    }
}

/// How many viewers a share of ours takes.
fn max_viewers() -> usize {
    crate::plugins::with(|state| state.value("P2PShare", "maxViewers").as_f64())
        .map_or(4, |count| count.clamp(1., 10.) as usize)
}

/// A share being watched. Dropping it ends the session and tells its owner.
struct Peer {
    hub: Arc<Hub>,
    owner: u64,
    session: u32,
    handle: Arc<SubHandle>,
    events: mpsc::UnboundedReceiver<SubEvent>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        let mut state = locked(&self.hub.state);
        state.waiting.remove(&self.session);
        if state.hosts.get(&self.owner).is_some_and(|host| host.session == self.session) {
            state.hosts.remove(&self.owner);
        }
        drop(state);
        self.hub.tell_controller();
        self.hub.say(&Line::Bye { to: self.owner, session: self.session });
    }
}

const UNREACHABLE: &str = "Não deu para conectar direto a quem está transmitindo. A rede de um dos lados não permite P2P.";

/// What the call's members say: who, and the message.
pub(crate) type Inbox = mpsc::UnboundedReceiver<(u64, Vec<u8>)>;

/// What the app asks of the plugin's network side.
pub(crate) enum Command {
    /// A call's hub starts to listen.
    Open { hub: Weak<Hub>, inbox: Inbox },
    /// Watches `live`, `key`'s owner's screen, on its stream tile.
    Screen {
        hub: Arc<Hub>,
        key: dc_voice::streams::StreamKey,
        live: Live,
        video: dc_voice::VideoHub,
        controls: dc_voice::StreamControls,
        generation: u64,
    },
    /// Opens a shared controller session with `host`'s screen ([`Hub::controller`]).
    Controller { hub: Arc<Hub>, host: u64, reply: oneshot::Sender<ControllerEnds> },
    /// Watches `owner`'s camera until `stop`'s sender goes.
    Camera { hub: Arc<Hub>, owner: u64, live: u32, video: dc_voice::VideoHub, stop: watch::Receiver<()>, generation: u64 },
    /// Shares our camera until `stop`'s sender goes.
    OwnCamera { hub: Arc<Hub>, device: String, video: dc_voice::VideoHub, stop: watch::Receiver<()>, generation: u64 },
}

pub(super) fn run(command: Command, updates: mpsc::UnboundedSender<Update>) {
    match command {
        Command::Open { hub, inbox } => {
            if let Some(hub) = hub.upgrade() {
                let _ = hub.updates.set(updates);
            }
            tokio::spawn(listen(hub, inbox));
        }
        Command::Controller { hub, host, reply } => {
            let _ = reply.send(hub.controller(host));
        }
        Command::Screen { hub, key, live, video, controls, generation } => {
            tokio::spawn(async move {
                let send = |event| {
                    let _ = updates.send(Update::Stream { generation, key, event });
                };
                let reason = watch_screen(&hub, key.owner(), live, &video, &controls, &send).await;
                send(dc_voice::StreamEvent::Ended { reason });
            });
        }
        Command::Camera { hub, owner, live, video, mut stop, generation } => {
            tokio::spawn(async move {
                tokio::select! {
                    _ = stop.changed() => {}
                    () = watch_camera(&hub, owner, live, &video) => {}
                }
                let _ = updates.send(Update::PluginP2pShareCameraEnded { owner, generation });
            });
        }
        Command::OwnCamera { hub, device, video, stop, generation } => {
            tokio::spawn(async move {
                let up = || {
                    let _ = updates.send(Update::PluginP2pShareCamera { generation, result: Ok(()) });
                };
                if let Err(reason) = share_camera(&hub, device, video, stop, up).await {
                    let _ = updates.send(Update::PluginP2pShareCamera { generation, result: Err(reason) });
                }
            });
        }
    }
}

/// A hub's life: what the members say, and what we share said to them.
async fn listen(hub: Weak<Hub>, mut inbox: Inbox) {
    if let Some(hub) = hub.upgrade() {
        hub.say(&Line::Hello);
    }
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let (mut said, mut said_at) = ((None, None), Instant::now());
    loop {
        tokio::select! {
            message = inbox.recv() => {
                let (Some((from, message)), Some(hub)) = (message, hub.upgrade()) else {
                    return;
                };
                if from != hub.me && let Some(line) = unpack(&message) {
                    hub.heard(from, line);
                }
            }
            _ = tick.tick() => {
                let Some(hub) = hub.upgrade() else {
                    return;
                };
                let ours = hub.ours();
                // The end of a share is said again like the share itself: it may be lost on the way too. While the
                // call takes nothing (alone in it, or connecting), the line that waits is enough.
                if ours != said || (said_at.elapsed() >= ANNOUNCE && ours != (None, None) && !hub.side.pending()) {
                    let ended = ours == (None, None);
                    hub.announce();
                    if ended {
                        hub.announce();
                    }
                    (said, said_at) = (ours, Instant::now());
                }
                let mut state = locked(&hub.state);
                let before = state.members.len();
                state.members.retain(|_, member| member.seen.elapsed() < FORGET);
                let forgot = state.members.len() != before;
                drop(state);
                if forgot {
                    hub.tell(Update::PluginP2pShare { started: None });
                }
            }
        }
    }
}

/// Hands a received picture to the decoders, and asks for a keyframe when they need one.
fn show(external: &dc_voice::ExternalStream, session: &SubHandle, event: &SubEvent) {
    let SubEvent::Video { codec, data, rtp_time, keyframe, .. } = event else {
        return;
    };
    let codec = match codec {
        dc_livekit::VideoCodec::H264 => dc_media::decode::Codec::H264,
        dc_livekit::VideoCodec::Vp8 => dc_media::decode::Codec::Vp8,
    };
    if external.video(codec, data, *rtp_time as u32, *keyframe) {
        session.request_keyframe();
    }
}

async fn watch_screen(
    hub: &Arc<Hub>,
    owner: u64,
    live: Live,
    video: &dc_voice::VideoHub,
    controls: &dc_voice::StreamControls,
    send: &impl Fn(dc_voice::StreamEvent),
) -> dc_voice::DisconnectReason {
    use dc_voice::{DisconnectReason, StreamEvent};
    let external = dc_voice::ExternalStream::new(video, owner);
    let mut peer = hub.connect(owner, live.id, true);
    send(StreamEvent::Quality { height: (live.height > 0).then_some(live.height), fps: live.fps });
    let mut look = tokio::time::interval(Duration::from_millis(500));
    let (mut shown, mut sequence) = (false, 0u16);
    loop {
        tokio::select! {
            () = controls.stopped() => return DisconnectReason::Requested,
            _ = look.tick() => if !hub.goes_on(owner, live.id) {
                return DisconnectReason::Requested;
            },
            event = peer.events.recv() => match event {
                Some(SubEvent::Connected) => send(StreamEvent::Connected),
                Some(event @ SubEvent::Video { keyframe, .. }) => {
                    if keyframe && !shown {
                        shown = true;
                        send(StreamEvent::Live { privacy_code: None });
                    }
                    show(&external, &peer.handle, &event);
                }
                Some(SubEvent::Audio { opus, rtp_time, .. }) => {
                    sequence = sequence.wrapping_add(1);
                    external.opus(&opus, sequence, rtp_time as u32);
                }
                Some(SubEvent::Control(data)) => hub.control_said(owner, owner, &data),
                Some(SubEvent::Failed(_) | SubEvent::Ended) | None => {
                    if !hub.goes_on(owner, live.id) {
                        return DisconnectReason::Requested;
                    }
                    if !shown {
                        hub.failed(live.id, UNREACHABLE);
                    }
                    return DisconnectReason::Failed("p2p share");
                }
                Some(_) => {}
            },
        }
    }
}

async fn watch_camera(hub: &Arc<Hub>, owner: u64, live: u32, video: &dc_voice::VideoHub) {
    let external = dc_voice::ExternalStream::camera(video, owner);
    let mut peer = hub.connect(owner, live, false);
    let mut shown = false;
    while let Some(event) = peer.events.recv().await {
        match event {
            SubEvent::Video { .. } => {
                shown = true;
                show(&external, &peer.handle, &event);
            }
            SubEvent::Failed(_) | SubEvent::Ended => break,
            _ => {}
        }
    }
    if !shown && hub.goes_on(owner, live) {
        hub.failed(live, UNREACHABLE);
    }
}

async fn share_camera(
    hub: &Arc<Hub>,
    device: String,
    video: dc_voice::VideoHub,
    mut stop: watch::Receiver<()>,
    up: impl Fn(),
) -> Result<(), String> {
    use dc_media::camera::{self, Camera};
    use dc_voice::StreamMirror as _;
    // A quick off and on, or another device, waits for the camera before it to be released.
    static ACTIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _active = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        active = ACTIVE.lock() => active,
    };
    let feed = Feed::new(camera::HEIGHT as u32, 0);
    let (sink, me, stopped) = (Arc::downgrade(&feed), hub.me, stop.clone());
    let capture = tokio::task::spawn_blocking(move || {
        Camera::start((!device.is_empty()).then_some(device.as_str()), move |frame| {
            if stopped.has_changed().is_err() {
                return;
            }
            video.camera_picture(me, frame.preview);
            if let (Some(frame), Some(feed)) = (frame.encoded, sink.upgrade()) {
                feed.video(&frame);
            }
        })
        .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("Camera worker: {error}"))??;
    locked(&hub.state).camera = Arc::downgrade(&feed);
    up();
    let mut poll = tokio::time::interval(Duration::from_millis(60));
    let result = loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break Ok(()),
            _ = poll.tick() => {
                if capture.finished() {
                    break Err(capture.error().unwrap_or_else(|| "The camera stopped".into()));
                }
                if feed.take_keyframe_request() {
                    capture.force_keyframe();
                }
            }
        }
    };
    drop(feed);
    // The device is free before the next camera may open.
    let _ = tokio::task::spawn_blocking(move || drop(capture)).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two clients of a call, joined by what their side channels would carry.
    struct Pair {
        hubs: [Arc<Hub>; 2],
        inboxes: [Inbox; 2],
        updates: [mpsc::UnboundedReceiver<Update>; 2],
    }

    /// Carries what waits in `from`'s channel to `to`'s, as the voice packets of a call do.
    fn carry(from: &Hub, to: &Hub) {
        while let Some(packet) = from.side.carry(&[0xF8, 0xFF, 0xFE]) {
            to.side.take(from.me, &packet).unwrap();
        }
    }

    impl Pair {
        fn new() -> Self {
            let (mut updates, mut inboxes) = (Vec::new(), Vec::new());
            let hubs = [1u64, 2].map(|me| {
                let (hub, inbox) = Hub::new(Arc::default(), 9, me);
                inboxes.push(inbox);
                let (sender, receiver) = mpsc::unbounded_channel();
                hub.updates.set(sender).unwrap();
                updates.push(receiver);
                hub
            });
            Self {
                hubs,
                inboxes: inboxes.try_into().ok().unwrap(),
                updates: updates.try_into().ok().unwrap(),
            }
        }
    }

    #[test]
    fn a_line_survives_the_trip_and_junk_does_not_pass() {
        let line = Line::Offer { to: u64::MAX, live: 3, session: 4, sdp: "v=0\r\n".repeat(400) };
        let packed = pack(&line);
        assert!(packed.len() < dc_voice::side_channel::MESSAGE_MAX);
        assert_eq!(unpack(&packed), Some(line));
        assert_eq!(unpack(b"junk"), None);
        // An inflated size past the limit is cut, and what is left is no line.
        let bomb = Line::Offer { to: 1, live: 1, session: 1, sdp: "a".repeat(LINE_MAX as usize * 4) };
        assert_eq!(unpack(&pack(&bomb)), None);
    }

    #[tokio::test]
    async fn a_share_is_known_until_it_is_said_to_be_over() {
        let mut pair = Pair::new();
        let hub = &pair.hubs[0];
        let live = Live { id: 5, height: 720, fps: 30 };
        let started = |updates: &mut mpsc::UnboundedReceiver<Update>| match updates.try_recv() {
            Ok(Update::PluginP2pShare { started }) => Some(started),
            _ => None,
        };
        hub.heard(2, Line::State { screen: Some(live), camera: None });
        assert_eq!(started(&mut pair.updates[0]), Some(Some(2)));
        assert_eq!(hub.screen_of(2), Some(live));
        // Said again: nothing new. A camera beside it: news, but no new screen.
        hub.heard(2, Line::State { screen: Some(live), camera: None });
        assert_eq!(started(&mut pair.updates[0]), None);
        hub.heard(2, Line::State { screen: Some(live), camera: Some(6) });
        assert_eq!(started(&mut pair.updates[0]), Some(None));
        assert_eq!(hub.camera_of(2), Some(6));
        assert!(hub.goes_on(2, 5) && hub.goes_on(2, 6) && !hub.goes_on(2, 7));
        hub.heard(2, Line::State { screen: None, camera: None });
        assert!(hub.screen_of(2).is_none() && !hub.goes_on(2, 5));
    }

    /// The offer and the answer as they go through a call, and media over the connection they make.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_viewer_gets_picture_and_sound_straight_from_the_sharer() {
        use dc_voice::StreamMirror as _;
        let Pair { hubs, inboxes: [to_sharer, to_viewer], updates: _updates } = Pair::new();
        let [sharer, viewer] = &hubs;
        let feed = Feed::new(720, 30);
        sharer.share_screen(&feed);
        viewer.heard(1, Line::State { screen: Some(feed.live()), camera: None });
        let live = viewer.screen_of(1).unwrap().id;

        let mut peer = viewer.connect(1, live, true);
        // Carries the lines both ways, the first of each lost: the offer said again makes up for it.
        let ways = [
            (sharer.clone(), viewer.clone(), to_viewer),
            (viewer.clone(), sharer.clone(), to_sharer),
        ];
        let wire = ways.map(|(from, to, mut inbox)| {
            tokio::spawn(async move {
                let mut lost = false;
                loop {
                    carry(&from, &to);
                    while let Ok((user, message)) = inbox.try_recv() {
                        if std::mem::replace(&mut lost, true) {
                            to.heard(user, unpack(&message).unwrap());
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        });
        let (mut pictures, mut sounds, mut timestamp) = (0, 0, 0u32);
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        tokio::time::timeout(Duration::from_secs(20), async {
            while pictures < 3 || sounds < 3 {
                tokio::select! {
                    _ = tick.tick() => {
                        let mut data = vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80];
                        data.extend([0, 0, 0, 1, 0x65]);
                        data.extend(std::iter::repeat_n(0x11, 3_000));
                        feed.video(&dc_media::EncodedFrame { data, keyframe: true, timestamp, codec: dc_media::VideoCodec::H264 });
                        feed.opus(&[0xF8, 0xFF, 0xFE]);
                        timestamp = timestamp.wrapping_add(3_000);
                    }
                    event = peer.events.recv() => match event.expect("the session goes on") {
                        SubEvent::Video { .. } => pictures += 1,
                        SubEvent::Audio { .. } => sounds += 1,
                        SubEvent::Failed(failure) => panic!("{failure:?}"),
                        _ => {}
                    },
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(sharer.screen_viewers(), [2]);
        // The viewer leaves: its goodbye frees the place.
        drop(peer);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !locked(&feed.viewers).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        for task in wire {
            task.abort();
        }
    }

    /// The shared controller over a screen share's own connection: the viewer sees the sharer once it lends, messages
    /// go both ways, and each side learns when the other is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shared_controller_talks_over_the_share() {
        /// The next event `take` makes something of.
        async fn until<T>(
            events: &mut mpsc::UnboundedReceiver<ControlEvent>,
            mut take: impl FnMut(ControlEvent) -> Option<T>,
        ) -> T {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    if let Some(found) = take(events.recv().await.expect("the session goes on")) {
                        return found;
                    }
                }
            })
            .await
            .expect("in time")
        }
        let count = |wanted: usize| {
            move |event| match event {
                ControlEvent::Participants(others) if others.len() == wanted => Some(others),
                _ => None,
            }
        };
        let said = |event| match event {
            ControlEvent::Message { from, payload } => Some((from, payload)),
            _ => None,
        };
        let Pair { hubs, inboxes: [mut to_sharer, mut to_viewer], updates: _updates } = Pair::new();
        let [sharer, viewer] = hubs;
        let feed = Feed::new(720, 30);
        sharer.share_screen(&feed);
        viewer.heard(1, Line::State { screen: Some(feed.live()), camera: None });
        let wire = tokio::spawn({
            let (sharer, viewer) = (sharer.clone(), viewer.clone());
            async move {
                loop {
                    carry(&sharer, &viewer);
                    carry(&viewer, &sharer);
                    while let Ok((user, message)) = to_viewer.try_recv() {
                        viewer.heard(user, unpack(&message).unwrap());
                    }
                    while let Ok((user, message)) = to_sharer.try_recv() {
                        sharer.heard(user, unpack(&message).unwrap());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        });
        let mut peer = viewer.connect(1, feed.live().id, true);
        let (leave, mut left) = oneshot::channel::<()>();
        let watching = tokio::spawn({
            let viewer = viewer.clone();
            async move {
                loop {
                    tokio::select! {
                        _ = &mut left => return,
                        event = peer.events.recv() => if let Some(SubEvent::Control(data)) = event {
                            viewer.control_said(1, 1, &data);
                        },
                    }
                }
            }
        });

        let (guest, mut guest_events) = viewer.controller(1);
        let (host, mut host_events) = sharer.controller(1);
        let others = until(&mut guest_events, count(1)).await;
        assert_eq!((others[0].identity.clone(), others[0].name.as_str()), (identity(1), "host-1"));
        let others = until(&mut host_events, count(1)).await;
        assert_eq!((others[0].identity.clone(), others[0].name.as_str()), (identity(2), "2"));

        guest.send(vec![identity(1)], b"press".to_vec()).unwrap();
        assert_eq!(until(&mut host_events, said).await, (identity(2), b"press".to_vec()));
        // One for someone else stays here.
        host.send(vec![identity(3)], b"no".to_vec()).unwrap();
        host.send(vec![identity(2)], b"ok".to_vec()).unwrap();
        assert_eq!(until(&mut guest_events, said).await, (identity(1), b"ok".to_vec()));

        // The sharer takes the controller back, lends it again, and the viewer stops watching.
        drop(host);
        until(&mut guest_events, count(0)).await;
        let (_host, mut host_events) = sharer.controller(1);
        until(&mut guest_events, count(1)).await;
        until(&mut host_events, count(1)).await;
        leave.send(()).unwrap();
        watching.await.unwrap();
        until(&mut guest_events, count(0)).await;
        until(&mut host_events, count(0)).await;
        wire.abort();
    }

    #[tokio::test]
    async fn a_full_share_and_one_that_is_over_refuse() {
        let mut pair = Pair::new();
        let sharer = &pair.hubs[0];
        let feed = Feed::new(720, 30);
        sharer.share_screen(&feed);
        let live = feed.live().id;
        for user in 0..max_viewers() as u32 {
            locked(&feed.viewers).push(Viewer { user: 100 + u64::from(user), session: user, up: None });
        }
        sharer.heard(2, Line::Offer { to: 1, live, session: 77, sdp: String::new() });
        sharer.heard(2, Line::Offer { to: 1, live: live.wrapping_add(1), session: 78, sdp: String::new() });
        // Someone else's offer is not ours to answer.
        sharer.heard(2, Line::Offer { to: 3, live, session: 79, sdp: String::new() });
        carry(sharer, &pair.hubs[1]);
        let said: Vec<_> =
            std::iter::from_fn(|| pair.inboxes[1].try_recv().ok()).filter_map(|(_, message)| unpack(&message)).collect();
        assert_eq!(
            said,
            [
                Line::Refused { to: 2, session: 77, full: true },
                Line::Refused { to: 2, session: 78, full: false },
            ]
        );
    }
}
