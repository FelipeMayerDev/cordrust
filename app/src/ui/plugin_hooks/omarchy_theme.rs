//! Watches Omarchy's active theme without modifying the desktop or account settings.

use crate::plugins::omarchy_theme::Palette;
use crate::ui::{Root, settings::client_theme};
use dc_tokens::Theme;
use gpui::{Context, Rgba, Task, rgba};
use std::{
    cell::{Cell, RefCell},
    time::Duration,
};

thread_local! {
    static WATCH: RefCell<Option<Task<()>>> = const { RefCell::new(None) };
    static PALETTE: RefCell<Option<Palette>> = const { RefCell::new(None) };
    static GENERATION: Cell<usize> = const { Cell::new(0) };
}

fn set_palette(palette: Option<Palette>) -> bool {
    PALETTE.with_borrow_mut(|current| {
        if *current == palette {
            return false;
        }
        *current = palette;
        GENERATION.set(GENERATION.get().wrapping_add(1));
        true
    })
}

pub(crate) fn stop() {
    WATCH.replace(None);
    set_palette(None);
}

pub(in crate::ui) fn observe(cx: &mut Context<Root>) {
    if !crate::plugin_on!("OmarchyTheme") {
        stop();
        return;
    }
    WATCH.with_borrow_mut(|watch| {
        if watch.is_none() {
            *watch = Some(cx.spawn(async |_, cx| {
                let executor = cx.background_executor().clone();
                loop {
                    let palette = executor
                        .spawn(async {
                            let home = std::env::var_os("HOME").filter(|dir| !dir.is_empty())?;
                            Palette::read(std::path::Path::new(&home))
                        })
                        .await;
                    if set_palette(palette) {
                        crate::plugins::note("OmarchyTheme");
                        cx.update(|cx| cx.refresh_windows());
                    }
                    // ponytail: poll the path so replaced directories/symlinks work without a watcher dependency.
                    executor.timer(Duration::from_secs(1)).await;
                }
            }));
        }
    });
}

pub(in crate::ui) fn light() -> Option<bool> {
    PALETTE.with_borrow(|palette| palette.as_ref().map(|palette| palette.light))
}

pub(in crate::ui) fn generation() -> usize {
    if client_theme::previewing() || light().is_none() {
        0
    } else {
        GENERATION.get()
    }
}

pub(in crate::ui) fn overlay(name: &str, theme: Theme) -> Option<Rgba> {
    PALETTE.with_borrow(|slot| {
        let palette = slot.as_ref()?;
        if client_theme::previewing() || palette.light != (theme == Theme::Light) {
            return None;
        }
        Some(
            client_theme::high_contrast(name, theme)
                .unwrap_or_else(|| rgba(palette.color(name).unwrap_or_else(|| theme.color(name)))),
        )
    })
}
