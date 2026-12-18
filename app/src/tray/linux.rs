//! The tray icon on Linux: a StatusNotifierItem (KDE's tray, GNOME's AppIndicator extension, waybar and the like)
//! through ksni, with the official menu (`State::menu`) and the icon of the state (unread, connected, speaking, muted,
//! deafened). Clicking it brings the window back; closing the window hides it there while "Minimize Discord to System
//! Tray" is on and a tray shows the icon. A tray that starts later, or comes back, still gets the icon.
//!
//! Wayland lets no app unmap its own window, so hiding minimizes it. After Serein's `tray/linux.rs` and Yapfast's
//! `src/tray.rs` (ksni, blocking API on a thread of its own).

use super::{Action, Icon, State};
use crate::net::Update;
use ksni::{MenuItem as KsniItem, menu::StandardItem};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use tokio::sync::mpsc::UnboundedSender;

/// The sizes the icon is offered at; the tray scales the nearest.
const SIZES: [u32; 3] = [22, 32, 64];

/// A tray shows the icon now.
static ONLINE: AtomicBool = AtomicBool::new(false);
/// "Minimize Discord to System Tray", as the main view last said.
static CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(true);

/// Whether closing the main window hides it to the tray instead of quitting.
pub fn hides_on_close() -> bool {
    ONLINE.load(Ordering::Relaxed) && CLOSE_TO_TRAY.load(Ordering::Relaxed)
}

pub(super) struct Binding {
    updates: mpsc::Sender<State>,
    /// The state last handed over: the main view refreshes it often, and each change is a D-Bus signal.
    sent: std::cell::Cell<State>,
}

impl Binding {
    pub(super) fn new(sender: UnboundedSender<Update>, state: State) -> Option<Self> {
        let (updates, receive) = mpsc::channel();
        CLOSE_TO_TRAY.store(state.close_to_tray, Ordering::Relaxed);
        let item = Item { state, sender };
        std::thread::Builder::new()
            .name("gravecord-tray".into())
            .spawn(move || run(item, receive))
            .ok()?;
        Some(Self {
            updates,
            sent: std::cell::Cell::new(state),
        })
    }

    pub(super) fn refresh(&self, state: State) {
        CLOSE_TO_TRAY.store(state.close_to_tray, Ordering::Relaxed);
        if self.sent.replace(state) != state {
            let _ = self.updates.send(state);
        }
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        ONLINE.store(false, Ordering::Relaxed);
    }
}

fn run(item: Item, states: mpsc::Receiver<State>) {
    use ksni::blocking::TrayMethods;
    // Until registering says otherwise; it reports a missing watcher.
    ONLINE.store(true, Ordering::Relaxed);
    let handle = match item.assume_sni_available(true).spawn() {
        Ok(handle) => handle,
        Err(error) => {
            ONLINE.store(false, Ordering::Relaxed);
            tracing::info!(%error, "no tray icon; closing the window quits gravecord");
            return;
        }
    };
    // The sender is dropped with the binding (the main view went away): the icon goes with it.
    for state in states {
        handle.update(|item| item.state = state);
    }
    handle.shutdown().wait();
    ONLINE.store(false, Ordering::Relaxed);
}

struct Item {
    state: State,
    sender: UnboundedSender<Update>,
}

impl Item {
    fn send(&self, action: Action) {
        let _ = self.sender.send(Update::Tray(action));
    }
}

/// The icon of `icon` as the tray takes it: ARGB in network byte order, not premultiplied.
fn pixmaps(set: crate::branding::IconSet, icon: Icon) -> Vec<ksni::Icon> {
    SIZES
        .iter()
        .filter_map(|&size| crate::branding::tray_rgba(set, icon, size))
        .map(|(size, rgba)| ksni::Icon {
            width: size as i32,
            height: size as i32,
            data: rgba
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[3], pixel[0], pixel[1], pixel[2]])
                .collect(),
        })
        .collect()
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        "gravecord".into()
    }

    fn title(&self) -> String {
        "gravecord".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Communications
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        pixmaps(self.state.icons, self.state.icon())
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "gravecord".into(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Action::Show);
    }

    fn menu(&self) -> Vec<KsniItem<Self>> {
        let mut menu: Vec<KsniItem<Self>> = vec![
            StandardItem {
                label: "Open gravecord".into(),
                activate: Box::new(|item: &mut Self| item.send(Action::Show)),
                ..Default::default()
            }
            .into(),
        ];
        for entry in self.state.menu().into_iter().skip(1) {
            let Some(entry) = entry else {
                menu.push(KsniItem::Separator);
                continue;
            };
            // The Windows menu's labels double an ampersand for its accelerator syntax.
            let label = entry.label.replace("&&", "&");
            let action = entry.action;
            let activate: Box<dyn Fn(&mut Self) + Send> = Box::new(move |item: &mut Self| {
                if let Some(action) = action {
                    item.send(action);
                }
            });
            menu.push(
                if action.is_some_and(|a| matches!(a, Action::Mute | Action::Deafen)) {
                    ksni::menu::CheckmarkItem {
                        label,
                        enabled: entry.enabled,
                        checked: entry.checked,
                        activate,
                        ..Default::default()
                    }
                    .into()
                } else {
                    StandardItem {
                        label,
                        enabled: entry.enabled && action.is_some(),
                        activate,
                        ..Default::default()
                    }
                    .into()
                },
            );
        }
        menu
    }

    fn watcher_online(&self) {
        ONLINE.store(true, Ordering::Relaxed);
    }

    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        tracing::info!(?reason, "no tray to show the icon");
        ONLINE.store(false, Ordering::Relaxed);
        // Wait for it to come back.
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_comes_at_each_size_as_argb() {
        for icon in [
            Icon::Default,
            Icon::Unread,
            Icon::Connected,
            Icon::Speaking,
            Icon::Muted,
            Icon::Deafened,
        ] {
            let icons = pixmaps(crate::branding::IconSet::Gravecord, icon);
            assert_eq!(icons.len(), SIZES.len(), "{icon:?}");
            for found in &icons {
                assert_eq!(found.data.len(), (found.width * found.height * 4) as usize);
            }
        }
        let (_, rgba) =
            crate::branding::tray_rgba(crate::branding::IconSet::Gravecord, Icon::Default, 22)
                .unwrap();
        let argb = &pixmaps(crate::branding::IconSet::Gravecord, Icon::Default)[0].data;
        let opaque = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .position(|pixel| pixel[3] == 255)
            .unwrap();
        assert_eq!(
            &argb[opaque * 4..opaque * 4 + 4],
            &[
                255,
                rgba[opaque * 4],
                rgba[opaque * 4 + 1],
                rgba[opaque * 4 + 2]
            ]
        );
    }
}

/// Hyprland has no minimize (it ignores `set_minimized`), so close to tray parks the window on a
/// special workspace nobody shows; elsewhere the compositor's minimize takes it off screen.
// ponytail: hyprctl subprocess per hide/show; a native unmap in gpui_linux would cover every compositor.
pub(crate) fn hide_window(window: &mut gpui::Window) {
    let pid = std::process::id();
    if !hypr_dispatch(
        &format!(r#"hl.dsp.window.move({{ window = "pid:{pid}", workspace = "special:gravecord", follow = false }})"#),
        &format!("movetoworkspacesilent special:gravecord,pid:{pid}"),
    ) {
        window.minimize_window();
    }
}

/// Brings a window `hide_window` parked back to the workspace in view (no-op off Hyprland).
pub(crate) fn show_window() {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
        return;
    }
    let Some(workspace) = std::process::Command::new("hyprctl")
        .args(["activeworkspace", "-j"])
        .output()
        .ok()
        .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
        .and_then(|value| value["id"].as_i64())
    else {
        return;
    };
    let pid = std::process::id();
    hypr_dispatch(
        &format!(r#"hl.dsp.window.move({{ window = "pid:{pid}", workspace = "{workspace}", follow = false }})"#),
        &format!("movetoworkspacesilent {workspace},pid:{pid}"),
    );
    hypr_dispatch(
        &format!(r#"hl.dsp.focus({{ window = "pid:{pid}" }})"#),
        &format!("focuswindow pid:{pid}"),
    );
}

/// One dispatch, in the Lua syntax of current Hyprland, falling back to the classic one.
fn hypr_dispatch(lua: &str, classic: &str) -> bool {
    let run = |args: Vec<&str>| {
        std::process::Command::new("hyprctl")
            .args(args)
            .output()
            .is_ok_and(|out| out.status.success() && out.stdout.starts_with(b"ok"))
    };
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        && (run(vec!["dispatch", lua]) || run(["dispatch"].into_iter().chain(classic.split(' ')).collect()))
}
