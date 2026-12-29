//! P2P Share (Cordrust's own): while it is on, the call's screen and camera buttons share straight with the members
//! who have it too, with no Go Live, no Discord video and no server. `net::p2p_share` has the connections; this side
//! holds what belongs to the call and puts the shares on the call's tiles.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dc_state::Id;
use gpui::Context;
use tokio::sync::watch;

use super::super::voice_video::Started;
use super::plugin_notifications::{Action, Notification};
use crate::net::Request;
use crate::net::p2p_share::{Command, Feed, Hub, Live};
use crate::ui::Root;

static GENERATION: AtomicU64 = AtomicU64::new(1);
/// How long a camera that could not be reached waits before it is asked for again.
const CAMERA_AGAIN: Duration = Duration::from_secs(15);

/// What the plugin holds of a call.
#[derive(Default)]
pub(crate) struct P2pCall {
    hub: Option<Arc<Hub>>,
    own_camera: Option<Lease>,
    cameras: HashMap<Id, Watched>,
}

/// A camera shared or watched: dropping it ends that.
struct Lease {
    generation: u64,
    _stop: watch::Sender<()>,
}

struct Watched {
    lease: Lease,
    live: u32,
    ended: Option<Instant>,
}

fn lease() -> (Lease, watch::Receiver<()>) {
    let (stop, stopped) = watch::channel(());
    (Lease { generation: GENERATION.fetch_add(1, Ordering::Relaxed), _stop: stop }, stopped)
}

impl P2pCall {
    /// Our camera goes to the peers, so Discord is not told of one.
    pub(crate) fn publishing(&self) -> bool {
        self.own_camera.is_some()
    }

    pub(crate) fn viewing(&self, owner: Id) -> bool {
        self.cameras.get(&owner).is_some_and(|camera| camera.ended.is_none())
    }
}

impl Root {
    /// Whether the screen and camera buttons are the plugin's. Never in a capture run, which shares with no one.
    pub(in crate::ui) fn p2p_takes_shares(&self) -> bool {
        !crate::plugins::bypassed() && crate::plugin_on!("P2PShare") && !crate::storage::is_capture_run()
    }

    /// The call's hub, opened when it has none yet.
    fn p2p_hub(&mut self) -> Option<Arc<Hub>> {
        let me = self.stores.current_user.as_ref()?.id;
        let call = self.call.as_mut()?;
        if call.p2p.hub.is_none() {
            let (hub, inbox) = Hub::new(call.controls.side_channel(), call.channel, me);
            let open = Command::Open { hub: Arc::downgrade(&hub), inbox };
            self.requests.send(Request::PluginP2pShare(open)).ok()?;
            call.p2p.hub = Some(hub);
        }
        call.p2p.hub.clone()
    }

    pub(in crate::ui) fn p2p_open_hub(&self) -> Option<&Arc<Hub>> {
        self.call.as_ref()?.p2p.hub.as_ref()
    }

    /// The screen `user` shares peer to peer.
    pub(in crate::ui) fn p2p_screen(&self, user: Id) -> Option<Live> {
        self.p2p_open_hub()?.screen_of(user)
    }

    /// Whether `user` shares a camera peer to peer.
    pub(in crate::ui) fn p2p_camera(&self, user: Id) -> bool {
        self.p2p_open_hub().is_some_and(|hub| hub.camera_of(user).is_some())
    }

    /// Whether `user`'s screen goes outside Discord: a FockyTV live or a P2P share.
    pub(in crate::ui) fn shares_outside_discord(&self, user: Id) -> bool {
        self.p2p_screen(user).is_some() || self.fockytv_live(user).is_some()
    }

    /// Who watches our P2P screen.
    pub(in crate::ui) fn p2p_viewers(&self) -> Vec<Id> {
        self.p2p_open_hub().map_or_else(Vec::new, |hub| hub.screen_viewers())
    }

    /// A share of our screen starts, or goes on with `carried` at another quality or from another source.
    pub(in crate::ui) fn p2p_share_screen(
        &mut self,
        controls: &dc_voice::StreamControls,
        started: &Started,
        carried: Option<Arc<dyn dc_voice::StreamMirror>>,
    ) {
        let Some(hub) = self.p2p_hub() else {
            return;
        };
        let (resolution, fps) = started.quality;
        let feed = match (carried, hub.own_screen()) {
            (Some(carried), Some(feed)) if std::ptr::addr_eq(Arc::as_ptr(&carried), Arc::as_ptr(&feed)) => {
                feed.set_quality(resolution.height(), fps);
                feed
            }
            _ => Feed::new(resolution.height(), fps),
        };
        hub.share_screen(&feed);
        // From here the capture holds the feed: the share lasts as long as it does.
        controls.set_mirror(Some(feed));
    }

    /// Watches `live` on the stream tile of `key`'s owner.
    pub(in crate::ui) fn p2p_watch_screen(
        &self,
        key: dc_voice::streams::StreamKey,
        live: Live,
        controls: dc_voice::StreamControls,
        generation: u64,
    ) {
        if let (Some(call), Some(hub)) = (&self.call, self.p2p_open_hub()) {
            let _ = self.requests.send(Request::PluginP2pShare(Command::Screen {
                hub: hub.clone(),
                key,
                live,
                video: call.controls.hub(),
                controls,
                generation,
            }));
        }
    }

    pub(in crate::ui) fn p2p_camera_start(&mut self, device: String) {
        let Some(hub) = self.p2p_hub() else {
            return;
        };
        let Some(call) = self.call.as_mut() else {
            return;
        };
        let (lease, stop) = lease();
        let _ = self.requests.send(Request::PluginP2pShare(Command::OwnCamera {
            hub,
            device,
            video: call.controls.hub(),
            stop,
            generation: lease.generation,
        }));
        call.p2p.own_camera = Some(lease);
    }

    pub(in crate::ui) fn p2p_camera_stop(&mut self) {
        if self.call.as_mut().and_then(|call| call.p2p.own_camera.take()).is_some() {
            self.on_video_event(&dc_voice::Event::VideoState { camera: false });
        }
    }

    /// Our camera opened, or failed.
    pub(in crate::ui) fn p2p_camera_result(&mut self, generation: u64, result: Result<(), String>) {
        let current = self.call.as_ref().and_then(|call| call.p2p.own_camera.as_ref());
        if current.is_none_or(|camera| camera.generation != generation) {
            return;
        }
        match result {
            Ok(()) => {
                self.on_video_event(&dc_voice::Event::VideoState { camera: true });
            }
            Err(reason) => {
                self.p2p_camera_stop();
                self.on_video_event(&dc_voice::Event::CameraFailed { reason });
            }
        }
    }

    pub(in crate::ui) fn p2p_camera_ended(&mut self, owner: Id, generation: u64) {
        if let Some(camera) = self.call.as_mut().and_then(|call| call.p2p.cameras.get_mut(&owner))
            && camera.lease.generation == generation
        {
            camera.ended = Some(Instant::now());
        }
    }

    /// Someone in the call shares, or no longer does. `started`: a new screen, which sounds as a Go Live does.
    pub(in crate::ui) fn p2p_shares_changed(&mut self, started: Option<Id>, cx: &mut Context<Self>) {
        if started.is_some()
            && let Some(call) = &self.call
            && !self.room(call.guild, call.channel).is_silent()
        {
            crate::sounds::play_event("stream_started");
        }
        self.p2p_sync(cx);
    }

    /// Follows the switch, the call and its members: the hub is open while the plugin is on in a call, and every
    /// camera shared in it is watched.
    pub(in crate::ui) fn p2p_sync(&mut self, cx: &mut Context<Self>) {
        if !self.p2p_takes_shares() {
            // Switched off in a call: what goes through the plugin ends with it.
            if let Some(hub) = self.p2p_open_hub().cloned() {
                self.p2p_camera_stop();
                if hub.own_screen().is_some() {
                    self.stream_stop(cx);
                }
                for owner in hub.sharing_screen() {
                    self.stream_stop_of(owner, cx);
                }
                if let Some(call) = self.call.as_mut() {
                    call.p2p = P2pCall::default();
                }
            }
            return;
        }
        if !self.call.as_ref().is_some_and(|call| call.connected) {
            return;
        }
        let (Some(hub), Some(call)) = (self.p2p_hub(), self.call.as_ref()) else {
            return;
        };
        let members = self.stores.voice_members(call.guild, call.channel);
        hub.keep_members(|user| members.iter().any(|state| state.user_id == user));
        let wanted: HashMap<Id, u32> = members
            .iter()
            .map(|state| state.user_id)
            .filter(|user| !crate::ui::call_menus::video_disabled(*user))
            .filter_map(|user| Some((user, hub.camera_of(user)?)))
            .collect();
        let Some(call) = self.call.as_mut() else {
            return;
        };
        call.p2p.cameras.retain(|owner, camera| {
            wanted.get(owner) == Some(&camera.live)
                && camera.ended.is_none_or(|at| at.elapsed() < CAMERA_AGAIN)
        });
        for (owner, live) in wanted {
            if call.p2p.cameras.contains_key(&owner) {
                continue;
            }
            let (lease, stop) = lease();
            let _ = self.requests.send(Request::PluginP2pShare(Command::Camera {
                hub: hub.clone(),
                owner,
                live,
                video: call.controls.hub(),
                stop,
                generation: lease.generation,
            }));
            call.p2p.cameras.insert(owner, Watched { lease, live, ended: None });
        }
    }

    pub(in crate::ui) fn p2p_notify(&mut self, body: &str, cx: &mut Context<Self>) {
        let focused = self.notification_focused;
        self.plugin_notify(
            Notification { title: "P2P Share".to_owned(), body: body.to_owned(), icon: None, action: Action::None },
            focused,
            cx,
        );
    }
}
