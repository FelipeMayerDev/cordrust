//! The active Omarchy palette, translated into Gravecord's semantic UI colors.

use serde::Deserialize;
use std::{fs, io::ErrorKind, path::Path};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Light,
    Dark,
}

#[derive(Deserialize)]
struct Colors {
    mode: Option<Mode>,
    background: String,
    foreground: String,
    accent: String,
    dark_background: Option<String>,
    darker_background: Option<String>,
    lighter_background: Option<String>,
    light_foreground: Option<String>,
    dark_foreground: Option<String>,
    selection: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Palette {
    pub light: bool,
    background: u32,
    sidebar: u32,
    frame: u32,
    surface: u32,
    foreground: u32,
    subtle: u32,
    muted: u32,
    selection: u32,
    accent: u32,
    accent_text: u32,
    accent_hover: u32,
    accent_active: u32,
    on_accent: u32,
}

fn hex_to_u32(value: &str) -> Option<u32> {
    let hex = value.trim().trim_start_matches('#');
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let rgb = u32::from_str_radix(hex, 16).ok()?;
            Some((((rgb & 0xf00) << 8) | ((rgb & 0xf0) << 4) | (rgb & 0xf)) * 17)
        }
        6 => u32::from_str_radix(hex, 16).ok(),
        _ => None,
    }
}

fn luma(rgb: u32) -> f32 {
    let [_, r, g, b] = rgb.to_be_bytes();
    let linear = |v: u8| {
        let s = f32::from(v) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

fn contrast(a: u32, b: u32) -> f32 {
    let (a, b) = (luma(a) + 0.05, luma(b) + 0.05);
    a.max(b) / a.min(b)
}

fn mix(a: u32, b: u32, percent: u32) -> u32 {
    let [_, ar, ag, ab] = a.to_be_bytes();
    let [_, br, bg, bb] = b.to_be_bytes();
    let channel =
        |a: u8, b: u8| ((u32::from(a) * (100 - percent) + u32::from(b) * percent) / 100) as u8;
    u32::from_be_bytes([0, channel(ar, br), channel(ag, bg), channel(ab, bb)])
}

impl Palette {
    pub(crate) fn read(home: &Path) -> Option<Self> {
        let text =
            match fs::read_to_string(home.join(".local/state/omarchy/current/theme/colors.toml")) {
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    fs::read_to_string(home.join(".config/omarchy/current/theme/colors.toml"))
                }
                result => result,
            }
            .ok()?;
        Self::parse(&text)
    }

    fn parse(text: &str) -> Option<Self> {
        let colors: Colors = toml::from_str(text).ok()?;
        let background = hex_to_u32(&colors.background)?;
        let foreground = hex_to_u32(&colors.foreground)?;
        let accent = hex_to_u32(&colors.accent)?;
        let light = match colors.mode {
            Some(Mode::Light) => true,
            Some(Mode::Dark) => false,
            None => luma(background) > luma(foreground),
        };
        let optional = |value: Option<String>, fallback| {
            value.as_deref().and_then(hex_to_u32).unwrap_or(fallback)
        };
        let sidebar = optional(colors.dark_background, mix(background, 0, 8));
        let frame = optional(colors.darker_background, mix(sidebar, 0, 8));
        let surface = optional(colors.lighter_background, mix(background, foreground, 8));
        let readable = |candidate, fallback| {
            if [background, sidebar, frame, surface]
                .into_iter()
                .all(|bg| contrast(candidate, bg) >= 4.5)
            {
                candidate
            } else {
                fallback
            }
        };
        let subtle = readable(optional(colors.light_foreground, foreground), foreground);
        let muted = readable(optional(colors.dark_foreground, subtle), subtle);
        let on_accent = if contrast(accent, 0) >= 4.5 {
            0
        } else {
            0xff_ffff
        };
        let away = on_accent ^ 0xff_ffff;
        Some(Self {
            light,
            background,
            sidebar,
            frame,
            surface,
            foreground,
            subtle,
            muted,
            selection: optional(colors.selection, mix(background, foreground, 18)),
            accent,
            accent_text: readable(accent, foreground),
            accent_hover: mix(accent, away, 12),
            accent_active: mix(accent, away, 22),
            on_accent,
        })
    }

    pub(crate) fn color(&self, token: &str) -> Option<u32> {
        let rgb = match token {
            "--app-frame-background" | "--background-base-lowest" => self.frame,
            "--background-base-lower" | "--channel-background-default" | "--panel-bg" => {
                self.sidebar
            }
            "--background-base-low"
            | "--chat-background"
            | "--chat-background-default"
            | "--home-background"
            | "--modal-background" => self.background,
            "--background-surface-high"
            | "--background-surface-higher"
            | "--background-surface-highest"
            | "--channeltextarea-background"
            | "--modal-footer-background" => self.surface,
            "--text-default"
            | "--text-strong"
            | "--icon-default"
            | "--icon-strong"
            | "--interactive-text-hover"
            | "--interactive-text-active"
            | "--interactive-icon-hover"
            | "--interactive-icon-active" => self.foreground,
            "--text-subtle"
            | "--icon-subtle"
            | "--interactive-text-default"
            | "--interactive-icon-default" => self.subtle,
            "--text-muted" | "--icon-muted" | "--channel-text-area-placeholder" => self.muted,
            "--interactive-background-selected" => self.selection,
            "--text-link"
            | "--text-brand"
            | "--control-brand-foreground"
            | "--control-brand-foreground-new" => self.accent_text,
            "--background-brand" | "--border-focus" | "--control-primary-background-default" => {
                self.accent
            }
            "--control-primary-background-hover" => self.accent_hover,
            "--control-primary-background-active" => self.accent_active,
            "--control-primary-text-default"
            | "--control-primary-text-hover"
            | "--control-primary-text-active"
            | "--control-primary-icon-default"
            | "--control-primary-icon-hover"
            | "--control-primary-icon-active" => self.on_accent,
            _ => return None,
        };
        Some((rgb << 8) | 0xff)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_theme_colors_chat_sidebar_and_readable_button_states() {
        let palette = Palette::parse(
            r##"
            mode = "dark"
            background = '#1e1e2e'
            foreground = '#cdd6f4'
            accent = '#89b4fa' # button color
            dark_background = '#161622'
            dark_foreground = '#414158'
            [metadata]
            foreground = '#000000'
        "##,
        )
        .unwrap();
        assert!(!palette.light);
        assert_eq!(palette.color("--chat-background"), Some(0x1e1e2eff));
        assert_eq!(
            palette.color("--channel-background-default"),
            Some(0x161622ff)
        );
        assert_eq!(palette.color("--text-muted"), Some(0xcdd6f4ff));
        assert_eq!(
            palette.color("--control-primary-background-default"),
            Some(0x89b4faff)
        );
        for color in [palette.accent, palette.accent_hover, palette.accent_active] {
            assert!(contrast(palette.on_accent, color) >= 4.5);
        }
        assert_eq!(palette.color("--status-danger"), None);
    }

    #[test]
    fn legacy_theme_infers_light_mode_and_keeps_low_contrast_accent_off_text() {
        let palette = Palette::parse(
            r##"
            background = "#fafafa"
            foreground = "#212121"
            accent = "#eeeeee"
        "##,
        )
        .unwrap();
        assert!(palette.light);
        assert_eq!(palette.color("--text-link"), Some(0x212121ff));
        assert_eq!(
            palette.color("--control-primary-text-default"),
            Some(0x000000ff)
        );
    }

    #[test]
    fn missing_or_invalid_required_colors_do_not_apply() {
        assert!(Palette::parse("").is_none());
        assert!(
            Palette::parse(
                r##"
            background = "#fafafa"
            foreground = "#212121"
            accent = "blue"
        "##
            )
            .is_none()
        );
    }
}
