//! Camera capture and subscriptions owned by the current call.

use super::channel_in;
use crate::net::{
    Request,
    fockytv::{CameraMode, CameraRequest},
};
use crate::ui::Root;
use dc_state::Id;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static CAMERA_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(crate) struct Cameras {
    own: Option<CameraLease>,
    remote: HashMap<Id, CameraLease>,
}

struct CameraLease {
    generation: u64,
    channel: Id,
    room: String,
    server: &'static str,
    retry_at: Option<Instant>,
    // Closing the last sender stops capture/subscription, including when the call is dropped.
    _stop: tokio::sync::watch::Sender<()>,
}

impl Cameras {
    pub(crate) fn publishing(&self) -> bool {
        self.own.is_some()
    }

    pub(crate) fn viewing(&self, owner: Id) -> bool {
        self.remote
            .get(&owner)
            .is_some_and(|lease| lease.retry_at.is_none())
    }
}

fn start_camera(
    requests: &crate::net::Requests,
    call: &crate::ui::voice::Call,
    server: &'static str,
    owner: Id,
    local_user: Id,
    room: String,
    mode: CameraMode,
) -> Option<CameraLease> {
    let (stop, receive) = tokio::sync::watch::channel(());
    let generation = CAMERA_GENERATION.fetch_add(1, Ordering::Relaxed);
    requests
        .send(Request::PluginFockyTvCamera(CameraRequest {
            room: room.clone(),
            server,
            owner,
            local_user,
            hub: call.controls.hub(),
            generation,
            stop: receive,
            mode,
        }))
        .ok()?;
    Some(CameraLease {
        generation,
        channel: call.channel,
        room,
        server,
        retry_at: None,
        _stop: stop,
    })
}

impl Root {
    fn fockytv_remote_camera_room(&self, user: Id) -> Option<String> {
        if !self.fockytv_takes_go_live()
            || self.stores.current_user.as_ref().is_some_and(|me| me.id == user)
        {
            return None;
        }
        let key = dc_fockytv::camera_key(&self.user_of(user).username).ok()?;
        crate::plugins::fockytv::live_of(&key).map(|live| live.key)
    }

    /// The voice list shows that the camera is on even if its video is hidden or reconnecting.
    pub(in crate::ui) fn camera_badge(&self, state: &dc_state::VoiceState) -> bool {
        state.self_video
            || self.call.as_ref().is_some_and(|call| {
                call.camera && call.channel == state.channel_id
                    && self.stores.current_user.as_ref().is_some_and(|me| me.id == state.user_id)
            })
            || self.fockytv_remote_camera_room(state.user_id).is_some()
            || self.p2p_camera(state.user_id)
    }

    pub(in crate::ui) fn fockytv_camera_start(&mut self, device: String) {
        let (Some(me), Some(call)) = (self.stores.current_user.as_ref(), self.call.as_ref()) else {
            return;
        };
        let Ok(room) = dc_fockytv::camera_key(&me.username) else {
            self.on_video_event(&dc_voice::Event::CameraFailed {
                reason: dc_fockytv::InvalidKey.to_string(),
            });
            return;
        };
        let server = dc_fockytv::server(&crate::plugins::with(channel_in));
        let lease = start_camera(
            &self.requests,
            call,
            server,
            me.id,
            me.id,
            room,
            CameraMode::Publish { device },
        );
        if let Some(call) = self.call.as_mut() {
            call.fockytv_cameras.own = lease;
        }
    }

    pub(in crate::ui) fn fockytv_camera_stop(&mut self) {
        if self
            .call
            .as_mut()
            .and_then(|call| call.fockytv_cameras.own.take())
            .is_some()
        {
            self.on_video_event(&dc_voice::Event::VideoState { camera: false });
        }
    }

    pub(in crate::ui) fn fockytv_camera_result(
        &mut self,
        generation: u64,
        result: Result<(), String>,
    ) {
        if !self
            .call
            .as_ref()
            .and_then(|call| call.fockytv_cameras.own.as_ref())
            .is_some_and(|camera| camera.generation == generation)
        {
            return;
        }
        match result {
            Ok(()) => {
                self.on_video_event(&dc_voice::Event::VideoState { camera: true });
            }
            Err(reason) => {
                self.fockytv_camera_stop();
                self.on_video_event(&dc_voice::Event::CameraFailed { reason });
            }
        }
    }

    pub(in crate::ui) fn fockytv_camera_ended(&mut self, owner: Id, generation: u64) {
        if let Some(lease) = self
            .call
            .as_mut()
            .and_then(|call| call.fockytv_cameras.remote.get_mut(&owner))
            && lease.generation == generation
        {
            lease.retry_at = Some(Instant::now() + Duration::from_secs(5));
        }
    }

    pub(in crate::ui) fn fockytv_sync_cameras(&mut self) {
        self.sync_camera_sounds();
        let Some(call) = self.call.as_ref() else {
            return;
        };
        let enabled = self.fockytv_takes_go_live();
        let server = dc_fockytv::server(&crate::plugins::with(channel_in));
        if call.fockytv_cameras.own.as_ref().is_some_and(|camera| {
            !enabled || camera.channel != call.channel || camera.server != server
        }) {
            self.fockytv_camera_stop();
        }
        let (Some(call), Some(me)) = (self.call.as_ref(), self.stores.current_user.as_ref()) else {
            return;
        };
        let mut rooms = HashMap::new();
        if enabled && call.connected {
            for state in self.stores.voice_members(call.guild, call.channel) {
                let owner = state.user_id;
                if owner != me.id
                    && !state.self_video
                    && !crate::ui::call_menus::video_disabled(owner)
                    && let Some(room) = self.fockytv_remote_camera_room(owner)
                {
                    rooms.insert(owner, room);
                }
            }
        }
        let Some(call) = self.call.as_mut() else {
            return;
        };
        let now = Instant::now();
        let channel = call.channel;
        call.fockytv_cameras.remote.retain(|owner, lease| {
            lease.channel == channel
                && lease.server == server
                && rooms.get(owner) == Some(&lease.room)
                && lease.retry_at.is_none_or(|at| now < at)
        });
        for (owner, room) in rooms {
            if !call.fockytv_cameras.remote.contains_key(&owner)
                && let Some(lease) = start_camera(
                    &self.requests,
                    call,
                    server,
                    owner,
                    me.id,
                    room,
                    CameraMode::Watch {
                        viewer: me.username.to_lowercase(),
                    },
                )
            {
                call.fockytv_cameras.remote.insert(owner, lease);
            }
        }
    }
}
