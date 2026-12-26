//! Not in the official client: where the server list goes (Settings > Appearance > Server list position). On top it is
//! part of the title bar, with smaller icons; at the bottom it shares its row with the user panel; on the right it is
//! the same column on the other side. A theme that lays out the window itself keeps its own title bar and user panel,
//! and gets the horizontal list as a row of its own ([`in_title_bar`], [`beside_user_panel`]).

use super::plugin_hooks::collapsible_ui;
use super::{Root, color, settings::client_theme::solid};
use gpui::{AnyElement, Context, FontWeight, SharedString, div, prelude::*, px};
use std::sync::atomic::{AtomicU8, Ordering};

const KEY: &str = "server-list-position";
/// The title bar with the servers in it.
pub(super) const TITLE_BAR: f32 = 48.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Place {
    Left,
    Top,
    Right,
    Bottom,
}

const ALL: [Place; 4] = [Place::Left, Place::Top, Place::Right, Place::Bottom];

static PLACE: AtomicU8 = AtomicU8::new(Place::Left as u8);

impl Place {
    fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Top => "top",
            Self::Right => "right",
            Self::Bottom => "bottom",
        }
    }

    fn named(name: &str) -> Self {
        ALL.into_iter()
            .find(|place| place.name() == name)
            .unwrap_or(Self::Left)
    }
}

/// Reads the stored choice, before the first frame.
pub(super) fn load() {
    if cfg!(test) {
        return;
    }
    let stored = crate::storage::get(KEY);
    set(Place::named(
        stored
            .as_ref()
            .and_then(|value| value.as_str())
            .unwrap_or_default(),
    ));
}

pub(super) fn set(place: Place) {
    PLACE.store(place as u8, Ordering::Relaxed);
}

/// Where the servers are. The login screen, which has none, keeps the plain window.
pub(super) fn place() -> Place {
    if super::theme_overrides_suspended() {
        return Place::Left;
    }
    ALL[usize::from(PLACE.load(Ordering::Relaxed)) % ALL.len()]
}

/// Chosen here to be a row, not by a theme.
pub(super) fn is_row() -> bool {
    matches!(place(), Place::Top | Place::Bottom)
}

/// The list is drawn and no theme moves the title bar or the user panel.
fn plain_window() -> bool {
    !collapsible_ui::guild_bar_collapsed()
        && super::theme_layout().is_none()
        && super::theme_user_dock().is_none()
}

pub(super) fn in_title_bar() -> bool {
    place() == Place::Top && !collapsible_ui::title_bar_collapsed() && plain_window()
}

pub(super) fn beside_user_panel() -> bool {
    place() == Place::Bottom && !collapsible_ui::user_area_detached() && plain_window()
}

/// A window in miniature with the server list where `place` puts it.
fn sketch(place: Place, selected: bool) -> gpui::Div {
    let servers = color(if selected {
        "--background-brand"
    } else {
        "--icon-subtle"
    });
    let row = matches!(place, Place::Top | Place::Bottom);
    let list = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .when(!row, |list| list.flex_col().w(px(8.)).h_full())
        .when(row, |list| list.h(px(8.)).w_full())
        .children((0..4).map(|_| div().flex_none().size(px(4.)).rounded(px(1.)).bg(servers)));
    let page = div()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex()
        .gap(px(2.))
        .child(
            div()
                .w(px(12.))
                .h_full()
                .rounded(px(1.))
                .bg(color("--background-mod-subtle")),
        )
        .child(
            div()
                .flex_1()
                .h_full()
                .rounded(px(1.))
                .bg(color("--background-mod-normal")),
        );
    let first = matches!(place, Place::Left | Place::Top);
    let (before, after) = if first {
        (Some(list), None)
    } else {
        (None, Some(list))
    };
    div()
        .flex_none()
        .w(px(56.))
        .h(px(36.))
        .p(px(2.))
        .rounded(px(4.))
        .border_1()
        .border_color(color("--border-subtle"))
        .bg(solid("--background-base-lowest"))
        .flex()
        .when(row, |window| window.flex_col())
        .children(before)
        .child(page)
        .children(after)
}

impl Root {
    pub(super) fn choose_rail_place(&mut self, chosen: Place, cx: &mut Context<Self>) {
        set(chosen);
        crate::storage::set(KEY, chosen.name().into());
        // The offset of a column means nothing to a row.
        self.rail_scroll_spring.borrow_mut().abort();
        self.rail_scroll.set_offset(gpui::point(px(0.), px(0.)));
        self.tip = None;
        cx.notify();
    }

    pub(super) fn rail_place_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let now = place();
        let options = ALL.map(|option| {
            let selected = option == now;
            let label = match option {
                Place::Left => "Left",
                Place::Top => "Top",
                Place::Right => "Right",
                Place::Bottom => "Bottom",
            };
            div()
                .id(SharedString::from(format!("rail-place-{}", option.name())))
                .flex_1()
                .min_w(px(0.))
                .p(px(12.))
                .rounded(px(8.))
                .border_1()
                .border_color(color(if selected {
                    "--border-strong"
                } else {
                    "--border-subtle"
                }))
                .bg(solid("--background-surface-high"))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| this.choose_rail_place(option, cx)))
                .child(sketch(option, selected))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(super::settings::render::radio_dot(selected))
                        .child(label),
                )
        });
        div()
            .id("appearance-rail-place")
            .flex()
            .flex_col()
            .gap(px(8.))
            .pb(px(24.))
            .text_size(px(16.))
            .line_height(px(20.))
            .text_color(color("--text-strong"))
            .child(div().font_weight(FontWeight(600.)).child("Server list position"))
            .child(
                div()
                    .text_size(px(14.))
                    .line_height(px(18.))
                    .text_color(color("--text-subtle"))
                    .child(
                        "Where your servers are. On top they are part of the title bar, at the bottom they sit beside your user panel.",
                    ),
            )
            .child(div().flex().gap(px(12.)).children(options))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{ALL, Place};

    #[test]
    fn a_stored_position_reads_back_and_an_unknown_one_is_the_left() {
        for (index, place) in ALL.into_iter().enumerate() {
            assert_eq!(place as usize, index);
            assert_eq!(Place::named(place.name()), place);
        }
        assert_eq!(Place::named("middle"), Place::Left);
    }
}
