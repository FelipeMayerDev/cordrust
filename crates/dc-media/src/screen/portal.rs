//! The screen capture on Linux: the desktop portal's ScreenCast (the compositor's own picker —
//! xdg-desktop-portal-hyprland on this machine) hands a PipeWire stream of the display or window
//! the user picked, and the stream's frames arrive BGRA at the source's own size, on the same
//! contract the Windows Graphics Capture keeps (`start` with `want`/`deliver`, `refresh`). The
//! encode loop these frames feed is `worker.rs`'s own, untouched.
//!
//! The soundshare is `audio.rs`'s PipeWire capture (everything but this process tree: the portal
//! names no window, so there is no pid to follow). The cursor is not drawn over the picture (the portal's
//! cursor metadata is not composited here — GAP). The user's pick happens in the portal dialog at
//! the moment the share starts: the `SourceId` the caller passes is carried only for the shape of
//! the API, since the Windows picker has no Linux counterpart.
#![allow(unsafe_code)]

use crate::{Error, Result};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use super::SourceId;
use pipewire as pw;

/// The picture the capture hands over: BGRA, at the shared source's own size.
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// When the compositor handed the buffer over: its RTP timestamp, so the encode time does not
    /// jitter the viewers' playout.
    pub at: Instant,
}

/// What a share does about a source that stopped delivering frames. The Linux capture has no way
/// to repaint a window or to reset a pool, so nothing is proposed: a still screen simply stops
/// delivering, and the encode loop's idle repeat keeps the viewers' stream alive over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stale {
    Repaint,
    Reset,
}

pub(crate) fn stale_step(_since_fresh: Duration, _taken: u32) -> Option<Stale> {
    None
}

/// Running capture; dropping it stops the portal's stream and joins its thread.
pub(crate) struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    /// Starts the share: the portal asks what to share (the dialog is the compositor's own), and
    /// the PipeWire stream feeds `deliver` with each frame the pacing gate admits. `cancel`
    /// abandons a pending dialog on Windows; here the dialog's own cancel fails the request, so
    /// the flag is carried only for the shape of the API.
    pub(crate) fn start(
        _source: SourceId,
        _cursor: bool,
        _fps: u32,
        _cancel: &AtomicBool,
        want: impl Fn() -> bool + Send + Sync + 'static,
        deliver: impl FnMut(Frame) + Send + 'static,
        on_closed: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let on_closed = Arc::new(on_closed);
        let thread = std::thread::Builder::new()
            .name("dc-media-screen-portal".into())
            .spawn(move || {
                let _unthrottled = crate::throttle::Guard::acquire();
                if run(thread_stop.clone(), want, deliver, on_closed.clone()).is_err() {
                    thread_stop.store(true, Ordering::Release);
                    on_closed();
                }
            })
            .map_err(|_| Error::unavailable("Screen capture worker could not start"))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Whether the capture thread has ended (a failure, since only dropping stops it).
    pub(crate) fn finished(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }

    pub(crate) fn pump_events(&self) {
        // The capture thread runs its own PipeWire event loop.
    }

    pub(crate) fn is_source_alive(&self) -> bool {
        !self.stop.load(Ordering::Acquire) && !self.finished()
    }

    pub(crate) fn refresh(&self, _step: Stale) -> bool {
        // Reopening the portal would ask the user to pick a source again.
        self.is_source_alive()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The portal's session: a file descriptor to the PipeWire remote it opened for us, and the id of
/// the node streaming what the user picked.
fn portal_stream() -> Result<(std::os::fd::OwnedFd, u32)> {
    use ashpd::desktop::{PersistMode, screencast::{CursorMode, Screencast, SourceType}};
    let dialog = |what: &str, error: String| {
        tracing::debug!("screen portal: {what}: {error}");
        Error::unavailable(format!("{what}"))
    };
    runtime().block_on(async {
        let screencast =
            Screencast::new().await.map_err(|e| dialog("the screen portal is unreachable", e.to_string()))?;
        let session =
            screencast.create_session().await.map_err(|e| dialog("the portal session failed", e.to_string()))?;
        screencast
            .select_sources(
                &session,
                CursorMode::Metadata,
                SourceType::Monitor | SourceType::Window,
                false,
                None,
                PersistMode::DoNot,
            )
            .await
            .map_err(|e| dialog("the portal sources failed", e.to_string()))?;
        // The compositor's picker: this is where the user chooses, and a cancel arrives here.
        let response = screencast
            .start(&session, None)
            .await
            .map_err(|e| dialog("the screen was not shared", e.to_string()))?
            .response()
            .map_err(|e| dialog("the screen was not shared", e.to_string()))?;
        let node = response
            .streams()
            .first()
            .map(|stream| stream.pipe_wire_node_id())
            .ok_or_else(|| dialog("the screen was not shared", "no stream came back".into()))?;
        let fd = screencast
            .open_pipe_wire_remote(&session)
            .await
            .map_err(|e| dialog("the portal remote failed", e.to_string()))?;
        Ok((fd, node))
    })
}

/// A tokio runtime only as wide as the portal session needs.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the portal's runtime could not start")
}

fn run(
    stop: Arc<AtomicBool>,
    want: impl Fn() -> bool + Send + Sync + 'static,
    mut deliver: impl FnMut(Frame) + Send + 'static,
    on_closed: Arc<impl Fn() + Send + Sync>,
) -> Result<()> {
    pw::init();
    let (fd, node) = portal_stream()?;
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| Error::unavailable(format!("the PipeWire loop did not start: {e}")))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| Error::unavailable(format!("the PipeWire context did not start: {e}")))?;
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|e| Error::unavailable(format!("the PipeWire remote refused the portal: {e}")))?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "gravecord-screen",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_NAME => "gravecord-screen",
        },
    )
    .map_err(|e| Error::unavailable(format!("the PipeWire stream did not open: {e}")))?;

    // What the negotiation told us about the stream: its size, for the frames' shape.
    let size = Arc::new(std::sync::Mutex::new((0u32, 0u32)));

    let listener = stream
        .add_local_listener_with_user_data(size)
        .param_changed(|_, size, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) =
                pw::spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != pw::spa::param::format::MediaType::Video
                || media_subtype != pw::spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            let mut info = pw::spa::param::video::VideoInfoRaw::default();
            info.parse(param).expect("the negotiated format is a video format");
            *size.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                (info.size().width, info.size().height);
        })
        .process(move |stream, size| {
            if !want() {
                return;
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let (width, height) =
                *size.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if width == 0 || height == 0 {
                return;
            }
            let Some(bytes) = data.data() else {
                return;
            };
            let expected = width as usize * height as usize * 4;
            let len = bytes.len().min(expected);
            if len < expected {
                // A stride over the frame's width is welcome; less than a frame is not a picture.
                return;
            }
            deliver(Frame {
                width,
                height,
                data: bytes[..expected].to_vec(),
                at: Instant::now(),
            });
        })
        .register()
        .map_err(|e| Error::unavailable(format!("the PipeWire stream did not register: {e}")))?;

    // The portal streams raw video; BGRA is the byte order the encode loop converts from (BGRx is
    // byte-identical for that purpose). The size is left open: the source's own comes in the
    // negotiation, and the letterbox fits it to the share's shape.
    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaType,
            Id,
            pw::spa::param::format::MediaType::Video
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaSubtype,
            Id,
            pw::spa::param::format::MediaSubtype::Raw
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            pw::spa::param::video::VideoFormat::BGRA,
            pw::spa::param::video::VideoFormat::BGRA,
            pw::spa::param::video::VideoFormat::BGRx,
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            pw::spa::utils::Fraction { num: 60, denom: 1 },
            pw::spa::utils::Fraction { num: 0, denom: 1 },
            pw::spa::utils::Fraction { num: 240, denom: 1 }
        ),
    );
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|_| Error::unavailable("the PipeWire format could not be built"))?
    .0
    .into_inner();
    let mut params = [pw::spa::pod::Pod::from_bytes(&values)
        .ok_or_else(|| Error::unavailable("the PipeWire format could not be built"))?];

    stream
        .connect(
            pw::spa::utils::Direction::Input,
            Some(node),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| Error::unavailable(format!("the PipeWire stream did not connect: {e}")))?;
    drop(listener);

    // The loop runs until the share is dropped; a timer inside it watches the flag and quits.
    let stop_watch = stop;
    let quitter = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        if stop_watch.load(Ordering::Acquire) {
            quitter.quit();
        }
    });
    timer.update_timer(Some(Duration::from_millis(50)), Some(Duration::from_millis(50)));
    mainloop.run();
    let _ = on_closed;
    Ok(())
}
