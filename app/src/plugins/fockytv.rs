//! FockyTV (a user plugin for Vencord, `FelipeMayerDev/fockytv-vencord-plugin`, GPL-3.0-or-later): a Go Live of ours
//! goes to the FockyTV server, and the server's bot tells the voice channel.
//!
//! As the original, this takes Discord's share over: with the plugin on, the Go Live is captured here and published
//! only to FockyTV's LiveKit (`dc-livekit`), and nobody on Discord without the plugin sees it. The FockyTV lives of the
//! call (`/api/status`) show as stream tiles and play through the same decode and playout as Discord streams. Cameras
//! use separate rooms and camera tiles. GAP: the call's music, watch party, annotations, GitHub and Jira panels.
//!
//! The calls go out from `net` (its `PluginFockyTv` request and its `fockytv` module); this side only reads the
//! settings and words the notices. The server's protocol is `dc-fockytv`'s, and the session itself `dc-livekit`'s (P2P viewers `dc-whip`'s answerer).
//! On the insider channel the soundboard travels with the live: `dc-fockytv::jam` carries a played sound to the
//! watch room, and a sound of the room's back.

/// What a live reads of the settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    /// The update channel, which is the server (`updateBranch`): `main` or `insider`.
    pub channel: String,
    /// The title the announcement has instead of "Live de <name>" (`liveTitle`); empty for that.
    pub title: String,
    /// The style of the badge and of the ring (`liveStyle`).
    pub style: &'static str,
}

/// A Go Live of ours as it starts: what the live is named after, and what the voice channel is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Share {
    /// The owner's username: the live's key on the server.
    pub username: String,
    /// The owner as the announcement names them: the global name, else the username.
    pub display_name: String,
    /// The owner's Discord id: the nick their watch room knows, and the `to` a viewer's sound is addressed to.
    pub owner_id: String,
    /// Whether the share has sound: the live announces an audio line only then, for the server's media not to wait
    /// for one that never comes.
    pub audio: bool,
    /// The voice channel the Go Live is in.
    pub channel: u64,
    /// Its server: a call in a DM has none, and no announcement.
    pub guild: Option<u64>,
    /// What is shared, by the window's or the screen's name.
    pub source: String,
    /// What the live says of itself to the server.
    pub quality: dc_fockytv::Quality,
    /// The share's top bit rate, bits a second.
    pub bitrate: u32,
    /// The picture's size, announced with the live's video track.
    pub width: u32,
    pub height: u32,
}

/// What the owner is told of a live, as a notification shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub title: &'static str,
    pub body: String,
}

impl Notice {
    /// The live is up.
    pub(crate) fn live(key: &str) -> Self {
        Self {
            title: "FockyTV",
            body: format!("Transmitindo como {key} no FockyTV."),
        }
    }

    /// The server understood the offer and would not take it.
    pub(crate) fn refused(status: u16, reason: &str) -> Self {
        Self {
            title: "FockyTV: falha ao transmitir",
            body: format!("FockyTV ({status}): {reason}"),
        }
    }

    /// The owner's username is no key on the server (rare: a name Discord no longer gives).
    pub(crate) fn no_key() -> Self {
        Self {
            title: "FockyTV: falha ao transmitir",
            body: dc_fockytv::InvalidKey.to_string(),
        }
    }

    /// The live did not come up.
    pub(crate) fn failed(failure: &dc_whip::Failure) -> Self {
        Self {
            title: "FockyTV: falha ao transmitir",
            body: failure_text(failure).to_owned(),
        }
    }

    /// The live was up and fell.
    pub(crate) fn fell() -> Self {
        Self {
            title: "FockyTV",
            body: "A live no FockyTV caiu e a transmissão foi encerrada. Inicie outra para voltar.".to_owned(),
        }
    }
}

/// Why a live did not come up, in the original's words where it has them.
fn failure_text(failure: &dc_whip::Failure) -> &'static str {
    match failure {
        dc_whip::Failure::ConnectTimeout => {
            "Tempo esgotado ao conectar ao FockyTV. Verifique a rede/VPN e a porta de mídia do servidor."
        }
        dc_whip::Failure::Disconnected | dc_whip::Failure::Session(_) => {
            "Falha na conexão WebRTC com o FockyTV."
        }
        dc_whip::Failure::Endpoint(_) => "O servidor FockyTV não pôde ser alcançado.",
        dc_whip::Failure::Socket(_) => "Não foi possível abrir a conexão de mídia com o FockyTV.",
    }
}

/// Whether a live of ours offers itself peer to peer (`p2p`, on by default): up to three viewers whose
/// plugin asks get the stream straight from here, beside the server's. Read while the live goes, so a change takes
/// effect on it (`net::fockytv`).
pub(crate) fn p2p_on() -> bool {
    crate::plugins::with(|state| state.value("FockyTV", "p2p").as_bool() == Some(true))
}

/// The announcement's title (`announceLive` in the original): the setting's, else "Live de <name>".
pub(crate) fn title(settings: &Settings, display_name: &str) -> String {
    if settings.title.trim().is_empty() {
        format!("Live de {display_name}")
    } else {
        settings.title.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notices_say_what_the_originals_say() {
        assert_eq!(Notice::live("alice").title, "FockyTV");
        assert_eq!(
            Notice::live("alice").body,
            "Transmitindo como alice no FockyTV."
        );
        assert_eq!(
            Notice::refused(400, "session already has a host (active)").body,
            "FockyTV (400): session already has a host (active)"
        );
        assert_eq!(
            Notice::refused(400, "x").title,
            "FockyTV: falha ao transmitir"
        );
        assert_eq!(
            Notice::failed(&dc_whip::Failure::ConnectTimeout).body,
            "Tempo esgotado ao conectar ao FockyTV. Verifique a rede/VPN e a porta de mídia do servidor."
        );
        assert_eq!(
            Notice::failed(&dc_whip::Failure::Disconnected).body,
            "Falha na conexão WebRTC com o FockyTV."
        );
        assert_eq!(
            Notice::failed(&dc_whip::Failure::Session("a".to_owned())).body,
            "Falha na conexão WebRTC com o FockyTV."
        );
        assert_eq!(
            Notice::failed(&dc_whip::Failure::Endpoint("x".to_owned())).body,
            "O servidor FockyTV não pôde ser alcançado."
        );
        assert_eq!(
            Notice::failed(&dc_whip::Failure::Socket("x".to_owned())).body,
            "Não foi possível abrir a conexão de mídia com o FockyTV."
        );
        assert_eq!(Notice::no_key().title, "FockyTV: falha ao transmitir");
        assert_eq!(
            Notice::no_key().body,
            "Nick inválido: use 1–32 letras ASCII, números, _, - ou ."
        );
        assert_eq!(Notice::fell().title, "FockyTV");
        assert!(Notice::fell().body.starts_with("A live no FockyTV caiu."));
    }

    #[test]
    fn the_announcement_has_the_setting_s_title_or_the_owners_name() {
        let settings = |title: &str| Settings {
            channel: "main".to_owned(),
            title: title.to_owned(),
            style: "rainbow",
        };
        assert_eq!(title(&settings(""), "Alice"), "Live de Alice");
        assert_eq!(title(&settings("   "), "Alice"), "Live de Alice");
        // As it stands: the server trims and cuts it.
        assert_eq!(
            title(&settings(" Racha de sexta "), "Alice"),
            " Racha de sexta "
        );
    }
}

/// Who has the plugin on right now, by lowercase username, and whether on the insider channel: the `[FTV]` tag of
/// the voice list (`ftvUsers` of the original). `net::fockytv::presence` keeps it.
pub(crate) static PRESENCE: std::sync::Mutex<std::collections::BTreeMap<String, bool>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Whether `username` has the plugin on (`Some(insider)`), as the last presence poll saw.
pub(crate) fn presence_of(username: &str) -> Option<bool> {
    PRESENCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&username.to_lowercase())
        .copied()
}

/// A FockyTV live on the server of the plugin's channel, as `/api/status` lists it: its exact stream key and what it
/// says it sends at most (height, 0 for the source's own size, and pictures a second).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Live {
    pub key: String,
    pub quality: Option<(u32, u32)>,
}

/// The lives the last `/api/status` poll saw, by lowercase stream key (the owner's username): the plugin's
/// `refreshLives` map, which tells whose Go Live in the call is a FockyTV live.
pub(crate) static LIVES: std::sync::Mutex<std::collections::BTreeMap<String, Live>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// `username`'s FockyTV live, if the last poll saw one.
pub(crate) fn live_of(username: &str) -> Option<Live> {
    LIVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&username.to_lowercase())
        .cloned()
}
