//! The tray on Linux: a StatusNotifierItem on the session's DBus (through ksni), carrying the menu
//! `State::menu` already spells and the icons `branding::tray_pixels` rasterizes. The panel calls
//! Activate for a click on the icon and the menu's Open entry, both of which ask the app to show
//! the window; every other entry sends the same `Update::Tray` the Windows menu sends.

use super::{Action, Icon, State};
use crate::{branding::IconSet, net::Update};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;


/// The tray item, as the panel sees it. The state is replaced on `refresh`; the panel is told and
/// re-reads the icon and the menu when it draws.
pub(super) struct Tray {
    state: Mutex<State>,
    sender: UnboundedSender<Update>,
    /// One decode per icon shape: `tray_pixels` opens and decodes a PNG, and the panel asks for the
    /// pixmap whenever it redraws the tray.
    pixmaps: Mutex<HashMap<(IconSet, Icon), Vec<ksni::Icon>>>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "gravecord".into()
    }

    fn title(&self) -> String {
        "gravecord".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (state.icons, state.icon());
        let mut pixmaps = self.pixmaps.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        pixmaps
            .entry(key)
            .or_insert_with(|| {
                // The Windows pixels are premultiplied RGBA; the SNI pixmap is ARGB32, the alpha
                // moved to the front of each pixel.
                let Some((size, rgba)) = crate::branding::tray_pixels(state.icons, state.icon(), 32)
                else {
                    return Vec::new();
                };
                let mut argb = rgba;
                for pixel in argb.chunks_exact_mut(4) {
                    pixel.rotate_right(1);
                }
                vec![ksni::Icon {
                    width: size as i32,
                    height: size as i32,
                    data: argb,
                }]
            })
            .clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
            title: "gravecord".into(),
            description: String::new(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.sender.send(Update::Tray(Action::Open));
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut items = vec![ksni::MenuItem::Standard(ksni::menu::StandardItem {
            label: "Open gravecord".into(),
            activate: {
                let sender = self.sender.clone();
                Box::new(move |tray: &mut Tray| {
                    let _ = tray.sender.send(Update::Tray(Action::Open));
                })
            },
            ..Default::default()
        })];
        for entry in state.menu() {
            match entry {
                // The Windows menu's title line: the Open entry above takes its place.
                Some(super::MenuItem {
                    action: None,
                    enabled: false,
                    ..
                }) => {}
                None => items.push(ksni::MenuItem::Separator),
                Some(item) => {
                    let sender = self.sender.clone();
                    // The Windows labels double the & to escape it; ksni shows what it is given.
                    let label = item.label.replace("&&", "&");
                    let action = item.action;
                    let activate = move |tray: &mut Tray| {
                        if let Some(action) = action {
                            let _ = tray.sender.send(Update::Tray(action));
                        }
                    };
                    items.push(match (action, item.checked) {
                        (Some(Action::Mute | Action::Deafen), checked) => {
                            ksni::MenuItem::Checkmark(ksni::menu::CheckmarkItem {
                                label,
                                checked,
                                enabled: item.enabled,
                                activate: Box::new(activate),
                                ..Default::default()
                            })
                        }
                        _ => ksni::MenuItem::Standard(ksni::menu::StandardItem {
                            label,
                            enabled: item.enabled,
                            activate: Box::new(activate),
                            ..Default::default()
                        }),
                    });
                }
            }
        }
        items
    }
}

/// The tray service, while it runs. Dropping it takes the item off the panel.
pub(super) struct Binding {
    handle: ksni::blocking::Handle<Tray>,
}

impl Binding {
    /// Puts the item on the panel with `state`; the refreshes follow through the handle.
    pub(super) fn new(sender: UnboundedSender<Update>, state: State) -> Option<Self> {
        use ksni::blocking::TrayMethods;
        let item = Tray {
            state: Mutex::new(state),
            sender,
            pixmaps: Mutex::new(HashMap::new()),
        };
        let handle = ksni::blocking::TrayMethods::spawn(item).ok()?;
        Some(Self { handle })
    }

    /// The tray draws `state` from now on: the icon, the menu and the close behavior.
    pub(super) fn refresh(&self, state: State) {
        self.handle.update(|tray| {
            *tray.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = state;
        });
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
