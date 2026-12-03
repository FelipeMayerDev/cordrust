//! The watch room's WebSocket, the "jam": where a live's viewers and its owner meet, and the soundboard travels
//! (`/api/fixed/ws/jam` of the server, `watch-party.ts` of the original plugin).
//!
//! A member is a query string: `room=watch:<voice channel>`, `nick=<Discord user id>`, `watch=1`. The server keeps
//! no state but the members and relays blind: a `{type: "soundboard", to, clip}` goes to the member it names, with
//! `from` set to the sender's nick; a nick that joins twice evicts the older socket. This side speaks the original
//! plugin's share of the protocol: it tracks the room's members (`peers`, `peer-joined`, `peer-left`), sends a
//! played sound to each of them, and hands the sounds addressed to us to the app, with the original's checks
//! (nicks are 5 to 25 digits, the sender is a member, the clip is one a viewer can fetch and play).
//!
//! The room also carries the experimental P2P signaling of a live of ours (protocol v1, shared with the plugin's
//! viewers): the members as they come and go, and a viewer's `p2p-offer` and `p2p-bye` addressed to us, go to the
//! live ([`P2p`]); the live's `p2p-ready`, `p2p-gone`, `p2p-answer`, `p2p-refused` and `p2p-bye` go out as lines
//! addressed to one member ([`Out::Line`]), which the server relays blind with `from` set to our nick.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// One soundboard sound as the room carries it (`SoundboardClip` of the original): a CDN sound's id and how loud
/// its owner plays it.
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    /// The CDN sound's id (`soundId`): 1 to 25 digits, so it cannot carry a URL of its own.
    pub sound_id: String,
    /// How loud it plays (`volume`), 0 to 1.
    pub volume: f64,
}

/// A clip the room's rules refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidClip;

/// The clip a played sound carries, if it is one the room accepts (`soundboardClip` of the original).
pub fn clip(sound_id: &str, volume: f64) -> Result<Clip, InvalidClip> {
    let valid = !sound_id.is_empty()
        && sound_id.len() <= 25
        && sound_id.bytes().all(|byte| byte.is_ascii_digit())
        && (0.0..=1.0).contains(&volume);
    valid
        .then(|| Clip {
            sound_id: sound_id.to_owned(),
            volume,
        })
        .ok_or(InvalidClip)
}

/// The room a live's voice channel holds (`watch:<channel>` of the original).
pub fn room(channel: u64) -> String {
    format!("watch:{channel}")
}

/// The room's WebSocket address on a server (`open` of the original), the query built the way the original's
/// `URLSearchParams` serializes it.
pub fn url(server: &str, channel: u64, nick: &str) -> String {
    room_url(server, &room(channel), nick)
}

/// Webcam signaling is independent of screen sharing. A five-zero prefix reserves a watch room outside
/// the Discord snowflake namespace while keeping the server's numeric watch-room format.
pub fn camera_url(server: &str, owner: u64, nick: &str) -> String {
    room_url(server, &format!("watch:00000{owner}"), nick)
}

fn room_url(server: &str, room: &str, nick: &str) -> String {
    let base = server.trim_end_matches('/');
    let base = base
        .strip_prefix("https://")
        .map(|rest| format!("wss://{rest}"))
        .or_else(|| {
            base.strip_prefix("http://")
                .map(|rest| format!("ws://{rest}"))
        })
        .unwrap_or_else(|| base.to_owned());
    let mut query = String::new();
    for (key, value) in [("room", room), ("nick", nick), ("watch", "1")] {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(key);
        query.push('=');
        query.push_str(&encoded(value));
    }
    format!("{base}/api/fixed/ws/jam?{query}")
}

/// What `URLSearchParams` makes of a value: everything but `*`, `-`, `.`, `_` and alphanumerics is percent-encoded,
/// a space is a `+`.
fn encoded(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'*' | b'-' | b'.' | b'_' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// What the room tells us.
#[derive(Clone, Debug, PartialEq)]
pub enum Told {
    /// A sound addressed to us, from a member of the room.
    Sound { clip: Clip, from: String },
    /// The P2P signaling's share of the room.
    P2p(P2p),
    /// Another socket took our nick; the server closed ours.
    Evicted,
}

/// What the room tells a live of ours for its P2P viewers.
#[derive(Clone, Debug, PartialEq)]
pub enum P2p {
    /// The room's members as it greets us, on every (re)connection: each is told we take offers.
    Peers(Vec<String>),
    /// A member came, or came back on a new socket: it is told too.
    Joined(String),
    /// A member left: its session, if it had one, ends.
    Left(String),
    /// A member's offer, addressed to us: complete, its candidates inside.
    Offer { from: String, sdp: String },
    Ready { from: String },
    Answer { from: String, sdp: String },
    Unavailable { from: String },
    /// A member ends its session.
    Bye { from: String },
}

/// What the live hands the room to send.
#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    /// A played sound, for every member.
    Sound(Clip),
    /// A line already addressed to one member, sent as it is: the P2P signaling's.
    Line(String),
}

/// A nick of the room: 5 to 25 digits, as the original's readers take it.
fn as_nick(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|nick| (5..=25).contains(&nick.len()) && nick.bytes().all(|b| b.is_ascii_digit()))
}

/// What a line from the room is, against the original's reader (`onmessage` of `watch-party.ts`): the members
/// known so far go in and are kept as the room says, and what survives its checks comes out.
pub fn read(line: &str, nick: &str, peers: &mut Vec<String>) -> Option<Told> {
    let msg = serde_json::from_str::<Value>(line).ok()?;
    match msg.get("type")?.as_str()? {
        "peers" => {
            let list = msg.get("peers")?.as_array()?;
            peers.clear();
            for value in list {
                if let Some(other) = as_nick(Some(value))
                    .filter(|other| *other != nick && !peers.iter().any(|known| known == other))
                {
                    peers.push(other.to_owned());
                }
            }
            Some(Told::P2p(P2p::Peers(peers.clone())))
        }
        "peer-joined" | "peer-left" => {
            let other = as_nick(msg.get("nick"))?;
            if other == nick {
                return None;
            }
            if msg.get("type").and_then(Value::as_str) == Some("peer-joined") {
                if !peers.iter().any(|known| known == other) {
                    peers.push(other.to_owned());
                }
                Some(Told::P2p(P2p::Joined(other.to_owned())))
            } else {
                peers.retain(|known| known != other);
                Some(Told::P2p(P2p::Left(other.to_owned())))
            }
        }
        "soundboard" => {
            let carried = msg.get("clip")?;
            let clip = clip(
                carried.get("soundId")?.as_str()?,
                carried.get("volume")?.as_f64()?,
            )
            .ok()?;
            let to = msg.get("to")?.as_str()?;
            let from = as_nick(msg.get("from"))?;
            (to == nick && peers.iter().any(|known| known == from)).then_some(Told::Sound {
                clip,
                from: from.to_owned(),
            })
        }
        kind @ ("p2p-offer" | "p2p-bye" | "p2p-ready" | "p2p-answer" | "p2p-gone" | "p2p-refused") => {
            let from = as_nick(msg.get("from"))?.to_owned();
            if msg.get("to")?.as_str()? != nick || !peers.iter().any(|known| *known == from) {
                return None;
            }
            Some(Told::P2p(match kind {
                "p2p-offer" => P2p::Offer { from, sdp: msg.get("sdp")?.as_str()?.to_owned() },
                "p2p-answer" => P2p::Answer { from, sdp: msg.get("sdp")?.as_str()?.to_owned() },
                "p2p-ready" => P2p::Ready { from },
                "p2p-bye" => P2p::Bye { from },
                _ => P2p::Unavailable { from },
            }))
        }
        "evicted" => Some(Told::Evicted),
        // pong, the watch's state and the drawings: the other features' traffic.
        _ => None,
    }
}

/// The line a played sound is sent as, to one member (`sendSound` of the original, one message per peer).
pub fn click(clip: &Clip, to: &str) -> String {
    json!({
        "type": "soundboard",
        "to": to,
        "clip": {"soundId": clip.sound_id, "volume": clip.volume},
    })
    .to_string()
}

/// A P2P line to one member that carries nothing else: `p2p-ready`, `p2p-gone` or `p2p-bye`.
pub fn p2p(kind: &str, to: &str) -> String {
    json!({"type": kind, "to": to}).to_string()
}

/// Our answer to a member's offer.
pub fn p2p_answer(to: &str, sdp: &str) -> String {
    json!({"type": "p2p-answer", "to": to, "sdp": sdp}).to_string()
}

pub fn p2p_offer(to: &str, sdp: &str) -> String {
    json!({"type": "p2p-offer", "to": to, "sdp": sdp}).to_string()
}

/// A member's offer refused: `off`, `full`, `no-live` or `error`.
pub fn p2p_refused(to: &str, reason: &str) -> String {
    json!({"type": "p2p-refused", "to": to, "reason": reason}).to_string()
}

/// The heartbeat (`ping` every 25 s of the original).
pub fn ping() -> String {
    json!({"type": "ping"}).to_string()
}

/// How long the next try at the room waits (`delay` of the original: 3 s doubling to 30 s; it resets once the room
/// takes the socket). The first try after a fall waits 3 s.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(3u64.saturating_mul(1 << attempt.min(4)).min(30))
}

/// What a session says to whoever holds it.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A sound addressed to us.
    Sound { clip: Clip, from: String },
    /// The P2P signaling's share of the room.
    P2p(P2p),
    /// The clicks ended (the live is over) and the socket was shut: the session is done.
    Ended,
}

/// The session: one socket at a time, reconnecting with [`backoff`] for as long as the clicks keep coming, with a
/// [`ping`] out every so often. It ends when the clicks end, and the room is told goodbye with a close frame (its
/// `leave` takes the nick out).
///
/// The session drives itself: hand it the click channel and the event channel, and let them drop with the live.
pub async fn run(
    address: String,
    nick: String,
    mut clicks: mpsc::UnboundedReceiver<Out>,
    events: mpsc::UnboundedSender<Event>,
    connect_within: Duration,
    ping_every: Duration,
) {
    let mut attempt = 0;
    loop {
        let connected = tokio::time::timeout(connect_within, connect_async(&address)).await;
        let Ok(Ok((mut socket, _))) = connected else {
            tokio::time::sleep(backoff(attempt)).await;
            attempt += 1;
            continue;
        };
        attempt = 0;
        let mut heartbeat = tokio::time::interval(ping_every);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let mut peers = Vec::new();
        let fell = loop {
            tokio::select! {
                incoming = socket.next() => match incoming {
                    // What counts here is the room's rules, not the wire's shape: anything that is not a line is a
                    // fall, and the session starts over.
                    Some(Ok(Message::Text(line))) => match read(&line, &nick, &mut peers) {
                        Some(Told::Sound { clip, from }) => {
                            if events.send(Event::Sound { clip, from }).is_err() {
                                break true;
                            }
                        }
                        Some(Told::P2p(p2p)) => {
                            if events.send(Event::P2p(p2p)).is_err() {
                                break true;
                            }
                        }
                        Some(Told::Evicted) => break false,
                        None => {}
                    },
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break false,
                    Some(Ok(_)) => {}
                },
                played = clicks.recv() => match played {
                    Some(Out::Line(line)) => {
                        if socket.send(Message::Text(line.into())).await.is_err() {
                            break false;
                        }
                    }
                    Some(Out::Sound(sound)) => {
                        let mut fell = false;
                        for peer in &peers {
                            if socket.send(Message::Text(click(&sound, peer).into())).await.is_err() {
                                fell = true;
                                break;
                            }
                        }
                        if fell {
                            break false;
                        }
                    }
                    // The clicks are over: the room is told goodbye and the session with it.
                    None => break true,
                },
                _ = heartbeat.tick() => {
                    if socket.send(Message::Text(ping().into())).await.is_err() {
                        break false;
                    }
                }
            }
        };
        let _ = socket.send(Message::Close(None)).await;
        if fell {
            let _ = events.send(Event::Ended);
            return;
        }
        tokio::time::sleep(backoff(attempt)).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_is_digits_and_a_volume_between_zero_and_one() {
        assert_eq!(
            clip("1234567890123456789012345", 0.8).as_ref(),
            Ok(&Clip {
                sound_id: "1234567890123456789012345".to_owned(),
                volume: 0.8,
            })
        );
        // Empty, too long (the room takes 1 to 25 digits), or not all digits: none is a sound the room carries.
        assert_eq!(clip("", 0.5), Err(InvalidClip));
        assert_eq!(clip("12345678901234567890123456", 0.5), Err(InvalidClip));
        assert_eq!(clip("12345678901a", 0.5), Err(InvalidClip));
        // A negative, a NaN and an infinite volume are refused; the ends are taken.
        assert_eq!(clip("1", -0.1), Err(InvalidClip));
        assert_eq!(clip("1", f64::NAN), Err(InvalidClip));
        assert_eq!(clip("1", f64::INFINITY), Err(InvalidClip));
        assert!(clip("1", 0.0).is_ok() && clip("1", 1.0).is_ok());
    }

    #[test]
    fn the_address_is_the_jam_path_with_the_query_url_encoded() {
        assert_eq!(
            url(
                "https://fockytv-insider.felipemayer.com.br",
                9,
                "123456789012345678"
            ),
            "wss://fockytv-insider.felipemayer.com.br/api/fixed/ws/jam\
             ?room=watch%3A9&nick=123456789012345678&watch=1"
        );
        assert_eq!(
            url("http://127.0.0.1:8080/", 123, "12345"),
            "ws://127.0.0.1:8080/api/fixed/ws/jam?room=watch%3A123&nick=12345&watch=1"
        );
    }

    #[test]
    fn the_room_members_follow_the_room() {
        let mut peers = Vec::new();
        // The first list replaces whatever there was; our own nick never enters it, and neither does a nick that
        // is not 5 to 25 digits.
        read(
            r#"{"type":"peers","peers":["12345","1","6789012345678901234567890123","abcdefgh","67890"]}"#,
            "12345",
            &mut peers,
        );
        assert_eq!(peers, ["67890"].map(str::to_owned));
        // A join adds once, a leave takes out, an invalid one changes nothing.
        read(
            r#"{"type":"peer-joined","nick":"24680"}"#,
            "12345",
            &mut peers,
        );
        read(
            r#"{"type":"peer-joined","nick":"24680"}"#,
            "12345",
            &mut peers,
        );
        read(
            r#"{"type":"peer-joined","nick":"135"}"#,
            "12345",
            &mut peers,
        );
        read(
            r#"{"type":"peer-joined","nick":"12345"}"#,
            "12345",
            &mut peers,
        );
        assert_eq!(peers, ["67890", "24680"].map(str::to_owned));
        read(
            r#"{"type":"peer-left","nick":"67890"}"#,
            "12345",
            &mut peers,
        );
        assert_eq!(peers, ["24680"].map(str::to_owned));
        // A new list replaces, it does not merge.
        read(
            r#"{"type":"peers","peers":["24680","11111"]}"#,
            "12345",
            &mut peers,
        );
        assert_eq!(peers, ["24680", "11111"].map(str::to_owned));
    }

    #[test]
    fn a_sound_is_ours_when_it_names_us_and_a_member_sends_it() {
        let mut peers = vec!["24680".to_owned()];
        let clip = r#"{"soundId":"123","volume":0.5}"#;
        assert_eq!(
            read(
                &format!(r#"{{"type":"soundboard","to":"12345","from":"24680","clip":{clip}}}"#),
                "12345",
                &mut peers
            ),
            Some(Told::Sound {
                clip: Clip {
                    sound_id: "123".to_owned(),
                    volume: 0.5,
                },
                from: "24680".to_owned(),
            })
        );
        // Addressed to another member, from someone who left, or carrying a clip the rules refuse: none is told.
        assert_eq!(
            read(
                &format!(r#"{{"type":"soundboard","to":"24680","from":"24680","clip":{clip}}}"#),
                "12345",
                &mut peers
            ),
            None
        );
        assert_eq!(
            read(
                &format!(r#"{{"type":"soundboard","to":"12345","from":"99999","clip":{clip}}}"#),
                "12345",
                &mut peers
            ),
            None
        );
        assert_eq!(
            read(
                r#"{"type":"soundboard","to":"12345","from":"24680","clip":{"soundId":"http://x","volume":0.5}}"#,
                "12345",
                &mut peers
            ),
            None
        );
        assert_eq!(
            read(
                r#"{"type":"soundboard","to":"12345","from":"24680","clip":{"soundId":"123","volume":2}}"#,
                "12345",
                &mut peers
            ),
            None
        );
    }

    #[test]
    fn an_eviction_is_told_and_other_traffic_is_not() {
        let mut peers = Vec::new();
        assert_eq!(
            read(r#"{"type":"evicted"}"#, "12345", &mut peers),
            Some(Told::Evicted)
        );
        assert_eq!(read(r#"{"type":"pong","t":1}"#, "12345", &mut peers), None);
        assert_eq!(read("not json", "12345", &mut peers), None);
        assert_eq!(
            read(r#"{"type":"chat","text":"oi"}"#, "12345", &mut peers),
            None
        );
    }

    #[test]
    fn the_p2p_signaling_is_told_and_written_as_protocol_v1_says() {
        let mut peers = Vec::new();
        assert_eq!(
            read(r#"{"type":"peers","peers":["24680","12345"]}"#, "12345", &mut peers),
            Some(Told::P2p(P2p::Peers(vec!["24680".to_owned()])))
        );
        assert_eq!(
            read(r#"{"type":"peer-joined","nick":"67890"}"#, "12345", &mut peers),
            Some(Told::P2p(P2p::Joined("67890".to_owned())))
        );
        // An offer addressed to us from a member, as the server relays it.
        assert_eq!(
            read(
                r#"{"type":"p2p-offer","to":"12345","sdp":"v=0\r\n","from":"67890"}"#,
                "12345",
                &mut peers
            ),
            Some(Told::P2p(P2p::Offer {
                from: "67890".to_owned(),
                sdp: "v=0\r\n".to_owned(),
            }))
        );
        assert_eq!(
            read(r#"{"type":"p2p-bye","to":"12345","from":"24680"}"#, "12345", &mut peers),
            Some(Told::P2p(P2p::Bye {
                from: "24680".to_owned()
            }))
        );
        assert_eq!(
            read(r#"{"type":"p2p-ready","to":"12345","from":"24680"}"#, "12345", &mut peers),
            Some(Told::P2p(P2p::Ready { from: "24680".to_owned() }))
        );
        assert_eq!(
            read(r#"{"type":"p2p-answer","to":"12345","sdp":"v=0","from":"24680"}"#, "12345", &mut peers),
            Some(Told::P2p(P2p::Answer { from: "24680".to_owned(), sdp: "v=0".to_owned() }))
        );
        // Addressed to someone else, from a stranger, or an offer without its SDP: none is told.
        for line in [
            r#"{"type":"p2p-offer","to":"24680","sdp":"v=0","from":"67890"}"#,
            r#"{"type":"p2p-offer","to":"12345","sdp":"v=0","from":"99999"}"#,
            r#"{"type":"p2p-offer","to":"12345","from":"67890"}"#,
            r#"{"type":"p2p-bye","to":"12345"}"#,
        ] {
            assert_eq!(read(line, "12345", &mut peers), None, "{line}");
        }
        assert_eq!(
            read(r#"{"type":"peer-left","nick":"67890"}"#, "12345", &mut peers),
            Some(Told::P2p(P2p::Left("67890".to_owned())))
        );
        assert_eq!(
            p2p("p2p-ready", "24680"),
            r#"{"type":"p2p-ready","to":"24680"}"#
        );
        assert_eq!(p2p("p2p-gone", "24680"), r#"{"type":"p2p-gone","to":"24680"}"#);
        assert_eq!(
            p2p_answer("24680", "v=0\r\n"),
            r#"{"type":"p2p-answer","to":"24680","sdp":"v=0\r\n"}"#
        );
        assert_eq!(
            p2p_refused("24680", "full"),
            r#"{"type":"p2p-refused","to":"24680","reason":"full"}"#
        );
    }

    #[test]
    fn camera_signaling_uses_a_separate_valid_watch_room() {
        let vip = u64::MAX;
        let url = camera_url("https://example.test", vip, "12345");
        assert!(url.ends_with("room=watch%3A0000018446744073709551615&nick=12345&watch=1"));
        assert_ne!(url, super::url("https://example.test", vip, "12345"));
    }

    #[test]
    fn a_click_is_one_line_per_member_with_the_clip_as_the_room_takes_it() {
        let clip = Clip {
            sound_id: "123".to_owned(),
            volume: 0.5,
        };
        assert_eq!(
            click(&clip, "24680"),
            r#"{"type":"soundboard","to":"24680","clip":{"soundId":"123","volume":0.5}}"#
        );
        assert_eq!(ping(), r#"{"type":"ping"}"#);
    }

    #[test]
    fn the_next_try_doubles_to_a_minute_cap_of_thirty_seconds() {
        assert_eq!(backoff(0), Duration::from_secs(3));
        assert_eq!(backoff(1), Duration::from_secs(6));
        assert_eq!(backoff(2), Duration::from_secs(12));
        assert_eq!(backoff(3), Duration::from_secs(24));
        assert_eq!(backoff(4), Duration::from_secs(30));
        assert_eq!(backoff(9), Duration::from_secs(30));
    }

    /// A jam of lies: one socket that sends the room's greeting, echoes every line back, and adds a sound of its
    /// own addressed to us — enough for one round of the room.
    struct Fake {
        address: String,
        received: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Fake {
        /// The room and the sign it gave its greeting.
        async fn start() -> (Self, tokio::sync::oneshot::Receiver<()>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (greeted, joins) = tokio::sync::oneshot::channel();
            let known = received.clone();
            tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let greeting = Message::Text(r#"{"type":"peers","peers":["24680"]}"#.into());
                if socket.send(greeting).await.is_err() {
                    return;
                }
                let _ = greeted.send(());
                // The room's own sound goes once, after the first line of ours; everything else comes back as it
                // came, the way an echo server answers.
                let mut answered = false;
                while let Some(Ok(message)) = socket.next().await {
                    match message {
                        Message::Text(line) => {
                            known.lock().unwrap().push(line.to_string());
                            // The echo is addressed to the other member, so our reader drops it.
                            if socket.send(Message::Text(line.clone())).await.is_err() {
                                break;
                            }
                            if !answered {
                                answered = true;
                                let sound = Message::Text(
                                    r#"{"type":"soundboard","to":"12345","from":"24680","clip":{"soundId":"999","volume":0.7}}"#.into(),
                                );
                                if socket.send(sound).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            });
            (Self { address, received }, joins)
        }

        /// A session against the fake, with the delays a test can wait through.
        fn session(
            &self,
        ) -> (
            mpsc::UnboundedSender<Out>,
            mpsc::UnboundedReceiver<Event>,
            tokio::task::JoinHandle<()>,
        ) {
            let (clicks, click_lines) = mpsc::unbounded_channel();
            let (events, told) = mpsc::unbounded_channel();
            let task = tokio::spawn(run(
                format!("ws://{}/api/fixed/ws/jam", self.address),
                "12345".to_owned(),
                click_lines,
                events,
                Duration::from_millis(300),
                Duration::from_millis(200),
            ));
            (clicks, told, task)
        }

        /// Waits until the room has taken the line given. The heartbeats share the wire, so no line has a fixed
        /// place among what the room takes.
        async fn sees(&self, line: &str) {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if self
                    .received
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|taken| taken == line)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!(
                "the room took {:?}, not the line {line:?}",
                self.received.lock().unwrap()
            );
        }
    }

    #[tokio::test]
    async fn a_click_reaches_the_room_and_what_is_ours_comes_back_told() {
        let (fake, joined) = Fake::start().await;
        let (clicks, mut told, task) = fake.session();
        // The room's greeting is in before anything is sent: a click while no member is known goes nowhere.
        tokio::time::timeout(Duration::from_secs(2), joined)
            .await
            .unwrap()
            .expect("the room greeted us");

        // One click, one line for each member the room named. A click that arrives before the client has read the
        // room's greeting goes nowhere, as in the original, so the click goes again until the room takes one.
        let expected = click(
            &Clip {
                sound_id: "123".to_owned(),
                volume: 0.5,
            },
            "24680",
        );
        for _ in 0..40 {
            clicks.send(Out::Sound(clip("123", 0.5).unwrap())).unwrap();
            let taken = {
                let taken = fake.received.lock().unwrap();
                taken.iter().any(|line| line == &expected)
            };
            if taken {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        fake.sees(expected.as_str()).await;

        // The room's greeting is told first, for the P2P signaling.
        let greeting = tokio::time::timeout(Duration::from_secs(2), told.recv())
            .await
            .unwrap();
        assert_eq!(
            greeting,
            Some(Event::P2p(P2p::Peers(vec!["24680".to_owned()])))
        );
        // The echo of our click is addressed to the other member, so only the room's own sound is told.
        let told_sound = tokio::time::timeout(Duration::from_secs(2), told.recv())
            .await
            .unwrap();
        assert_eq!(
            told_sound,
            Some(Event::Sound {
                clip: Clip {
                    sound_id: "999".to_owned(),
                    volume: 0.7,
                },
                from: "24680".to_owned(),
            })
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), told.recv())
                .await
                .is_err(),
            "the echo is not a sound of ours"
        );

        // The clicks over, the session shuts the socket and says so.
        drop(clicks);
        let ended = tokio::time::timeout(Duration::from_secs(2), told.recv())
            .await
            .unwrap();
        assert_eq!(ended, Some(Event::Ended));
        let done = tokio::time::timeout(Duration::from_secs(2), task).await;
        assert!(done.is_ok(), "the session ends when the clicks do");
    }
}
