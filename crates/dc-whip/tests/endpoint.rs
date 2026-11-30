//! The publisher against a WHIP endpoint in this process: a TCP listener that answers the offer with a str0m session
//! in ICE-lite mode, and the UDP socket that session talks on. What the publisher sends comes back out of the session
//! as frames, to be compared with what went in.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dc_whip::{Config, Event, Failure, Handle, Publisher, VideoFrame};
use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event as RtcEvent, Input, Output, Rtc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Mutex, mpsc, watch};

/// One HTTP request as the endpoint read it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    method: String,
    target: String,
    authorization: Option<String>,
    content_type: Option<String>,
    body: String,
}

/// What the endpoint was asked, and what reached it.
#[derive(Default)]
struct Seen {
    requests: Vec<Request>,
    /// The pictures as they came out of the WebRTC session: whether each is a keyframe, and its bytes (which carry
    /// the index the source gave it).
    video: Vec<(bool, Arc<[u8]>)>,
    audio: Vec<Box<[u8]>>,
}

/// What the endpoint does with an offer.
#[derive(Clone, Copy)]
enum Offer {
    /// Answers it and runs the session.
    Accept,
    /// Answers it, then drops the session's socket: nothing will ever answer the publisher's checks.
    Silence,
    /// Answers with this.
    Refuse { status: u16, reason: &'static str },
}

/// A WHIP endpoint on `127.0.0.1`: `POST <url>` with the offer, `DELETE <url>/<session>` to end one.
struct Endpoint {
    url: String,
    seen: Arc<Mutex<Seen>>,
    offer: Mutex<Offer>,
    /// One switch per open session, by the number in its address.
    sessions: Mutex<Vec<watch::Sender<bool>>>,
}

impl Endpoint {
    async fn start() -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/whip", listener.local_addr().unwrap());
        let endpoint = Arc::new(Self {
            url,
            seen: Arc::default(),
            offer: Mutex::new(Offer::Accept),
            sessions: Mutex::new(Vec::new()),
        });
        tokio::spawn(serve(listener, endpoint.clone()));
        endpoint
    }

    /// Answers the offer with a session on a socket of its own.
    async fn open(&self, request: &Request) -> String {
        let offer = SdpOffer::from_sdp_string(&request.body).expect("the offer is SDP");
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut rtc = Rtc::builder()
            .set_ice_lite(true)
            .clear_codecs()
            .enable_opus(true, false)
            .enable_h264(true)
            .build(Instant::now());
        rtc.add_local_candidate(Candidate::host(socket.local_addr().unwrap(), "udp").unwrap());
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .expect("the offer is taken");
        let (stop, stopped) = watch::channel(false);
        let id = {
            let mut sessions = self.sessions.lock().await;
            let id = sessions.len();
            sessions.push(stop);
            id
        };
        match *self.offer.lock().await {
            Offer::Accept => {
                tokio::spawn(receive(rtc, socket, self.seen.clone(), stopped));
            }
            // The engine and its socket end here: an endpoint that answered and went away.
            Offer::Silence => drop((rtc, socket, stopped)),
            Offer::Refuse { .. } => {
                unreachable!("a refusal is answered before any session is made")
            }
        };
        response(
            201,
            "Created",
            &[
                ("Location", format!("/whip/{id}")),
                ("Content-Type", "application/sdp".to_owned()),
            ],
            &answer.to_sdp_string(),
        )
    }

    async fn close(&self, id: usize) -> String {
        match self.sessions.lock().await.get(id) {
            Some(stop) => {
                stop.send_replace(true);
                response(200, "OK", &[], "")
            }
            None => response(404, "Not Found", &[], "session not found"),
        }
    }
}

async fn serve(listener: TcpListener, endpoint: Arc<Endpoint>) {
    while let Ok((mut stream, _)) = listener.accept().await {
        let Some(request) = read_request(&mut stream).await else {
            continue;
        };
        endpoint.seen.lock().await.requests.push(request.clone());
        // Read into a local: a guard in the scrutinee would live across `open`, which takes the lock again.
        let offer = *endpoint.offer.lock().await;
        let answer = match (request.method.as_str(), request.target.as_str()) {
            ("POST", "/whip") => match offer {
                Offer::Refuse { status, reason } => response(status, "Refused", &[], reason),
                Offer::Accept | Offer::Silence => endpoint.open(&request).await,
            },
            ("DELETE", target) => {
                match target.strip_prefix("/whip/").and_then(|id| id.parse().ok()) {
                    Some(id) => endpoint.close(id).await,
                    None => response(404, "Not Found", &[], "no such session"),
                }
            }
            _ => response(404, "Not Found", &[], "no such resource"),
        };
        let _ = stream.write_all(answer.as_bytes()).await;
    }
}

/// One session's receive side, in the shape of str0m's own examples: everything the engine has to say is taken
/// before the next input, and the frames that come out are written down.
async fn receive(
    mut rtc: Rtc,
    socket: UdpSocket,
    seen: Arc<Mutex<Seen>>,
    mut stopped: watch::Receiver<bool>,
) {
    let local = socket.local_addr().unwrap();
    let mut buffer = vec![0u8; 2000];
    loop {
        let wake = loop {
            match rtc.poll_output().expect("the endpoint's engine") {
                Output::Timeout(wake) => break wake,
                Output::Transmit(transmit) => {
                    let _ = socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await;
                }
                Output::Event(RtcEvent::MediaData(data)) => {
                    let mut seen = seen.lock().await;
                    if data.params.spec().codec == Codec::Opus {
                        seen.audio.push(data.data.to_vec().into_boxed_slice());
                    } else {
                        seen.video.push((data.is_keyframe(), data.data));
                    }
                }
                Output::Event(_) => {}
            }
        };
        tokio::select! {
            _ = stopped.changed() => return,
            received = socket.recv_from(&mut buffer) => {
                let (length, source) = received.expect("the endpoint's socket");
                rtc.handle_input(Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents: (&buffer[..length]).try_into().unwrap(),
                    },
                ))
                .expect("a datagram");
            }
            _ = tokio::time::sleep_until(wake.into()) => {
                rtc.handle_input(Input::Timeout(Instant::now())).expect("a timeout");
            }
        }
    }
}

fn response(status: u16, reason: &str, headers: &[(&str, String)], body: &str) -> String {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    head
}

/// One request: the head, then as many bytes of body as it announces.
async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    let lines: Vec<&str> = head.lines().collect();
    let header = |name: &str| {
        lines.iter().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let body_length: usize = header("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    while bytes.len() < head_end + body_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let mut first = lines.first()?.split_whitespace();
    Some(Request {
        method: first.next()?.to_owned(),
        target: first.next()?.to_owned(),
        authorization: header("authorization"),
        content_type: header("content-type"),
        body: String::from_utf8_lossy(&bytes[head_end..]).into_owned(),
    })
}

/// A source of pictures that carry their own index, 30 a second, and of silence.
#[derive(Default)]
struct Source {
    index: u32,
    ticks: u32,
}

/// 90 kHz ticks in a picture at 30 a second.
const PICTURE: u32 = 3_000;
/// A keyframe every this many pictures.
const EVERY: u32 = 10;
/// One Opus packet of silence.
const SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

impl Source {
    /// The next picture: an SPS and a PPS before an IDR, then one coded slice that ends with the index, larger than a
    /// datagram so it travels in fragments.
    fn picture(&mut self, keyframe: bool) -> VideoFrame {
        let mut data = Vec::new();
        if keyframe {
            data.extend(unit(0x67, &[0x42, 0x00, 0x1F, 0xD9]));
            data.extend(unit(0x68, &[0xCE, 0x38, 0x80]));
        }
        // The slice never holds a start code, as a real one never does (encoders escape it): the fill is never 0, and
        // the index rides in the low seven bits of the last four bytes, with the eighth set.
        let mut slice = vec![(self.index % 251) as u8 + 1; 2_500];
        slice.extend(self.index.to_be_bytes().map(|byte| byte & 0x7F | 0x80));
        data.extend(unit(if keyframe { 0x65 } else { 0x41 }, &slice));
        let frame = VideoFrame {
            data,
            keyframe,
            timestamp: self.ticks,
        };
        self.index += 1;
        self.ticks = self.ticks.wrapping_add(PICTURE);
        frame
    }

    fn keyframe(&self) -> bool {
        self.index.is_multiple_of(EVERY)
    }

    fn silence(&self) -> Box<[u8]> {
        SILENCE.to_vec().into_boxed_slice()
    }
}

/// One NAL unit with a four byte start code.
fn unit(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut nalu = vec![0, 0, 0, 1, kind];
    nalu.extend_from_slice(payload);
    nalu
}

/// The index a picture carries: the low seven bits of its last four bytes.
fn index_of(data: &[u8]) -> Option<u32> {
    let at = data.len().checked_sub(4)?;
    let bytes: [u8; 4] = data[at..].try_into().ok()?;
    Some(u32::from_be_bytes(bytes.map(|byte| byte & 0x7F)))
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn start(config: Config) -> (Arc<Handle>, mpsc::UnboundedReceiver<Event>) {
    if std::env::var_os("DC_WHIP_LOG").is_some() {
        // What the publisher and str0m did, and where a session stopped.
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_test_writer()
            .try_init();
    }
    let (events, received) = mpsc::unbounded_channel();
    (
        Publisher::start(tokio::runtime::Handle::current(), config, events),
        received,
    )
}

/// The next event. A session that says nothing is a hang, not a pass.
async fn next(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(20), events.recv())
        .await
        .expect("an event")
        .expect("the publisher is still talking")
}

/// Whether nothing more is said: a closed channel (the publisher has ended) is silence too.
async fn silent(events: &mut mpsc::UnboundedReceiver<Event>) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_millis(400), events.recv()).await,
        Err(_) | Ok(None)
    )
}

/// Waits until the endpoint has been sent `count` requests.
async fn requests(endpoint: &Endpoint, count: usize) {
    let by = Instant::now() + Duration::from_secs(10);
    while endpoint.seen.lock().await.requests.len() < count {
        assert!(
            Instant::now() < by,
            "the endpoint was not sent {count} requests"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The pictures that reached the endpoint, as (index, keyframe).
fn pictures(seen: &Seen) -> Vec<(u32, bool)> {
    seen.video
        .iter()
        .map(|(keyframe, data)| {
            (
                index_of(data).expect("a picture carries its index"),
                *keyframe,
            )
        })
        .collect()
}

#[tokio::test]
async fn pictures_and_sound_arrive_whole_and_the_session_is_released() {
    let endpoint = Endpoint::start().await;
    let (handle, mut events) =
        start(Config::new(&endpoint.url, "room", client()).paced_from(2_500_000));

    let Event::Connected { location } = next(&mut events).await else {
        panic!("the session did not connect");
    };
    assert_eq!(location, format!("{}/0", endpoint.url));
    // A session that just came up opens on a keyframe: the encoder is asked for one at once, and once.
    assert!(handle.take_keyframe_request());
    assert!(!handle.take_keyframe_request());

    // Two and a half seconds of a source, at the pace of a capture.
    let mut source = Source::default();
    let mut sent: Vec<VideoFrame> = Vec::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(2_500) {
        tokio::time::sleep(Duration::from_millis(33)).await;
        let frame = source.picture(source.keyframe());
        if handle.video(frame.clone()) {
            sent.push(frame);
        }
        assert!(handle.audio(source.silence()));
    }

    handle.stop().await;
    assert_eq!(next(&mut events).await, Event::Ended { released: true });
    assert!(silent(&mut events).await, "a session tells its end once");

    let seen = endpoint.seen.lock().await;
    // The two calls, with the bearer on both.
    assert_eq!(seen.requests.len(), 2, "{:?}", seen.requests);
    let (post, delete) = (&seen.requests[0], &seen.requests[1]);
    assert_eq!(
        (post.method.as_str(), post.target.as_str()),
        ("POST", "/whip")
    );
    assert_eq!(post.authorization.as_deref(), Some("Bearer room"));
    assert_eq!(post.content_type.as_deref(), Some("application/sdp"));
    assert!(post.body.starts_with("v=0\r\n"), "{}", post.body);
    assert!(post.body.contains("a=sendonly"));
    assert_eq!(
        (delete.method.as_str(), delete.target.as_str()),
        ("DELETE", "/whip/0")
    );
    assert_eq!(delete.authorization.as_deref(), Some("Bearer room"));

    // The pictures: most of what was sent, the first one a keyframe, and each one whole and the one it says it is,
    // in order.
    assert!(
        seen.video.len() >= sent.len() / 2,
        "{} of {} pictures arrived",
        seen.video.len(),
        sent.len()
    );
    assert!(seen.video[0].0, "the chain opens on a keyframe");
    let mut previous = None;
    for (keyframe, data) in &seen.video {
        let index = index_of(data).expect("a picture carries its index");
        let frame = &sent[index as usize];
        assert_eq!(frame.keyframe, *keyframe, "picture {index}");
        assert_eq!(
            &frame.data[..],
            &data[..],
            "picture {index} came back as it went"
        );
        assert!(
            previous.is_none_or(|previous| previous < index),
            "picture {index} is out of order"
        );
        previous = Some(index);
    }
    // The sound: about one silence packet a picture, the same bytes.
    assert!(
        seen.audio.len() >= sent.len() / 3,
        "{} sound packets",
        seen.audio.len()
    );
    assert!(seen.audio.iter().all(|packet| packet.as_ref() == SILENCE));
}

#[tokio::test]
async fn a_video_only_session_has_no_audio_line() {
    let endpoint = Endpoint::start().await;
    let (handle, mut events) = start(Config::new(&endpoint.url, "room", client()).without_audio());
    assert!(matches!(next(&mut events).await, Event::Connected { .. }));

    let mut source = Source::default();
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(900) {
        tokio::time::sleep(Duration::from_millis(33)).await;
        let _ = handle.video(source.picture(source.keyframe()));
        // Without an audio line there is nothing to carry a packet: it is not refused either.
        assert!(handle.audio(source.silence()));
    }
    handle.stop().await;
    assert_eq!(next(&mut events).await, Event::Ended { released: true });

    let seen = endpoint.seen.lock().await;
    let post = &seen.requests[0];
    assert!(
        post.body.contains("m=video") && !post.body.contains("m=audio"),
        "{}",
        post.body
    );
    assert!(seen.video.len() >= 10, "{} pictures", seen.video.len());
    assert!(seen.audio.is_empty());
}

#[tokio::test]
async fn a_refused_offer_is_told_and_nothing_is_released() {
    let endpoint = Endpoint::start().await;
    *endpoint.offer.lock().await = Offer::Refuse {
        status: 400,
        reason: "session already has a host (active)",
    };
    let (_handle, mut events) = start(Config::new(&endpoint.url, "room", client()));
    assert_eq!(
        next(&mut events).await,
        Event::Refused {
            status: 400,
            reason: "session already has a host (active)".to_owned(),
        }
    );
    // No session was opened, so there is nothing to release; the end is still told, as it always is.
    assert_eq!(next(&mut events).await, Event::Ended { released: false });
    assert!(silent(&mut events).await, "a session tells its end once");
    assert_eq!(
        endpoint.seen.lock().await.requests.len(),
        1,
        "the offer alone"
    );
}

#[tokio::test]
async fn an_endpoint_that_cannot_be_reached_is_a_failure_before_any_session() {
    // A port nothing listens on: one that has just stopped listening.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let (_handle, mut events) = start(Config::new(
        format!("http://127.0.0.1:{port}/whip"),
        "room",
        client(),
    ));
    assert!(matches!(
        next(&mut events).await,
        Event::Failed(Failure::Endpoint(_))
    ));
    assert_eq!(next(&mut events).await, Event::Ended { released: false });
    assert!(silent(&mut events).await);
}

#[tokio::test]
async fn a_dropped_handle_ends_the_session() {
    let endpoint = Endpoint::start().await;
    let (handle, mut events) = start(Config::new(&endpoint.url, "room", client()));
    assert!(matches!(next(&mut events).await, Event::Connected { .. }));
    drop(handle);

    requests(&endpoint, 2).await;
    let seen = endpoint.seen.lock().await;
    let delete = &seen.requests[1];
    assert_eq!(
        (delete.method.as_str(), delete.target.as_str()),
        ("DELETE", "/whip/0")
    );
}

#[tokio::test]
async fn a_dropped_picture_holds_the_rest_until_a_keyframe() {
    let endpoint = Endpoint::start().await;
    let (handle, mut events) = start(Config::new(&endpoint.url, "room", client()));
    assert!(matches!(next(&mut events).await, Event::Connected { .. }));

    // A burst that outruns the publisher's queue. Nothing yields between the pictures, so the first two are taken and
    // the three after them are dropped: the chain is broken behind picture 1.
    let mut source = Source::default();
    let taken: Vec<bool> = (0..5)
        .map(|picture| handle.video(source.picture(picture == 0)))
        .collect();
    assert_eq!(taken, [true, true, false, false, false]);
    // The session's own request for its first keyframe.
    assert!(handle.take_keyframe_request());
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The next picture tells the publisher the chain broke: it holds that picture and the ones after it, and asks
    // the encoder for a keyframe.
    assert!(handle.video(source.picture(false)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        handle.take_keyframe_request(),
        "the encoder is asked to repair the chain"
    );
    assert!(handle.video(source.picture(false)));
    assert!(handle.video(source.picture(true)));
    tokio::time::sleep(Duration::from_millis(500)).await;
    handle.stop().await;
    assert_eq!(next(&mut events).await, Event::Ended { released: true });

    // Only what a viewer can decode made it to the endpoint: the pictures before the break, then the keyframe.
    assert_eq!(
        pictures(&*endpoint.seen.lock().await),
        [(0, true), (1, false), (7, true)]
    );
}

#[tokio::test]
async fn an_endpoint_that_never_connects_times_out_and_the_session_is_released() {
    let endpoint = Endpoint::start().await;
    *endpoint.offer.lock().await = Offer::Silence;
    let (_handle, mut events) = start(
        Config::new(&endpoint.url, "room", client()).connecting_within(Duration::from_secs(2)),
    );
    assert_eq!(
        next(&mut events).await,
        Event::Failed(Failure::ConnectTimeout)
    );
    // The endpoint did open a session: it is told the session is over.
    assert_eq!(next(&mut events).await, Event::Ended { released: true });
    assert!(silent(&mut events).await);
}
