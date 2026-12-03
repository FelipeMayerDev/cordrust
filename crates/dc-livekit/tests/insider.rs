//! A live on FockyTV's insider server and a viewer of it, both from this process:
//!
//!   cargo test --release -p dc-livekit --test insider -- --ignored --nocapture
//!
//! The publisher sends a moving test pattern (gravecord's software encoder) and Opus silence; the viewer has to get
//! both back, a second publisher on the same room has to be refused, and once both leave the room has to be gone from
//! the server's status. The metadata has to show as the live's quality on the way. `DC_LIVEKIT_LOG=1` prints what the
//! sessions and str0m did.

use std::time::{Duration, Instant};

use dc_livekit::{
    Event, PublishConfig, Publisher, SubEvent, SubscribeConfig, Subscriber, VideoFrame,
};
use openh264::OpenH264API;
use openh264::encoder::{Encoder, EncoderConfig, FrameType};
use openh264::formats::YUVSlices;
use tokio::sync::mpsc;

const BASE: &str = "https://fockytv-insider.felipemayer.com.br";
const ROOM: &str = "gravecord-lk-test";
const WIDTH: usize = 640;
const HEIGHT: usize = 360;
const FPS: u32 = 30;
/// One Opus packet of silence: 20 ms.
const SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

fn config() -> PublishConfig {
    PublishConfig {
        base_url: BASE.to_owned(),
        room: ROOM.to_owned(),
        audio: true,
        video_source: dc_livekit::VideoSource::Screen,
        width: WIDTH as u32,
        height: HEIGHT as u32,
        max_bitrate: 1_500_000,
        metadata: Some(r#"{"resolution":360,"fps":30}"#.to_owned()),
        client: reqwest::Client::new(),
    }
}

async fn live_rooms(client: &reqwest::Client) -> String {
    client
        .get(format!("{BASE}/api/status"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

async fn next<T: std::fmt::Debug>(events: &mut mpsc::UnboundedReceiver<T>, within: Duration) -> T {
    tokio::time::timeout(within, events.recv())
        .await
        .expect("an event in time")
        .expect("the session is still there")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the FockyTV insider server"]
async fn a_live_reaches_a_viewer_and_ends() {
    if std::env::var_os("DC_LIVEKIT_LOG").is_some() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
            .with_test_writer()
            .try_init();
    }
    let client = reqwest::Client::new();
    assert!(
        !live_rooms(&client).await.contains(ROOM),
        "a live is already in the test room"
    );

    let (events, mut published) = mpsc::unbounded_channel();
    let live = Publisher::start(tokio::runtime::Handle::current(), config(), events);
    let feeding = live.clone();
    let feeder = tokio::spawn(async move {
        let mut encoder =
            Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new())
                .expect("the software encoder starts");
        let started = Instant::now();
        let mut picture = 0_u32;
        let mut packets = 0_u32;
        loop {
            tokio::time::sleep(Duration::from_secs(1) / FPS).await;
            if feeding.take_keyframe_request() {
                encoder.force_intra_frame();
            }
            let (y, u, v) = pattern(picture);
            let source = YUVSlices::new(
                (&y[..], &u[..], &v[..]),
                (WIDTH, HEIGHT),
                (WIDTH, WIDTH / 2, WIDTH / 2),
            );
            let encoded = encoder
                .encode(&source)
                .expect("the encoder takes the picture");
            let kind = encoded.frame_type();
            if !matches!(kind, FrameType::Skip | FrameType::Invalid) {
                let _ = feeding.video(VideoFrame {
                    data: encoded.to_vec(),
                    keyframe: matches!(kind, FrameType::IDR | FrameType::I),
                    timestamp: picture.wrapping_mul(90_000 / FPS),
                });
            }
            picture += 1;
            while u128::from(packets) * 20 < started.elapsed().as_millis() {
                feeding.opus(&SILENCE, Duration::from_millis(20));
                packets += 1;
            }
            if std::sync::Arc::strong_count(&feeding) == 1 {
                return;
            }
        }
    });
    assert_eq!(
        next(&mut published, Duration::from_secs(30)).await,
        Event::Connected
    );
    println!("publisher connected");

    // The metadata set at the join, then a new one, reach the live's quality badge.
    let mut expected = r#""quality":{"resolution":360,"fps":30}"#;
    let by = Instant::now() + Duration::from_secs(10);
    loop {
        let status = live_rooms(&client).await;
        if status.contains(expected) {
            println!("status shows {expected}");
            if expected.contains("720") {
                break;
            }
            live.set_metadata(r#"{"resolution":720,"fps":60,"style":"rainbow"}"#.to_owned());
            expected = r#""quality":{"resolution":720,"fps":60,"style":"rainbow"}"#;
        }
        assert!(
            Instant::now() < by,
            "the status never showed {expected}: {status}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    // The room is live now: a second publisher is turned away.
    let (events, mut second) = mpsc::unbounded_channel();
    let _second = Publisher::start(tokio::runtime::Handle::current(), config(), events);
    match next(&mut second, Duration::from_secs(15)).await {
        Event::Refused { status, reason } => {
            println!("second publisher refused: {status} {reason}");
            assert_eq!(status, 409);
        }
        other => panic!("the second publisher was not refused: {other:?}"),
    }

    let (events, mut watched) = mpsc::unbounded_channel();
    let viewer = Subscriber::start(
        tokio::runtime::Handle::current(),
        SubscribeConfig {
            base_url: BASE.to_owned(),
            room: ROOM.to_owned(),
            viewer: Some("gravecordtest".to_owned()),
            client: client.clone(),
        },
        events,
    );
    let (mut pictures, mut keyframes, mut sounds, mut tracks) = (0, 0, 0, Vec::new());
    let by = Instant::now() + Duration::from_secs(30);
    while (pictures < 30 || keyframes == 0 || sounds < 25) && Instant::now() < by {
        match next(&mut watched, by - Instant::now()).await {
            SubEvent::Connected => println!("viewer connected"),
            SubEvent::Viewers { .. } => {}
            SubEvent::Track {
                participant,
                sid,
                kind,
                size,
            } => {
                println!("track {sid} ({kind:?}, {size:?}) of {participant}");
                tracks.push((participant, kind));
            }
            SubEvent::Video {
                codec,
                data,
                keyframe,
                ..
            } => {
                assert_eq!(codec, dc_livekit::VideoCodec::H264);
                assert!(
                    data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]),
                    "Annex B"
                );
                pictures += 1;
                keyframes += usize::from(keyframe);
            }
            SubEvent::Audio { opus, .. } => {
                assert!(!opus.is_empty());
                sounds += 1;
            }
            other => panic!("the viewer got {other:?}"),
        }
        // The publisher sees keyframe requests and viewer changes while media flows.
        while let Ok(event) = published.try_recv() {
            assert!(
                matches!(event, Event::KeyframeRequested | Event::Viewers { .. }),
                "the publisher got {event:?}"
            );
        }
    }
    println!("viewer got {pictures} pictures ({keyframes} keyframes) and {sounds} Opus packets");
    assert!(pictures >= 30 && keyframes > 0, "video reached the viewer");
    assert!(sounds >= 25, "sound reached the viewer");
    assert!(
        tracks
            .iter()
            .all(|(participant, _)| participant == dc_livekit::PUBLISHER_IDENTITY)
    );
    viewer.request_keyframe();

    live.stop().await;
    drop(live);
    feeder.await.unwrap();
    while let Ok(event) = published.try_recv() {
        if event == Event::Ended {
            break;
        }
        assert!(
            matches!(event, Event::KeyframeRequested | Event::Viewers { .. }),
            "the publisher got {event:?}"
        );
    }
    // The viewer hears that the live is over.
    let by = Instant::now() + Duration::from_secs(10);
    loop {
        match next(&mut watched, by - Instant::now()).await {
            SubEvent::PublisherLeft => break,
            SubEvent::Video { .. }
            | SubEvent::Audio { .. }
            | SubEvent::Track { .. }
            | SubEvent::Viewers { .. } => {}
            other => panic!("the viewer got {other:?} before the publisher left"),
        }
    }
    println!("viewer told the publisher left");
    viewer.stop().await;

    let by = Instant::now() + Duration::from_secs(10);
    while live_rooms(&client).await.contains(ROOM) {
        assert!(
            Instant::now() < by,
            "the room is still live 10 s after the publisher left"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("the room is gone from the status");
}

/// A gray field with a square that moves across it.
fn pattern(picture: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (mut y, u, v) = (
        vec![40_u8; WIDTH * HEIGHT],
        vec![128_u8; WIDTH * HEIGHT / 4],
        vec![128_u8; WIDTH * HEIGHT / 4],
    );
    let side = 120;
    let left = (picture as usize * 4) % (WIDTH - side);
    for row in (HEIGHT - side) / 2..(HEIGHT + side) / 2 {
        y[left + row * WIDTH..left + side + row * WIDTH].fill(200);
    }
    (y, u, v)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a FockyTV API and LiveKit server"]
async fn two_controllers_exchange_data_in_a_fockytv_room() {
    use dc_livekit::{ControlConfig, ControlEvent, ControlSession, start_control};
    use dc_shared_controller::{
        CallBinding, Gamepad, GuestMessage, HostGrant, Outcome, Peer, VirtualGamepad,
        pairing::{Pending, Transcript},
        protocol::Message,
    };
    use std::sync::{Arc, Mutex};
    use uuid::Uuid;

    struct Output(Arc<Mutex<Vec<Gamepad>>>);
    impl VirtualGamepad for Output {
        type Error = std::convert::Infallible;
        fn submit(&mut self, report: Gamepad) -> Result<(), Self::Error> {
            self.0.lock().unwrap().push(report);
            Ok(())
        }
    }

    fn send(session: &ControlSession, target: &str, message: Message) {
        session
            .send(
                vec![target.to_owned()],
                serde_json::to_vec(&message).unwrap(),
            )
            .unwrap();
    }

    async fn connected(events: &mut mpsc::UnboundedReceiver<ControlEvent>) -> String {
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                match events.recv().await.expect("controller events") {
                    ControlEvent::Connected { identity } => return identity,
                    ControlEvent::Ended(result) => panic!("controller ended: {result:?}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("controller connected")
    }

    async fn delivered(events: &mut mpsc::UnboundedReceiver<ControlEvent>) -> (String, Message) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await.expect("controller events") {
                    ControlEvent::Message { from, payload } => {
                        return (from, serde_json::from_slice(&payload).unwrap());
                    }
                    ControlEvent::Ended(result) => panic!("controller ended: {result:?}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("directed data was delivered")
    }

    let base = std::env::var("FOCKYTV_CONTROLLER_TEST_ORIGIN")
        .unwrap_or_else(|_| "http://127.0.0.1:19783".to_owned());
    let room = format!("ptc-test-{}", &Uuid::new_v4().simple().to_string()[..12]);
    let client = reqwest::Client::new();
    let (published, mut events) = mpsc::unbounded_channel();
    let live = Publisher::start(
        tokio::runtime::Handle::current(),
        PublishConfig {
            base_url: base.clone(),
            room: room.clone(),
            client: client.clone(),
            ..config()
        },
        published,
    );
    assert_eq!(
        next(&mut events, Duration::from_secs(25)).await,
        Event::Connected
    );
    let feeder = tokio::spawn({
        let live = live.clone();
        async move {
            loop {
                live.opus(&SILENCE, Duration::from_millis(20));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    });
    let (host, mut host_events) = start_control(ControlConfig {
        client: client.clone(),
        base_url: base.clone(),
        room: room.clone(),
        viewer: Some("100".into()),
    });
    let host_id = connected(&mut host_events).await;
    let (guest, mut guest_events) = start_control(ControlConfig {
        client,
        base_url: base,
        room: room.clone(),
        viewer: Some("200".into()),
    });
    let guest_id = connected(&mut guest_events).await;
    assert_ne!(host_id, guest_id);
    let host_nonce = Uuid::new_v4();
    let guest_nonce = Uuid::new_v4();
    let binding = CallBinding {
        channel: 10,
        host_voice_session: "host-session".into(),
        guest_voice_session: "guest-session".into(),
        publication: Uuid::new_v4(),
    };
    send(
        &host,
        &guest_id,
        Message::Offer {
            host_account: 100,
            guest_account: 200,
            binding: binding.clone(),
            host_nonce,
        },
    );
    let (from, offer) = delivered(&mut guest_events).await;
    assert_eq!(from, host_id);
    assert!(
        matches!(offer, Message::Offer { host_account: 100, guest_account: 200, binding: received, host_nonce: nonce }
        if received == binding && nonce == host_nonce)
    );

    send(
        &guest,
        &host_id,
        Message::Answer {
            host_nonce,
            guest_nonce,
        },
    );
    let (from, answer) = delivered(&mut host_events).await;
    assert_eq!(from, guest_id);
    assert!(
        matches!(answer, Message::Answer { host_nonce: host, guest_nonce: guest }
        if host == host_nonce && guest == guest_nonce)
    );

    let transcript = Transcript {
        room,
        host_identity: host_id.clone(),
        guest_identity: guest_id.clone(),
        host_nonce,
        guest_nonce,
        binding: binding.clone(),
    };
    let mut host_pairing = Pending::new(transcript.clone(), &host_id, Instant::now()).unwrap();
    let mut guest_pairing = Pending::new(transcript.clone(), &guest_id, Instant::now()).unwrap();
    assert_eq!(host_pairing.code(), guest_pairing.code());
    for (pair, receiver, transport, target) in [
        (&mut host_pairing, &mut guest_events, &host, &guest_id),
        (&mut guest_pairing, &mut host_events, &guest, &host_id),
    ] {
        assert!(pair.confirm_local(&transcript, Instant::now()));
        send(
            transport,
            target,
            Message::Confirm {
                host_nonce,
                guest_nonce,
            },
        );
        let (sender, confirm) = delivered(receiver).await;
        assert_ne!(&sender, target);
        assert!(
            matches!(confirm, Message::Confirm { host_nonce: host, guest_nonce: guest }
            if host == host_nonce && guest == guest_nonce)
        );
        if target == &guest_id {
            assert_eq!(sender, host_id);
        } else {
            assert_eq!(sender, guest_id);
        }
    }
    assert!(host_pairing.confirm_remote(&guest_id, &transcript, Instant::now()));
    assert!(guest_pairing.confirm_remote(&host_id, &transcript, Instant::now()));
    let verified = host_pairing.finish(&transcript, Instant::now()).unwrap();
    let mut grant = HostGrant::offer_verified(verified, 200, &binding, Instant::now()).unwrap();
    let invite = grant.invitation();
    send(
        &host,
        &guest_id,
        Message::Invite {
            host_nonce,
            guest_nonce,
            invite,
        },
    );
    let (from, invitation) = delivered(&mut guest_events).await;
    assert_eq!(from, host_id);
    assert!(matches!(invitation, Message::Invite { invite: received, .. } if received == invite));
    assert!(guest_pairing.finish(&transcript, Instant::now()).is_some());

    let reports = Arc::new(Mutex::new(Vec::new()));
    let held = Gamepad {
        buttons: 0x1000,
        ..Default::default()
    };
    for (message, expected) in [
        (GuestMessage::Accept { invite }, Outcome::Accepted),
        (
            GuestMessage::State {
                invite,
                sequence: 1,
                gamepad: held,
            },
            Outcome::Applied,
        ),
        (GuestMessage::Revoke { invite }, Outcome::Ended),
    ] {
        send(&guest, &host_id, Message::Guest { message });
        let (from, message) = delivered(&mut host_events).await;
        assert_eq!(from, guest_id);
        let Message::Guest { message } = message else {
            panic!("expected a guest packet")
        };
        let connection = Uuid::parse_str(from.strip_prefix("controller-").unwrap()).unwrap();
        assert_eq!(
            grant
                .receive(
                    Instant::now(),
                    Some(&binding),
                    Peer {
                        account: 200,
                        connection
                    },
                    message,
                    || Ok(Output(reports.clone())),
                )
                .unwrap(),
            expected
        );
        if expected == Outcome::Accepted {
            send(
                &host,
                &guest_id,
                Message::Active {
                    host_nonce,
                    guest_nonce,
                    invite,
                },
            );
            let (from, active) = delivered(&mut guest_events).await;
            assert_eq!(from, host_id);
            assert!(
                matches!(active, Message::Active { invite: received, .. } if received == invite)
            );
        }
    }
    assert_eq!(
        *reports.lock().unwrap(),
        [Gamepad::default(), held, Gamepad::default()]
    );
    drop(guest);
    drop(host);
    feeder.abort();
    live.stop().await;
}
