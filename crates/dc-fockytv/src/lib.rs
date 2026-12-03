//! FockyTV's server as its plugin sees it: the server behind each update channel, the stream key, and the two
//! announcements a WHIP session makes to it (what is live, and at what quality).
//!
//! The protocol is the original plugin's (`FelipeMayerDev/fockytv-vencord-plugin`, GPL-3.0-or-later): `protocol.ts`
//! for the key and the styles, `index.tsx` for the announcement. The rules written down here are the server's own
//! (`server/live-api` of the FockyTV project), so that a request this crate makes is one the server takes.

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

/// The servers, by the plugin's update channel (`SERVERS` in the original): `main` is the stable one, `insider` the
/// experimental one.
pub const SERVERS: [(&str, &str); 2] = [
    ("main", "https://fockytv.felipemayer.com.br"),
    ("insider", "https://fockytv-insider.felipemayer.com.br"),
];

/// The channel a setting that names none has.
pub const MAIN: &str = "main";
/// The insider channel's name.
pub const INSIDER: &str = "insider";

/// The server of an update channel; `main` for any other name.
pub fn server(channel: &str) -> &'static str {
    SERVERS
        .iter()
        .find(|(name, _)| *name == channel)
        .map_or(SERVERS[0].1, |(_, url)| *url)
}

/// The longest a stream key may be.
pub const KEY_MAX: usize = 32;

/// A name that cannot be a stream key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidKey;

impl fmt::Display for InvalidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The original's message, as its owner sees it.
        f.write_str("Nick inválido: use 1–32 letras ASCII, números, _, - ou .")
    }
}

/// A stream key as the server takes one (`keyRe` in its live-api, `streamKey` in the original): 1 to 32 of ASCII
/// letters, digits, `_`, `-` and `.`. A live's key is its owner's Discord username.
pub fn stream_key(value: &str) -> Result<String, InvalidKey> {
    let key = value.trim();
    let valid = !key.is_empty()
        && key.len() <= KEY_MAX
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte));
    valid.then(|| key.to_owned()).ok_or(InvalidKey)
}

/// The camera's key: the live's, cut to 28 characters, then `-cam` (`cameraKey` in the original).
pub fn camera_key(nick: &str) -> Result<String, InvalidKey> {
    let key = stream_key(nick)?;
    let head = key.get(..28).unwrap_or(&key);
    Ok(format!("{head}-cam"))
}

/// The look of the "AO VIVO" badge and of the ring around the avatar, as the live's owner picks it (`liveStyles` in
/// the original): the id and its label. The first is no badge at all.
pub const LIVE_STYLES: &[(&str, &str)] = &[
    ("", "Desativado"),
    ("rainbow", "Arco-íris"),
    ("red", "Vermelho"),
    ("purple", "Roxo e rosa"),
    ("green", "Verde"),
    ("gold", "Dourado"),
    ("ice", "Gelo"),
    ("fire", "Fogo"),
    ("sunset", "Pôr do sol"),
    ("white", "Branco"),
    ("glass", "Glass"),
    ("frost", "Frost · vidro fosco"),
    ("neon", "Neon"),
    ("aurora", "Aurora"),
    ("flare", "Flare"),
    ("hologram", "Holográfico"),
    ("chrome", "Chrome"),
    ("noir", "Noir"),
];

/// The original's default style.
pub const DEFAULT_LIVE_STYLE: &str = "rainbow";

/// Where [`DEFAULT_LIVE_STYLE`] is among [`LIVE_STYLES`], for a settings list whose default it is.
pub const DEFAULT_LIVE_STYLE_INDEX: usize = 1;

/// The style an announcement names: its id if it is one, else none (`liveStyle` in the original).
pub fn live_style(value: &str) -> &'static str {
    LIVE_STYLES
        .iter()
        .find(|(id, _)| *id == value)
        .map_or("", |(id, _)| *id)
}

/// `POST <server>/api/livekit/whip`: the WHIP endpoint, where the stream key is the session's bearer.
pub fn whip_endpoint(server: &str) -> String {
    format!("{}/api/livekit/whip", server.trim_end_matches('/'))
}

/// What is being shared, for the line under the live's title (`detectProfile` in the original).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    /// A game the client detected.
    Game,
    /// A window whose title names a player or a streaming service.
    Video,
    /// Anything else.
    Screen,
}

/// Titles that make a window a video (`videoApps` in the original): players and streaming by the window's name.
const VIDEO_APPS: &[&str] = &[
    "youtube",
    "netflix",
    "prime video",
    "disney",
    "hbo",
    "max",
    "crunchyroll",
    "twitch",
    "vlc",
    "mpv",
    "plex",
    "jellyfin",
    "globoplay",
    "stremio",
    "kodi",
    "media player",
    "filmes e tv",
    "apple tv",
    "paramount",
    "mubi",
];

/// What a window title shows: a video if a player or a streaming service is in it, else a screen.
pub fn activity_of(title: &str) -> Activity {
    let title = title.trim().to_lowercase();
    // The original's `\bmax\b`: a word of its own, not part of another.
    let word = |name: &str| {
        title.match_indices(name).any(|(at, _)| {
            let before = title[..at].chars().next_back();
            let after = title[at + name.len()..].chars().next();
            before.is_none_or(|c| !c.is_alphanumeric())
                && after.is_none_or(|c| !c.is_alphanumeric())
        })
    };
    let video = VIDEO_APPS.iter().any(|name| {
        if *name == "max" {
            word(name)
        } else {
            title.contains(name)
        }
    });
    if video {
        Activity::Video
    } else {
        Activity::Screen
    }
}

/// The line under the title: what is shared and its name (`detail` of `announceLive`), at most 100 characters.
pub fn detail(activity: Activity, name: &str) -> String {
    let icon = match activity {
        Activity::Game => "🎮",
        Activity::Video => "🎬",
        Activity::Screen => "🖥️",
    };
    clip(&format!("{icon} {}", name.trim()))
}

/// At most 100 characters, as the server takes a title and a detail (`clip` in the original).
pub fn clip(text: &str) -> String {
    text.trim().chars().take(100).collect()
}

/// Each HTTP call has this long.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// A request of this crate that the server would not take as meant.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The server took the request for something it is not ("Aviso inválido", "Qualidade inválida").
    Invalid,
    /// The voice channel is not one the bot may post in ("Canal não permitido"): not a voice channel of the
    /// server the bot is set to.
    Forbidden,
    /// The bot could not reach Discord ("Discord indisponível"): the server says to try again.
    Unavailable,
    /// The session is gone ("session not found"): the live is over.
    Gone,
    /// Anything else: the status and the body.
    Status(u16, String),
    /// The request itself failed: the address, the network, the time.
    Send(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid => f.write_str("the server took the request for something it is not"),
            Self::Forbidden => f.write_str("the channel is not one the bot may post in"),
            Self::Unavailable => f.write_str("the server could not reach Discord"),
            Self::Gone => f.write_str("the session is over"),
            Self::Status(status, body) => write!(f, "the server answered {status}: {body}"),
            Self::Send(error) => write!(f, "the request failed: {error}"),
        }
    }
}

impl std::error::Error for Error {}

/// What the server's bot posts in the voice channel when a live starts (`announceLive` in the original): the
/// channel, the title, what is shared and a picture of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announcement {
    /// The voice channel, in the server the bot is set to. A call in a DM has no announcement.
    pub channel: u64,
    /// At most 100 characters, and not empty.
    pub title: String,
    /// What is shared ([`detail`]); empty for nothing.
    pub detail: String,
    /// A JPEG of at most 400 KiB; `None` for no picture.
    pub thumbnail: Option<Vec<u8>>,
}

/// The largest thumbnail the server takes.
pub const THUMBNAIL_MAX: usize = 400 * 1024;

impl Announcement {
    /// The request's body, as the server decodes it (`liveAnnounce`).
    pub fn body(&self) -> Value {
        let thumbnail = self
            .thumbnail
            .as_ref()
            .filter(|jpeg| is_jpeg(jpeg))
            .map_or(String::new(), |jpeg| {
                base64::engine::general_purpose::STANDARD.encode(jpeg)
            });
        json!({
            "channel": self.channel.to_string(),
            "title": clip(&self.title),
            "detail": clip(&self.detail),
            "thumbnail": thumbnail,
        })
    }
}

/// Whether the bytes are a JPEG, as the server tells one: it opens with the marker.
fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.len() <= THUMBNAIL_MAX && bytes.starts_with(&[0xFF, 0xD8])
}

/// `POST <session>/announce` with the stream key as the bearer: the bot's post in the voice channel. Once a session;
/// the server takes the post back when the session ends.
pub async fn announce(
    client: &reqwest::Client,
    session: &str,
    key: &str,
    announcement: &Announcement,
) -> Result<(), Error> {
    use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
    let call = async {
        client
            .post(format!("{session}/announce"))
            .header(AUTHORIZATION, format!("Bearer {key}"))
            .header(CONTENT_TYPE, "application/json")
            .json(&announcement.body())
            .send()
            .await
    };
    let response = sent(call).await?;
    answered(response, "announce").await
}

/// What a live says of itself (`streamQuality` in the server): read back by every plugin from `/api/status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quality {
    /// The height the live is capped at; 0 for the source's own size.
    pub resolution: u32,
    /// Pictures a second.
    pub fps: u32,
    /// The owner's badge style ([`live_style`]).
    pub style: &'static str,
}

impl Quality {
    /// Whether the server takes it (`streamQuality.valid`): up to 4320 lines, up to 240 pictures a second, and a
    /// style id.
    pub fn valid(&self) -> bool {
        self.resolution <= 4320
            && (1..=240).contains(&self.fps)
            && self.style.len() <= 16
            && self.style.bytes().all(|byte| byte.is_ascii_lowercase())
    }
}

/// `POST <session>/quality` with the stream key as the bearer: what the live says of itself, kept with the
/// publisher in LiveKit for `/api/status` to give out.
pub async fn set_quality(
    client: &reqwest::Client,
    session: &str,
    key: &str,
    quality: Quality,
) -> Result<(), Error> {
    use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
    let call = async {
        client
            .post(format!("{session}/quality"))
            .header(AUTHORIZATION, format!("Bearer {key}"))
            .header(CONTENT_TYPE, "application/json")
            .json(&json!({
                "resolution": quality.resolution,
                "fps": quality.fps,
                "style": quality.style,
            }))
            .send()
            .await
    };
    let response = sent(call).await?;
    answered(response, "quality").await
}

/// An HTTP call with [`HTTP_TIMEOUT`] to answer. A failure keeps only its class, never the address: the session's
/// address is secret.
async fn sent(
    call: impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
) -> Result<reqwest::Response, Error> {
    match tokio::time::timeout(HTTP_TIMEOUT, call).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(Error::Send(error.without_url().to_string())),
        Err(_) => Err(Error::Send("the server did not answer in time".to_owned())),
    }
}

/// The server's answer as this crate reads it. Its status says what it meant; its body says why.
async fn answered(response: reqwest::Response, what: &str) -> Result<(), Error> {
    let status = response.status().as_u16();
    let body = response
        .bytes()
        .await
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    match status {
        200..=299 => Ok(()),
        400 if body.contains("Aviso inválido") || body.contains("Qualidade inválida") => {
            Err(Error::Invalid)
        }
        403 => Err(Error::Forbidden),
        404 => Err(Error::Gone),
        502 => Err(Error::Unavailable),
        _ => {
            tracing::debug!(status, body, "fockytv: {what} refused");
            Err(Error::Status(status, body.chars().take(300).collect()))
        }
    }
}

pub mod jam;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_key_is_short_ascii_and_trimmed() {
        assert_eq!(stream_key("  alice  "), Ok("alice".to_owned()));
        assert_eq!(stream_key("a.b_C-9"), Ok("a.b_C-9".to_owned()));
        assert_eq!(stream_key(&"a".repeat(32)), Ok("a".repeat(32)));
        for (bad, why) in [
            ("", "empty"),
            ("   ", "blank"),
            ("a b", "a space"),
            ("joão", "an accent"),
            ("alice/stream", "a slash"),
        ] {
            assert_eq!(stream_key(bad), Err(InvalidKey), "{why}");
        }
        assert_eq!(
            stream_key(&"a".repeat(33)),
            Err(InvalidKey),
            "33 characters"
        );
    }

    #[test]
    fn a_camera_key_is_the_live_s_with_cam() {
        assert_eq!(camera_key("alice"), Ok("alice-cam".to_owned()));
        assert_eq!(
            camera_key(&"a".repeat(32)),
            Ok(format!("{}-cam", "a".repeat(28)))
        );
        assert_eq!(
            camera_key(&"a".repeat(28)),
            Ok(format!("{}-cam", "a".repeat(28)))
        );
        assert_eq!(
            camera_key(&"a".repeat(29)),
            Ok(format!("{}-cam", "a".repeat(28)))
        );
        assert!(camera_key("a b").is_err());
    }

    #[test]
    fn the_server_follows_the_update_channel() {
        assert_eq!(server("main"), "https://fockytv.felipemayer.com.br");
        assert_eq!(
            server("insider"),
            "https://fockytv-insider.felipemayer.com.br"
        );
        assert_eq!(server("nightly"), "https://fockytv.felipemayer.com.br");
        assert_eq!(server(""), "https://fockytv.felipemayer.com.br");
        assert_eq!(
            whip_endpoint(server("insider")),
            "https://fockytv-insider.felipemayer.com.br/api/livekit/whip"
        );
        assert_eq!(
            whip_endpoint("https://fockytv.example/"),
            "https://fockytv.example/api/livekit/whip"
        );
    }

    #[test]
    fn a_style_is_one_of_the_originals() {
        assert_eq!(live_style("rainbow"), "rainbow");
        assert_eq!(live_style(""), "");
        assert_eq!(live_style("noir"), "noir");
        assert_eq!(live_style("Rainbow"), "", "the ids are lowercase");
        assert_eq!(live_style("<script>"), "");
        assert_eq!(
            LIVE_STYLES[DEFAULT_LIVE_STYLE_INDEX].0, DEFAULT_LIVE_STYLE,
            "the default's index names the default"
        );
        for (id, label) in LIVE_STYLES {
            assert!(!label.is_empty() && id.len() <= 16);
        }
    }

    #[test]
    fn a_window_title_tells_a_video_from_a_screen() {
        assert_eq!(activity_of("Netflix"), Activity::Video);
        assert_eq!(activity_of("Mozilla Firefox — YouTube"), Activity::Video);
        assert_eq!(activity_of("VLC media player"), Activity::Video);
        assert_eq!(activity_of("Max - Profile 1 - Edge"), Activity::Video);
        assert_eq!(activity_of("Counter-Strike 2"), Activity::Screen);
        assert_eq!(
            activity_of("Clion"),
            Activity::Screen,
            "`cli` is not a player"
        );
        // `max` is a word of its own: not part of another.
        assert_eq!(activity_of("Maximum Doom"), Activity::Screen);
        assert_eq!(activity_of(""), Activity::Screen);
    }

    #[test]
    fn the_detail_names_what_is_shared() {
        assert_eq!(
            detail(Activity::Game, "Counter-Strike 2"),
            "🎮 Counter-Strike 2"
        );
        assert_eq!(detail(Activity::Video, "  Some film  "), "🎬 Some film");
        assert_eq!(detail(Activity::Screen, "IDE"), "🖥️ IDE");
        assert_eq!(
            detail(Activity::Screen, &"x".repeat(150)).chars().count(),
            100
        );
    }

    #[test]
    fn the_announcement_is_what_the_server_decodes() {
        let announcement = Announcement {
            channel: 123,
            title: format!(" {} ", "t".repeat(120)),
            detail: "🎮 A game".to_owned(),
            thumbnail: Some(vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]),
        };
        assert_eq!(
            announcement.body(),
            json!({
                "channel": "123",
                "title": "t".repeat(100),
                "detail": "🎮 A game",
                "thumbnail": "/9j/4AECAw==",
            })
        );
        // No picture, or one that is not a JPEG, or too large: the field is empty, which the server takes.
        let too_large = {
            let mut jpeg = vec![0xFF, 0xD8];
            jpeg.extend(std::iter::repeat_n(0, THUMBNAIL_MAX));
            jpeg
        };
        for thumbnail in [None, Some(vec![0x89, 0x50, 0x4E, 0x47]), Some(too_large)] {
            assert_eq!(
                Announcement {
                    thumbnail,
                    ..announcement.clone()
                }
                .body()["thumbnail"],
                ""
            );
        }
    }

    #[test]
    fn a_quality_is_what_the_server_takes() {
        assert!(
            Quality {
                resolution: 1080,
                fps: 60,
                style: "rainbow"
            }
            .valid()
        );
        assert!(
            Quality {
                resolution: 0,
                fps: 30,
                style: ""
            }
            .valid()
        );
        assert!(
            !Quality {
                resolution: 4321,
                fps: 60,
                style: ""
            }
            .valid()
        );
        assert!(
            !Quality {
                resolution: 1080,
                fps: 0,
                style: ""
            }
            .valid()
        );
        assert!(
            !Quality {
                resolution: 1080,
                fps: 241,
                style: ""
            }
            .valid()
        );
        assert!(
            !Quality {
                resolution: 1080,
                fps: 60,
                style: "Rainbow"
            }
            .valid()
        );
        assert!(
            !Quality {
                resolution: 1080,
                fps: 60,
                style: "abcdefghijklmnopq"
            }
            .valid()
        );
    }

    #[test]
    fn the_errors_say_what_the_server_said() {
        assert_eq!(
            Error::Status(409, "Já existe uma transmissão nesta sala".to_owned()).to_string(),
            "the server answered 409: Já existe uma transmissão nesta sala"
        );
    }
}
