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
            SubEvent::Video { codec, data, keyframe, .. } => {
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
            SubEvent::Video { .. } | SubEvent::Audio { .. } | SubEvent::Track { .. } | SubEvent::Viewers { .. } => {}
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
