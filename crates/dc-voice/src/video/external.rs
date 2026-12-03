//! A Go Live stream that arrives from outside Discord (a FockyTV live, from its LiveKit server), watched through the
//! same decoders, tile and stream audio slot as a Discord stream of the same owner, so the app's tile, per-stream
//! volume and mute work on it unchanged.
use super::{
    VideoHub, VideoSource,
    receive::{Decoders, Offer, PLI_INTERVAL},
};
use crate::stream_conn::ForgetAudio;
use dc_media::decode::Codec;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Instant,
};

/// Access units waiting for the decoders. Like the decoder's own queue, a full one drops the picture and asks for a
/// keyframe rather than make the caller wait.
const QUEUE: usize = 8;

struct Unit {
    codec: Codec,
    data: Vec<u8>,
    rtp_time: u32,
}

/// One watched stream of `owner` fed by its caller: H.264 access units or VP8 frames, and Opus packets, as they arrive. Dropping it
/// ends the stream as a Discord stream connection's end does: the decoder stops and the audio slot goes.
pub struct ExternalStream {
    /// Dropped first, so the decoders' thread and the decoder thread it started end before the audio goes.
    units: mpsc::SyncSender<Unit>,
    /// The decoders lost their reference or dropped a picture since the last access unit.
    lost: Arc<AtomicBool>,
    /// Pictures are refused until a keyframe: at the start and after a loss, as `Receivers::accept` refuses them.
    waiting: AtomicBool,
    /// When a keyframe was last asked for.
    asked: Mutex<Option<Instant>>,
    /// The ssrc the playout's stream mixer knows this audio by; a Discord stream's is the server's, so a random one
    /// does not collide.
    ssrc: u32,
    announced: AtomicBool,
    audio: Option<ForgetAudio>,
}

impl ExternalStream {
    /// Takes `owner`'s stream audio queue on `hub` (the call's playout, if one is attached now) and starts the thread
    /// the decoders live on. Starting a decoder blocks for up to 10 s, which that thread absorbs, so neither this nor
    /// [`ExternalStream::video`] blocks.
    pub fn new(hub: &VideoHub, owner: u64) -> Self {
        Self::with_source(hub, owner, false)
    }

    /// A camera feeds the user's camera tile and has no stream audio slot.
    pub fn camera(hub: &VideoHub, owner: u64) -> Self {
        Self::with_source(hub, owner, true)
    }

    fn with_source(hub: &VideoHub, owner: u64, camera: bool) -> Self {
        let (units, receive) = mpsc::sync_channel::<Unit>(QUEUE);
        let lost = Arc::new(AtomicBool::new(false));
        let flag = lost.clone();
        let decoder_hub = hub.clone();
        // A thread that cannot start leaves `units` closed: every picture is refused and asks for a keyframe.
        let _ = std::thread::Builder::new()
            .name("dc-voice-external".into())
            .spawn(move || {
                let source = if camera { |_| VideoSource::Camera } else { VideoSource::Stream };
                let mut decoders = Decoders::new(decoder_hub, source);
                while let Ok(unit) = receive.recv() {
                    // A publisher back with the other codec gets a decoder for it: the next offer starts one.
                    if unit.codec != decoders.codec {
                        decoders.remove(owner);
                        decoders.codec = unit.codec;
                    }
                    let now = tokio::time::Instant::now();
                    let dropped = decoders.offer(owner, unit.data, unit.rtp_time, now) == Offer::Dropped;
                    if dropped | !decoders.take_lost().is_empty() {
                        flag.store(true, Ordering::Release);
                    }
                }
            });
        Self {
            units,
            lost,
            waiting: AtomicBool::new(true),
            asked: Mutex::new(None),
            ssrc: rand::random(),
            announced: AtomicBool::new(false),
            audio: (!camera).then(|| ForgetAudio {
                hub: hub.clone(),
                playout: hub.playout(),
                owner,
                audio_queue: hub.begin_stream_audio(owner),
                // No stream telemetry is kept for it: the key matches none.
                stream_key: String::new(),
            }),
        }
    }

    /// One Annex-B access unit or whole VP8 frame, as `codec` says, with its 90 kHz RTP timestamp, which times its
    /// picture on the tile as a Discord stream's does. True when the caller should ask its sender for a keyframe, at
    /// most every 200 ms: the stream has not had one yet, or the decoder lost its reference (a codec change starts a
    /// new decoder, which wants one too).
    pub fn video(&self, codec: Codec, access_unit: &[u8], rtp_time: u32, keyframe: bool) -> bool {
        if self.lost.swap(false, Ordering::AcqRel) {
            self.waiting.store(true, Ordering::Release);
        }
        if keyframe {
            self.waiting.store(false, Ordering::Release);
        }
        if self.waiting.load(Ordering::Acquire) {
            return self.ask();
        }
        let unit = Unit {
            codec,
            data: access_unit.to_vec(),
            rtp_time,
        };
        if self.units.try_send(unit).is_err() {
            self.waiting.store(true, Ordering::Release);
            return self.ask();
        }
        false
    }

    fn ask(&self) -> bool {
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if asked.is_some_and(|at| now < at + PLI_INTERVAL) {
            return false;
        }
        *asked = Some(now);
        true
    }

    /// One Opus packet of the stream's sound (48 kHz stereo, 20 ms) with its RTP sequence and timestamp, into the
    /// call's playout at `owner`'s stream volume. Without a call's playout the sound is not heard.
    pub fn opus(&self, packet: &[u8], sequence: u16, rtp_time: u32) {
        let Some(audio) = &self.audio else {
            return;
        };
        let Some(playout) = &audio.playout else {
            return;
        };
        let owner = audio.owner;
        if !self.announced.swap(true, Ordering::AcqRel) {
            playout.announce_stream(owner, self.ssrc, audio.hub.stream_volume(owner));
        }
        playout.push_stream_packet(owner, self.ssrc, sequence, rtp_time, packet);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{playout::CallPlayout, video::RemoteFrame};
    use std::{
        sync::atomic::{AtomicU32, AtomicUsize},
        time::Duration,
    };

    #[test]
    fn pictures_reach_the_stream_tile_and_sound_the_stream_slot() {
        let hub = VideoHub::new();
        let pictures = Arc::new(AtomicUsize::new(0));
        let seen = pictures.clone();
        hub.set_sink(Some(Arc::new(move |frame: RemoteFrame| {
            assert_eq!((frame.user, frame.source), (7, VideoSource::Stream(7)));
            seen.fetch_add(1, Ordering::Relaxed);
        })));
        let playout = Arc::new(CallPlayout::new(Arc::new(AtomicU32::new(0))));
        let (mut reader, _) = playout.open_reader();
        hub.attach_playout(&playout);
        let stream = ExternalStream::new(&hub, 7);

        let mut generator = dc_media::synthetic::Generator::new(320, 240, 30, 500_000).unwrap();
        let frames: Vec<_> = (0..10).filter_map(|_| generator.next(false).unwrap()).collect();
        assert!(frames[0].keyframe && !frames[1].keyframe);
        assert!(stream.video(Codec::H264, &frames[1].data, frames[1].timestamp, false), "a delta first asks for a keyframe");
        assert!(!stream.video(Codec::H264, &frames[1].data, frames[1].timestamp, false), "not again within 200 ms");
        // At the stream's own pace: the first picture waits for its decoder to start, and a burst would overflow.
        for frame in &frames {
            assert!(!stream.video(Codec::H264, &frame.data, frame.timestamp, frame.keyframe));
            std::thread::sleep(Duration::from_millis(33));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while pictures.load(Ordering::Relaxed) < frames.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(pictures.load(Ordering::Relaxed), frames.len());

        let mut encoder =
            opus2::Encoder::new(48_000, opus2::Channels::Stereo, opus2::Application::Audio).unwrap();
        for k in 0..6u16 {
            let mut pcm = [0.0f32; 1920];
            for i in 0..960 {
                let s = ((usize::from(k) * 960 + i) as f32 * 0.05).sin() * 0.3;
                pcm[i * 2] = s;
                pcm[i * 2 + 1] = -s;
            }
            let mut out = [0u8; 1275];
            let n = encoder.encode_float(&pcm, &mut out).unwrap();
            stream.opus(&out[..n], k, u32::from(k) * 960);
        }
        let mut half = [0.0f32; 960];
        for _ in 0..3 {
            assert!(reader.pull_10ms(&mut half, true));
        }
        assert!(half.iter().any(|s| s.abs() > 0.01), "the stream is heard");

        drop(stream);
        let _ = reader.pull_10ms(&mut half, true);
        assert!(!reader.pull_10ms(&mut half, true), "its slot went with it");
    }

    /// A VP8 live reaches the tile through libvpx, and the publisher coming back with H.264 gets a new decoder.
    #[test]
    fn vp8_pictures_reach_the_tile_and_a_codec_change_starts_a_new_decoder() {
        let hub = VideoHub::new();
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let seen = sizes.clone();
        hub.set_sink(Some(Arc::new(move |frame: RemoteFrame| {
            seen.lock().unwrap().push((frame.picture.width, frame.picture.height));
        })));
        let stream = ExternalStream::new(&hub, 7);

        // Four VP8 frames of 97x49 (a keyframe, then deltas) in IVF: a 32-byte header, a 12-byte one before each.
        let ivf = include_bytes!("../../../dc-media/src/decode/vp8-97x49.ivf");
        let mut at = 32;
        let mut k = 0;
        while at < ivf.len() {
            let size = u32::from_le_bytes(ivf[at..at + 4].try_into().unwrap()) as usize;
            let frame = &ivf[at + 12..at + 12 + size];
            assert!(!stream.video(Codec::Vp8, frame, k * 3_000, k == 0));
            std::thread::sleep(Duration::from_millis(33));
            at += 12 + size;
            k += 1;
        }
        let mut generator = dc_media::synthetic::Generator::new(320, 240, 30, 500_000).unwrap();
        for frame in (0..4).filter_map(|_| generator.next(false).unwrap()) {
            assert!(!stream.video(Codec::H264, &frame.data, frame.timestamp, frame.keyframe));
            std::thread::sleep(Duration::from_millis(33));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while sizes.lock().unwrap().len() < 8 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let sizes = sizes.lock().unwrap();
        assert_eq!(*sizes, [[(97, 49); 4], [(320, 240); 4]].concat());
    }
}
