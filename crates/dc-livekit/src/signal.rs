//! LiveKit's signaling as this client speaks it: the server's token for a room (FockyTV's `POST /api/livekit/join`),
//! the WebSocket on the legacy `/rtc` path, and the protobuf messages on it.

use std::time::Duration;

use dc_whip::Failure;
use futures_util::{SinkExt, StreamExt};
use livekit_protocol::{
    AddTrackRequest, AudioTrackFeature, JoinResponse, LeaveRequest, SessionDescription,
    SignalRequest, SignalResponse, SignalTarget, TrackSource, TrackType, TrickleRequest,
    VideoLayer, VideoQuality, leave_request, signal_request, signal_response,
};
use prost::Message as _;
use serde::Deserialize;
use str0m::Candidate;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::debug;
use url::Url;

/// LiveKit's signaling protocol version this client speaks: the legacy two-connection mode, where the server answers
/// the publisher's offer and makes its own offer for what is subscribed.
pub const PROTOCOL: u32 = 16;
/// How long the token call, the WebSocket and the join have to happen.
pub const JOIN_TIMEOUT: Duration = Duration::from_secs(15);

/// What the server's token call returned.
#[derive(Debug, Deserialize)]
pub struct Grant {
    pub token: String,
    /// Where LiveKit's own API is proxied on the server: `/livekit`.
    pub path: String,
}

/// Why there is no token: the server's own refusal (`409` when the room already has a live), or no answer at all.
#[derive(Debug)]
pub enum Refusal {
    Answered { status: u16, reason: String },
    Failed(Failure),
}

/// `POST {base}/api/livekit/join`: a token for `room` as its publisher or as a viewer named `viewer`.
pub async fn grant(
    client: &reqwest::Client,
    base: &str,
    room: &str,
    publisher: bool,
    viewer: Option<&str>,
) -> Result<Grant, Refusal> {
    let mut body =
        serde_json::json!({ "room": room, "role": if publisher { "publisher" } else { "viewer" } });
    if let Some(viewer) = viewer {
        body["viewer"] = viewer.into();
    }
    request_grant(client, base, body).await
}

/// `POST {base}/api/livekit/join` as a controller: a token that receives and publishes gamepad data on a live room,
/// and never media.
pub async fn grant_controller(
    client: &reqwest::Client,
    base: &str,
    room: &str,
    viewer: Option<&str>,
) -> Result<Grant, Refusal> {
    let mut body = serde_json::json!({ "room": room, "role": "controller" });
    if let Some(viewer) = viewer {
        body["viewer"] = viewer.into();
    }
    request_grant(client, base, body).await
}

async fn request_grant(
    client: &reqwest::Client,
    base: &str,
    body: serde_json::Value,
) -> Result<Grant, Refusal> {
    let url = format!("{}/api/livekit/join", base.trim_end_matches('/'));
    let failed =
        |error: reqwest::Error| Refusal::Failed(Failure::Endpoint(error.without_url().to_string()));
    let call = async {
        let response = client.post(url).json(&body).send().await.map_err(failed)?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(failed)?;
        if status != 200 {
            return Err(Refusal::Answered {
                status,
                reason: text.trim().chars().take(300).collect(),
            });
        }
        serde_json::from_str(&text).map_err(|_| {
            Refusal::Failed(Failure::Endpoint(
                "the join answer is not a token".to_owned(),
            ))
        })
    };
    tokio::time::timeout(JOIN_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| {
            Err(Refusal::Failed(Failure::Endpoint(
                "the join call timed out".to_owned(),
            )))
        })
}

/// The signaling WebSocket's address: the server's base with a WebSocket scheme, LiveKit's path under it, and the
/// token in the query as every LiveKit client sends it.
pub fn signal_url(base: &str, path: &str, token: &str, subscribe: bool) -> Result<Url, String> {
    let mut url = Url::parse(base).map_err(|_| "the server address is not a URL".to_owned())?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return Err("the server address is not HTTP".to_owned()),
    };
    url.set_scheme(scheme)
        .map_err(|()| "the server address is not HTTP".to_owned())?;
    url.set_path(&format!("{}/rtc", path.trim_end_matches('/')));
    url.query_pairs_mut()
        .clear()
        .append_pair("access_token", token)
        .append_pair("auto_subscribe", if subscribe { "1" } else { "0" })
        .append_pair("sdk", "rust")
        .append_pair("protocol", &PROTOCOL.to_string());
    Ok(url)
}

/// The signaling connection.
pub struct Signal {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl Signal {
    /// Opens the WebSocket and waits for the server's [`JoinResponse`].
    pub async fn connect(url: Url) -> Result<(Self, JoinResponse), Failure> {
        // Dependencies pull in more than one rustls backend, so it has to be chosen. Fails harmlessly if already set.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let connect = async {
            let (ws, _) = tokio_tungstenite::connect_async(url.as_str())
                .await
                .map_err(|error| {
                    Failure::Endpoint(format!("the signaling did not open: {}", quiet(&error)))
                })?;
            let mut signal = Self { ws };
            loop {
                match signal.recv().await? {
                    signal_response::Message::Join(join) => return Ok((signal, join)),
                    signal_response::Message::Leave(leave) => return Err(left(&leave)),
                    other => debug!(?other, "livekit: before the join"),
                }
            }
        };
        tokio::time::timeout(JOIN_TIMEOUT, connect)
            .await
            .unwrap_or_else(|_| {
                Err(Failure::Endpoint(
                    "the server did not answer the join".to_owned(),
                ))
            })
    }

    pub async fn send(&mut self, message: signal_request::Message) -> Result<(), Failure> {
        let bytes = SignalRequest {
            message: Some(message),
        }
        .encode_to_vec();
        self.ws
            .send(Message::Binary(bytes.into()))
            .await
            .map_err(|error| Failure::Endpoint(format!("the signaling failed: {}", quiet(&error))))
    }

    /// The next message from the server. Cancel-safe: the only await is the stream's own.
    pub async fn recv(&mut self) -> Result<signal_response::Message, Failure> {
        loop {
            let message = match self.ws.next().await {
                Some(Ok(message)) => message,
                Some(Err(error)) => {
                    return Err(Failure::Endpoint(format!(
                        "the signaling failed: {}",
                        quiet(&error)
                    )));
                }
                None => return Err(Failure::Endpoint("the signaling closed".to_owned())),
            };
            match message {
                Message::Binary(bytes) => match SignalResponse::decode(&bytes[..]) {
                    Ok(SignalResponse {
                        message: Some(message),
                    }) => return Ok(message),
                    // A message of a newer protocol than this crate's: nothing here needs it.
                    Ok(SignalResponse { message: None }) => {}
                    Err(error) => debug!("livekit: a signal message did not decode: {error}"),
                },
                Message::Close(_) => {
                    return Err(Failure::Endpoint("the signaling closed".to_owned()));
                }
                _ => {}
            }
        }
    }

    /// Says goodbye and waits for the server to close the WebSocket. Closing it first loses the goodbye: through
    /// FockyTV's proxy the server saw a dropped connection, kept the participant for a reconnection, and the live
    /// stayed in the status for half a minute.
    pub async fn leave(&mut self) {
        let goodbye = async {
            self.send(leave()).await?;
            loop {
                self.recv().await?;
            }
        };
        let _: Result<Result<(), Failure>, _> =
            tokio::time::timeout(Duration::from_secs(2), goodbye).await;
    }
}

/// A WebSocket error without its address: the token is in the query.
fn quiet(error: &tokio_tungstenite::tungstenite::Error) -> String {
    use tokio_tungstenite::tungstenite::Error;
    match error {
        Error::Http(response) => format!("HTTP {}", response.status()),
        other => other.to_string(),
    }
}

/// What the server's own `Leave` means for this session.
pub fn left(leave: &LeaveRequest) -> Failure {
    Failure::Endpoint(format!(
        "the server ended the session ({:?})",
        leave.reason()
    ))
}

/// The client's `Leave`: on purpose, not to come back.
pub fn leave() -> signal_request::Message {
    signal_request::Message::Leave(LeaveRequest {
        reason: livekit_protocol::DisconnectReason::ClientInitiated as i32,
        action: leave_request::Action::Disconnect as i32,
        ..Default::default()
    })
}

/// The screen share's video track, as the reference client announces it: no simulcast, one layer at full size whose
/// bitrate is the encoder's ceiling (the server's allocation reads it).
pub fn add_video(
    cid: &str,
    width: u32,
    height: u32,
    max_bitrate: u32,
    source: super::VideoSource,
) -> signal_request::Message {
    let (name, source) = match source {
        super::VideoSource::Screen => ("screen", TrackSource::ScreenShare),
        super::VideoSource::Camera => ("camera", TrackSource::Camera),
    };
    signal_request::Message::AddTrack(AddTrackRequest {
        cid: cid.to_owned(),
        name: name.to_owned(),
        r#type: TrackType::Video as i32,
        source: source as i32,
        width,
        height,
        layers: vec![VideoLayer {
            quality: VideoQuality::High as i32,
            width,
            height,
            bitrate: max_bitrate,
            ..Default::default()
        }],
        ..Default::default()
    })
}

/// The screen share's sound: stereo, no DTX (a quiet mix is still a mix), no RED. Said both in the old fields and as
/// audio features, as the reference client does.
#[allow(deprecated)]
pub fn add_audio(cid: &str) -> signal_request::Message {
    signal_request::Message::AddTrack(AddTrackRequest {
        cid: cid.to_owned(),
        name: "screen-audio".to_owned(),
        r#type: TrackType::Audio as i32,
        source: TrackSource::ScreenShareAudio as i32,
        disable_dtx: true,
        disable_red: true,
        stereo: true,
        audio_features: vec![
            AudioTrackFeature::TfStereo as i32,
            AudioTrackFeature::TfNoDtx as i32,
        ],
        ..Default::default()
    })
}

pub fn description(kind: &str, sdp: String) -> SessionDescription {
    SessionDescription {
        r#type: kind.to_owned(),
        sdp,
        ..Default::default()
    }
}

/// One local candidate for the server, as a browser's `RTCIceCandidateInit` JSON.
pub fn trickle(candidate: &Candidate, target: SignalTarget) -> signal_request::Message {
    let init = serde_json::json!({
        "candidate": candidate.to_sdp_string(),
        "sdpMid": "0",
        "sdpMLineIndex": 0,
    });
    signal_request::Message::Trickle(TrickleRequest {
        candidate_init: init.to_string(),
        target: target as i32,
        r#final: false,
    })
}

/// The candidate inside the server's trickle; `None` for the end-of-candidates marker or what does not parse.
pub fn candidate(trickle: &TrickleRequest) -> Option<Candidate> {
    #[derive(Deserialize)]
    struct Init {
        candidate: String,
    }
    let init: Init = serde_json::from_str(&trickle.candidate_init).ok()?;
    let line = init.candidate.strip_prefix("a=").unwrap_or(&init.candidate);
    Candidate::from_sdp_string(line).ok()
}

/// The `host:port` of each STUN server among the join's ICE servers. TURN is not spoken here.
pub fn stun_servers(join: &JoinResponse) -> Vec<String> {
    join.ice_servers
        .iter()
        .flat_map(|server| &server.urls)
        .filter_map(|url| url.strip_prefix("stun:"))
        .map(|rest| rest.split('?').next().unwrap_or(rest).to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webcam_video_announces_a_camera_track() {
        let signal_request::Message::AddTrack(track) =
            add_video("video", 640, 480, 600_000, crate::VideoSource::Camera)
        else {
            panic!("expected a camera track request");
        };
        assert_eq!(track.source(), TrackSource::Camera);
        assert_eq!(track.name, "camera");
    }
    use livekit_protocol::IceServer;

    #[test]
    fn the_signal_url_is_the_server_s_with_the_token_in_the_query() {
        let url = signal_url("https://fockytv.example/", "/livekit", "a.b.c", true).unwrap();
        assert_eq!(
            url.as_str(),
            "wss://fockytv.example/livekit/rtc?access_token=a.b.c&auto_subscribe=1&sdk=rust&protocol=16"
        );
        let url = signal_url("http://127.0.0.1:8080", "/livekit", "t", false).unwrap();
        assert_eq!(
            url.as_str(),
            "ws://127.0.0.1:8080/livekit/rtc?access_token=t&auto_subscribe=0&sdk=rust&protocol=16"
        );
        assert!(signal_url("ftp://x", "/livekit", "t", true).is_err());
    }

    #[test]
    #[allow(deprecated)]
    fn requests_round_trip_through_protobuf() {
        let bytes = SignalRequest {
            message: Some(add_video("video", 1920, 1080, 6_000_000, crate::VideoSource::Screen)),
        }
        .encode_to_vec();
        let Some(signal_request::Message::AddTrack(track)) =
            SignalRequest::decode(&bytes[..]).unwrap().message
        else {
            panic!("not an AddTrack");
        };
        assert_eq!(track.source(), TrackSource::ScreenShare);
        assert_eq!(track.r#type(), TrackType::Video);
        assert_eq!((track.width, track.height), (1920, 1080));
        assert_eq!(track.layers[0].bitrate, 6_000_000);

        let Some(signal_request::Message::AddTrack(audio)) = SignalRequest::decode(
            &SignalRequest {
                message: Some(add_audio("audio")),
            }
            .encode_to_vec()[..],
        )
        .unwrap()
        .message
        else {
            panic!("not an AddTrack");
        };
        assert_eq!(audio.source(), TrackSource::ScreenShareAudio);
        assert!(audio.stereo && audio.disable_dtx);

        let Some(signal_request::Message::Leave(leave)) = SignalRequest::decode(
            &SignalRequest {
                message: Some(leave()),
            }
            .encode_to_vec()[..],
        )
        .unwrap()
        .message
        else {
            panic!("not a Leave");
        };
        assert_eq!(leave.action(), leave_request::Action::Disconnect);
    }

    #[test]
    fn candidates_go_out_and_come_in_as_json() {
        let local = Candidate::host("192.168.1.20:5000".parse().unwrap(), "udp").unwrap();
        let signal_request::Message::Trickle(out) = trickle(&local, SignalTarget::Subscriber)
        else {
            panic!("not a trickle");
        };
        assert_eq!(out.target(), SignalTarget::Subscriber);
        assert_eq!(candidate(&out).unwrap().addr(), local.addr());

        let server = TrickleRequest {
            candidate_init: r#"{"candidate":"candidate:1 1 udp 2130706431 203.0.113.9 7992 typ host","sdpMid":"","sdpMLineIndex":0,"usernameFragment":"x"}"#.to_owned(),
            target: SignalTarget::Publisher as i32,
            r#final: false,
        };
        assert_eq!(
            candidate(&server).unwrap().addr(),
            "203.0.113.9:7992".parse().unwrap()
        );
        let done = TrickleRequest {
            candidate_init: r#"{"candidate":""}"#.to_owned(),
            ..server
        };
        assert!(candidate(&done).is_none());
    }

    #[test]
    fn only_stun_servers_are_taken_from_the_join() {
        let join = JoinResponse {
            ice_servers: vec![IceServer {
                urls: vec![
                    "stun:stun.example:3478".to_owned(),
                    "turn:turn.example:3478?transport=udp".to_owned(),
                    "stun:stun2.example:19302?transport=udp".to_owned(),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            stun_servers(&join),
            ["stun.example:3478", "stun2.example:19302"]
        );
    }

    #[test]
    fn a_server_response_decodes() {
        let join = SignalResponse {
            message: Some(signal_response::Message::Join(JoinResponse {
                ping_interval: 5,
                ping_timeout: 15,
                subscriber_primary: true,
                ..Default::default()
            })),
        };
        let Some(signal_response::Message::Join(join)) =
            SignalResponse::decode(&join.encode_to_vec()[..])
                .unwrap()
                .message
        else {
            panic!("not a join");
        };
        assert_eq!(
            (
                join.ping_interval,
                join.ping_timeout,
                join.subscriber_primary
            ),
            (5, 15, true)
        );
    }
}
