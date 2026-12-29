//! FockyTV's hook (a Vencord user plugin, `FelipeMayerDev/fockytv-vencord-plugin`, GPL-3.0-or-later): a Go Live of ours
//! starts its live on the FockyTV server when the plugin is on, and what becomes of that live is told as a notification
//! (`plugin_notifications.rs`). The live itself is `net`'s (`net::fockytv`): this side reads the settings and sends
//! the request. On the insider channel the plugin carries the soundboard (`soundboardEnabled` of the original): a
//! sound played goes to the live's watch room instead of the channel, and the room's sounds are heard here.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use dc_state::{Id, permissions};
use gpui::Context;

use super::super::voice_video::Started;
use super::plugin_notifications::{Action, Notification};
use crate::plugins::State;
use crate::plugins::fockytv::{Settings, Share};
use crate::ui::Root;

/// FockyTV's `updateBranch`: the server the live goes to, `main` for any other name.
fn channel_in(state: &State) -> String {
    match state.value("FockyTV", "updateBranch").as_str() {
        Some(channel @ ("main" | "insider")) => channel.to_owned(),
        _ => dc_fockytv::MAIN.to_owned(),
    }
}

/// The plugin carries the soundboard (`soundboardEnabled` of the original): with the plugin on and the insider
/// channel picked, and never from a capture run, where no sound is for a real room.
pub(in crate::ui) fn soundboard_enabled() -> bool {
    !crate::plugins::bypassed()
        && crate::plugin_on!("FockyTV")
        && crate::plugins::with(settings_in).channel == "insider"
}

/// A played sound goes out at most once a second (`lastSoundSent` of the original).
static SENT: Mutex<Option<Instant>> = Mutex::new(None);
/// A member's sounds are heard at most once a second (`soundCooldowns` of the original, one second each). A list,
/// for a static's sake: the members a call has are few.
static HEARD: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

mod camera;
pub(crate) use camera::Cameras;

/// What a live reads of the settings.
fn settings_in(state: &State) -> Settings {
    Settings {
        channel: channel_in(state),
        title: state
            .value("FockyTV", "liveTitle")
            .as_str()
            .unwrap_or("")
            .to_owned(),
        style: dc_fockytv::live_style(state.value("FockyTV", "liveStyle").as_str().unwrap_or("")),
    }
}

impl Root {
    pub(in crate::ui) fn fockytv_live_start_sound(&self, added: &[String]) {
        let Some(call) = &self.call else { return };
        if added.is_empty() || self.room(call.guild, call.channel).is_silent() {
            return;
        }
        if self.stores.voice_members(call.guild, call.channel).into_iter().any(|state| {
            !state.self_stream
                && self.fockytv_live(state.user_id).is_some()
                && added.contains(&self.user_of(state.user_id).username.to_lowercase())
        }) {
            crate::sounds::play_event("stream_started");
        }
    }

    /// `user`'s FockyTV live, when they are someone else in a call with one (the plugin's `liveOwners`: the owner's
    /// username is a live's key on the server). Their Go Live goes to FockyTV, not Discord: the tile, the badge and
    /// watching follow the live, not `self_stream`.
    pub(in crate::ui) fn fockytv_live(&self, user: Id) -> Option<crate::plugins::fockytv::Live> {
        if crate::plugins::bypassed() || !crate::plugin_on!("FockyTV") {
            return None;
        }
        if self.stores.current_user.as_ref().map(|me| me.id) == Some(user) {
            return None;
        }
        crate::plugins::fockytv::live_of(&self.user_of(user).username)
    }

    /// Whether `state`'s user goes live, for the voice list's LIVE badge: Discord's `self_stream`, someone's FockyTV
    /// live, or our own Go Live, which with FockyTV on has no Discord stream to set `self_stream`.
    pub(in crate::ui) fn goes_live(&self, state: &dc_state::VoiceState) -> bool {
        state.self_stream
            || self.shares_outside_discord(state.user_id)
            || (self.stores.current_user.as_ref().map(|me| me.id) == Some(state.user_id) && self.own_stream_active())
    }

    /// Whether a Go Live of ours goes only to FockyTV (its LiveKit) and not to Discord at all: with FockyTV on, as the
    /// Vencord plugin does. Never in a capture run, whose requests to FockyTV are refused.
    pub(in crate::ui) fn fockytv_takes_go_live(&self) -> bool {
        !crate::plugins::bypassed() && crate::plugin_on!("FockyTV") && !crate::storage::is_capture_run()
    }

    /// A Go Live of ours starts (`stream_start_with`), or goes on under a new Discord stream with `carried`: with
    /// FockyTV on, its live starts with it, or goes on with it.
    pub(in crate::ui) fn fockytv_go_live(
        &self,
        controls: &dc_voice::StreamControls,
        started: &Started,
        source: dc_voice::StreamSource,
        carried: Option<std::sync::Arc<dyn dc_voice::StreamMirror>>,
    ) {
        if crate::plugins::bypassed() || !crate::plugin_on!("FockyTV") {
            return;
        }
        let Some(me) = self.stores.current_user.as_ref() else {
            return;
        };
        let Some(call) = self.call.as_ref() else {
            return;
        };
        let (resolution, fps) = started.quality;
        let (bitrate, sound, width, height) = match source {
            dc_voice::StreamSource::Screen(settings) => {
                (settings.bitrate, settings.audio, settings.width, settings.height)
            }
            dc_voice::StreamSource::Device(device) => (
                device.settings.bitrate,
                device.sound,
                device.settings.width,
                device.settings.height,
            ),
            dc_voice::StreamSource::Synthetic {
                bitrate,
                width,
                height,
                ..
            } => (bitrate, false, width, height),
        };
        let settings = crate::plugins::with(settings_in);
        let share = Share {
            username: me.username.clone(),
            display_name: me
                .global_name
                .clone()
                .unwrap_or_else(|| me.username.clone()),
            owner_id: me.id.to_string(),
            audio: sound,
            channel: call.channel,
            // A call in a DM (guild 0) has no announcement.
            guild: (call.guild != 0).then_some(call.guild),
            source: started.name.clone(),
            // What the server keeps with the publisher for every plugin to read: the height the share is capped at
            // (0 for the source's own size), its pictures a second, and the owner's style.
            quality: dc_fockytv::Quality {
                resolution: resolution.height(),
                fps,
                style: settings.style,
            },
            bitrate,
            width,
            height,
        };
        let _ = self.requests.send(crate::net::Request::PluginFockyTv {
            controls: controls.clone(),
            share,
            settings,
            carried,
        });
    }

    /// What became of the live (`Update::PluginFockyTv`), as the plugin's notification.
    pub(in crate::ui) fn plugin_fockytv_notify(
        &mut self,
        notice: crate::plugins::fockytv::Notice,
        cx: &mut Context<Self>,
    ) {
        let focused = self.notification_focused;
        self.plugin_notify(
            Notification {
                title: notice.title.to_owned(),
                body: notice.body,
                icon: None,
                action: Action::None,
            },
            focused,
            cx,
        );
    }

    /// A sound the owner pressed, when the plugin carries the soundboard (`playSoundboard` of the original): it
    /// goes to the watch room's members instead of the channel, and is heard here. What the original checks, this
    /// checks too: the call's own permissions for a sound in a guild's channel, a sound at most once a second, and
    /// a clip the room would refuse. `false` leaves the sound to the app as it always was; `true` is the plugin's,
    /// played here or not at all.
    pub(in crate::ui) fn fockytv_soundboard(
        &mut self,
        sound_id: &str,
        volume: f64,
        cx: &mut Context<Self>,
    ) -> bool {
        if !soundboard_enabled() {
            return false;
        }
        let Some(call) = self.call.as_ref() else {
            return false;
        };
        // A guild's sound has to be allowed of the channel; the original asks `SPEAK` and `USE_SOUNDBOARD`, and a
        // refused one does not play anywhere.
        if let Some(guild) = self.stores.guild(call.guild) {
            let Some(channel) = guild
                .channels
                .iter()
                .find(|channel| channel.id == call.channel)
            else {
                return false;
            };
            let Some(me) = self.stores.me() else {
                return false;
            };
            if !permissions::can_in_channel(
                guild,
                channel,
                me,
                permissions::SPEAK | permissions::USE_SOUNDBOARD,
            ) {
                return true;
            }
        }
        // The clip is the room's, and a played sound goes out at most once a second.
        let Ok(clip) = dc_fockytv::jam::clip(sound_id, volume) else {
            return true;
        };
        let now = Instant::now();
        let mut sent = SENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if now.duration_since(sent.unwrap_or(now - Duration::from_secs(1))) < Duration::from_secs(1)
        {
            return true;
        }
        *sent = Some(now);
        drop(sent);
        let _ = self
            .requests
            .send(crate::net::Request::PluginFockyTvSound(clip));
        // Heard here, through the soundboard the room's viewers hear on the live.
        let me = self.stores.current_user.as_ref().map(|user| user.id);
        self.soundboard_play(sound_id, volume, me, 1.);
        cx.notify();
        true
    }

    /// A sound the watch room addressed to us (`playSoundboardClip` of the original, on `watch.onSound`): heard
    /// here, in the call, at the member's own volume. The live's own sound carries it to the viewers.
    pub(in crate::ui) fn plugin_fockytv_sound(
        &mut self,
        sound_id: String,
        volume: f64,
        from: String,
        cx: &mut Context<Self>,
    ) {
        if !soundboard_enabled() {
            return;
        }
        let Some(call) = self.call.as_ref() else {
            return;
        };
        // Self-deafened, nothing of the soundboard is heard.
        if self.soundboard_disabled().is_some() {
            return;
        }
        // The member must be in this call (`VoiceStateStore` of the original), and audible here (`isLocalMute` and
        // `getLocalVolume` of the original).
        let Ok(member) = from.parse::<dc_state::Id>() else {
            return;
        };
        let in_call = self
            .stores
            .voice_members(call.guild, call.channel)
            .into_iter()
            .any(|state| state.user_id == member);
        if !in_call {
            return;
        }
        let (factor, muted) = self
            .context
            .mix
            .get(&member)
            .copied()
            .unwrap_or((1., false));
        if muted {
            return;
        }
        // A member's sounds are heard at most once a second.
        let now = Instant::now();
        let mut heard = HEARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if heard.iter().any(|(member, last)| {
            *member == from && now.duration_since(*last) < Duration::from_secs(1)
        }) {
            return;
        }
        heard.retain(|(_, last)| now.duration_since(*last) < Duration::from_secs(5));
        heard.push((from, now));
        drop(heard);
        self.soundboard_play(
            &sound_id,
            volume * f64::from(factor.min(1.)),
            Some(member),
            1.,
        );
        cx.notify();
    }
}
