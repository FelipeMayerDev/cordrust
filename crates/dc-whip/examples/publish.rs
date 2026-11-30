//! The publisher as it is, without the client: a moving test pattern goes to a WHIP endpoint for a while.
//!
//!   cargo run --release -p dc-whip --example publish -- <endpoint> <key> [<seconds>]
//!
//! Against FockyTV's own server, for example, where that server shows its lives:
//!
//!   cargo run --release -p dc-whip --example publish -- https://fockytv.example/api/livekit/whip alice 20
//!
//! It prints what the client's plugin is told of a live: `Connected` once the media can go out, then how the session
//! ended. The pattern is encoded by the same software encoder gravecord falls back to, so what arrives is a real
//! H.264 stream; the sound is silence.

use std::time::{Duration, Instant};

use dc_whip::{Config, Publisher, VideoFrame};
use openh264::OpenH264API;
use openh264::encoder::{Encoder, EncoderConfig, FrameType, RateControlMode};
use openh264::formats::YUVSlices;
use tokio::sync::mpsc;

/// The picture's size and pace: 720p30, a share's standard quality.
const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
const FPS: u32 = 30;
/// 90 kHz ticks in a picture.
const PICTURE: u32 = 90_000 / FPS;
/// The square's side.
const SQUARE: usize = 240;
/// One Opus packet of silence: 20 ms.
const SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (endpoint, key, seconds) = match args.as_slice() {
        [endpoint, key] => (endpoint, key, 15_u64),
        [endpoint, key, seconds] => (endpoint, key, seconds.parse().expect("seconds, a number")),
        _ => {
            eprintln!("usage: publish <endpoint> <key> [<seconds>]");
            std::process::exit(2);
        }
    };
    let settings = EncoderConfig::new()
        .rate_control_mode(RateControlMode::Bitrate)
        // The test pattern needs little thought, and the encoder may have no assembly here.
        .complexity(openh264::encoder::Complexity::Low)
        .num_threads(4)
        .max_frame_rate(openh264::encoder::FrameRate::from_hz(FPS as f32))
        .bitrate(openh264::encoder::BitRate::from_bps(2_500_000));
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), settings)
        .expect("the software encoder starts");

    let (events, mut received) = mpsc::unbounded_channel();
    let handle = Publisher::start(
        tokio::runtime::Handle::current(),
        Config::new(endpoint, key, reqwest::Client::new()).paced_from(2_500_000),
        events,
    );
    let told = tokio::spawn(async move {
        while let Some(event) = received.recv().await {
            println!("{event:?}");
        }
    });

    // A picture every frame interval, from when the first is due; sound every 20 ms.
    let started = Instant::now();
    let (mut pictures, mut packets) = (0_u32, 0_u32);
    while started.elapsed() < Duration::from_secs(seconds) {
        tokio::time::sleep(Duration::from_secs(1) / FPS).await;
        // What the stream does when the publisher asks: the next picture is a keyframe.
        if handle.take_keyframe_request() {
            encoder.force_intra_frame();
        }
        let (y, u, v) = pattern(pictures);
        let source = YUVSlices::new(
            (&y[..], &u[..], &v[..]),
            (WIDTH, HEIGHT),
            (WIDTH, WIDTH / 2, WIDTH / 2),
        );
        let encoded = encoder
            .encode_at(
                &source,
                openh264::Timestamp::from_millis(u64::from(pictures) * 1000 / u64::from(FPS)),
            )
            .expect("the encoder takes the picture");
        let kind = encoded.frame_type();
        if matches!(kind, FrameType::Skip | FrameType::Invalid) {
            continue;
        }
        let mut data = Vec::new();
        encoded.write_vec(&mut data);
        let _ = handle.video(VideoFrame {
            data,
            keyframe: matches!(kind, FrameType::IDR | FrameType::I),
            timestamp: pictures.wrapping_mul(PICTURE),
        });
        pictures += 1;
        // 50 packets a second for 30 pictures a second.
        while packets * FPS < pictures * 50 {
            let _ = handle.audio(SILENCE.to_vec().into_boxed_slice());
            packets += 1;
        }
    }
    handle.stop().await;
    let _ = told.await;
    println!("{pictures} pictures and {packets} silence packets were given to the publisher");
}

/// A gray field with a colored square that bounces across it, so a viewer can tell the stream is moving.
fn pattern(picture: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (mut y, mut u, mut v) = (
        vec![40_u8; WIDTH * HEIGHT],
        vec![128_u8; WIDTH * HEIGHT / 4],
        vec![128_u8; WIDTH * HEIGHT / 4],
    );
    let span = (WIDTH - SQUARE) as u32;
    let step = picture % (2 * span);
    let left = if step < span { step } else { 2 * span - step } as usize;
    let top = (HEIGHT - SQUARE) / 2;
    for row in top..top + SQUARE {
        y[left + row * WIDTH..left + SQUARE + row * WIDTH].fill(200);
    }
    for row in top / 2..(top + SQUARE) / 2 {
        let at = left / 2 + row * (WIDTH / 2);
        u[at..at + SQUARE / 2].fill(90);
        v[at..at + SQUARE / 2].fill(240);
    }
    (y, u, v)
}
