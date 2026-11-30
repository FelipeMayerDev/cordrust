//! System audio for a screen share, excluding this process tree, so the call's own sound is never sent back (no
//! echo). Never the microphone. On Windows it is WASAPI process loopback, adapted from Serein's
//! `screen/audio_windows.rs` (`crates/discord-voice`, MIT OR Apache-2.0); the epoch gating for encryption transitions
//! is dropped, since this crate hands chunks to a callback and has no transport. On Linux it is a PipeWire capture
//! stream that every wanted playback stream is linked into (see the `native` module there).
//!
//! Chunks are 48 kHz stereo interleaved `f32`, sanitized to finite values in `[-1, 1]`.
#![allow(unsafe_code)]

use crate::{Error, Result};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// The most samples (both channels) one chunk may hold: 100 ms.
pub const MAX_AUDIO_SAMPLES: usize = 9_600;

/// One packet of system audio.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioChunk {
    /// Interleaved stereo, 48 kHz, so `samples.len()` is even.
    pub samples: Vec<f32>,
}

/// Clamps to `[-1, 1]` and turns NaN and infinities into silence.
pub(crate) fn sanitize(samples: &mut [f32]) {
    for sample in samples {
        *sample = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
    }
}

/// Whose sound is captured.
#[cfg(any(windows, target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Everything on the machine except this process tree (Go Live: no echo of the call).
    ExcludeOwnTree,
    /// Only this process and its children.
    OnlyProcessTree(u32),
}

/// Running capture; dropping it stops the thread and joins it.
pub struct AudioCapture {
    #[cfg(any(windows, target_os = "linux"))]
    inner: native::Running,
}

impl AudioCapture {
    /// Starts capturing system audio, calling `on_chunk` on the capture thread. Fails when the build lacks process
    /// loopback (Windows 10 build 20348 or newer is required) or PipeWire is not running.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn start(on_chunk: impl FnMut(AudioChunk) + Send + 'static) -> Result<Self> {
        Ok(Self {
            inner: native::Running::start(Box::new(on_chunk), Mode::ExcludeOwnTree)?,
        })
    }

    /// Starts capturing only what the process `pid` and its children play (process loopback in include mode): a
    /// game's own sound, without the call or anything else on the machine. Clips use it for a game without a stream.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn start_process(
        pid: u32,
        on_chunk: impl FnMut(AudioChunk) + Send + 'static,
    ) -> Result<Self> {
        Ok(Self {
            inner: native::Running::start(Box::new(on_chunk), Mode::OnlyProcessTree(pid))?,
        })
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    pub fn start_process(
        _pid: u32,
        _on_chunk: impl FnMut(AudioChunk) + Send + 'static,
    ) -> Result<Self> {
        Err(Error::Unsupported("process audio capture"))
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    pub fn start(_on_chunk: impl FnMut(AudioChunk) + Send + 'static) -> Result<Self> {
        Err(Error::Unsupported("system audio capture"))
    }

    /// Whether the capture thread has ended (a failure, since only dropping stops it).
    pub fn finished(&self) -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        {
            self.inner.finished()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            true
        }
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::{
        mem::{ManuallyDrop, size_of},
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc::{SyncSender, sync_channel},
        },
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{E_FAIL, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
            Media::Audio::*,
            System::{
                Com::{
                    BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
                    StructuredStorage::{
                        PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
                    },
                },
                Threading::{CreateEventW, WaitForSingleObject},
                Variant::VT_BLOB,
            },
        },
        core::{HRESULT, Interface, Ref, implement},
    };

    type Callback = Box<dyn FnMut(AudioChunk) + Send>;

    pub(super) struct Running {
        thread: Option<std::thread::JoinHandle<()>>,
        stop: Arc<AtomicBool>,
    }

    impl Running {
        pub(super) fn start(callback: Callback, mode: Mode) -> Result<Self> {
            let stop = Arc::new(AtomicBool::new(false));
            let (started, result) = sync_channel(1);
            let thread_stop = stop.clone();
            let thread = std::thread::Builder::new()
                .name("dc-media-audio".into())
                .spawn(move || {
                    let _audio_prio = crate::throttle::AudioPriority::acquire();
                    let mut callback = callback;
                    if run(&thread_stop, &mut callback, started, mode).is_err() {
                        thread_stop.store(true, Ordering::Release);
                    }
                })
                .map_err(|_| Error::unavailable("System audio worker could not start"))?;
            let running = Self {
                thread: Some(thread),
                stop,
            };
            result.recv_timeout(Duration::from_secs(4)).map_err(|_| {
                Error::unavailable(
                    "Echo-free system audio could not start; Windows build 20348 or newer is required",
                )
            })?;
            Ok(running)
        }

        pub(super) fn finished(&self) -> bool {
            self.thread
                .as_ref()
                .is_none_or(std::thread::JoinHandle::is_finished)
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct Completion {
        send: SyncSender<()>,
        // Keeps the activation blob alive even if cancellation wins the completion race.
        _params: Arc<AUDIOCLIENT_ACTIVATION_PARAMS>,
    }

    impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
        fn ActivateCompleted(
            &self,
            _: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let _ = self.send.try_send(());
            Ok(())
        }
    }

    pub(super) fn activation_params(mode: Mode) -> AUDIOCLIENT_ACTIVATION_PARAMS {
        let (pid, loopback) = match mode {
            Mode::ExcludeOwnTree => (
                std::process::id(),
                PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            ),
            Mode::OnlyProcessTree(pid) => (pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE),
        };
        AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: loopback,
                },
            },
        }
    }

    fn run(
        stop: &AtomicBool,
        callback: &mut Callback,
        started: SyncSender<()>,
        mode: Mode,
    ) -> windows::core::Result<()> {
        // This dedicated thread initializes and releases all COM objects in one MTA.
        // SAFETY: balanced with CoUninitialize below.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let mut started = Some(started);
        let result = (|| {
            while !stop.load(Ordering::Acquire) {
                capture(stop, callback, &mut started, mode)?;
            }
            Ok(())
        })();
        // SAFETY: matches the CoInitializeEx above, after every COM object of `capture` was dropped.
        unsafe { CoUninitialize() };
        result
    }

    fn capture(
        stop: &AtomicBool,
        callback: &mut Callback,
        started: &mut Option<SyncSender<()>>,
        mode: Mode,
    ) -> windows::core::Result<()> {
        if stop.load(Ordering::Acquire) {
            return Err(E_FAIL.into());
        }
        let params = Arc::new(activation_params(mode));
        let (send, done) = sync_channel(1);
        let completion: IActivateAudioInterfaceCompletionHandler = Completion {
            send,
            _params: params.clone(),
        }
        .into();
        // The blob points into `params`; PROPVARIANT's Drop would call PropVariantClear and try to free that Arc
        // allocation with CoTaskMemFree. The completion handler owns `params` for the whole async activation.
        let variant = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: Arc::as_ptr(&params).cast_mut().cast(),
                        },
                    },
                    ..Default::default()
                }),
            },
        });
        // SAFETY: the operation retains the agile completion handler and the immutable blob.
        let operation = unsafe {
            ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*variant),
                &completion,
            )?
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err(E_FAIL.into());
            }
            if done.recv_timeout(Duration::from_millis(50)).is_ok() {
                break;
            }
        }
        let mut status = HRESULT(0);
        let mut activated = None;
        // SAFETY: completion has fired; GetActivateResult returns an owned COM reference.
        unsafe { operation.GetActivateResult(&mut status, &mut activated)? };
        drop(operation);
        status.ok()?;
        // SAFETY: plain event creation; wrapped at once so it is closed after the clients are released.
        let event = unsafe { CreateEventW(None, false, false, None)? };
        // SAFETY: the handle was just created and is owned here.
        let event = unsafe { OwnedHandle::from_raw_handle(event.0) };
        let client: IAudioClient = activated.ok_or(E_FAIL)?.cast()?;
        let format = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // SAFETY: `format` outlives the call; the native converter gives stereo 48 kHz whatever the output format is.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                0,
                0,
                &format,
                None,
            )?;
        }
        // SAFETY: queries and wiring of the initialized client; the event outlives the stream.
        let capture: IAudioCaptureClient = unsafe {
            if client.GetBufferSize()? as usize > MAX_AUDIO_SAMPLES / 2 {
                return Err(E_FAIL.into());
            }
            let capture = client.GetService()?;
            client.SetEventHandle(HANDLE(event.as_raw_handle()))?;
            capture
        };
        // SAFETY: Start/Stop bracket the packet loop on this thread.
        unsafe { client.Start()? };
        if let Some(started) = started.take() {
            let _ = started.try_send(());
        }
        let result = packets(stop, callback, &capture, &event);
        // Always stop before releasing the capture client and event, including after packet errors.
        // SAFETY: the stream was started above.
        let stopped = unsafe { client.Stop() };
        result.and(stopped)
    }

    fn packets(
        stop: &AtomicBool,
        callback: &mut Callback,
        capture: &IAudioCaptureClient,
        event: &OwnedHandle,
    ) -> windows::core::Result<()> {
        while !stop.load(Ordering::Acquire) {
            // SAFETY: the event handle is open for the whole loop.
            match unsafe { WaitForSingleObject(HANDLE(event.as_raw_handle()), 50) } {
                WAIT_TIMEOUT => continue,
                WAIT_OBJECT_0 => {}
                _ => return Err(E_FAIL.into()),
            }
            // Bound work per wakeup as well as the bytes in each packet.
            for _ in 0..32 {
                // SAFETY: packet access follows the GetBuffer/ReleaseBuffer protocol; the slice is copied before
                // ReleaseBuffer.
                unsafe {
                    if stop.load(Ordering::Acquire) || capture.GetNextPacketSize()? == 0 {
                        break;
                    }
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let count = (frames as usize).saturating_mul(CHANNELS);
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    let valid = count <= MAX_AUDIO_SAMPLES
                        && (silent
                            || (!data.is_null() && data.align_offset(align_of::<f32>()) == 0));
                    if valid && count != 0 {
                        let mut samples = if silent {
                            vec![0.0; count]
                        } else {
                            std::slice::from_raw_parts(data.cast::<f32>(), count).to_vec()
                        };
                        sanitize(&mut samples);
                        callback(AudioChunk { samples });
                    }
                    capture.ReleaseBuffer(frames)?;
                    if !valid {
                        return Err(E_FAIL.into());
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_stream_capture_excludes_our_entire_process_tree() {
            let params = activation_params(Mode::ExcludeOwnTree);
            assert_eq!(
                params.ActivationType,
                AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK
            );
            // SAFETY: the union was built as ProcessLoopbackParams.
            let process = unsafe { params.Anonymous.ProcessLoopbackParams };
            assert_eq!(process.TargetProcessId, std::process::id());
            assert_eq!(
                process.ProcessLoopbackMode,
                PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
            );
        }

        #[test]
        fn a_game_capture_takes_only_that_process_tree() {
            let params = activation_params(Mode::OnlyProcessTree(42));
            // SAFETY: the union was built as ProcessLoopbackParams.
            let process = unsafe { params.Anonymous.ProcessLoopbackParams };
            assert_eq!(process.TargetProcessId, 42);
            assert_eq!(
                process.ProcessLoopbackMode,
                PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
            );
        }
    }
}

/// PipeWire has no process loopback, so the mix is built by hand: one capture stream that links to nothing by itself
/// (`node.autoconnect = false`), and a link from every wanted playback stream (`Stream/Output/Audio`) into it. Links
/// are additive: the apps keep playing to the speakers, nothing is moved to a virtual sink, and PipeWire does the
/// mixing. The registry is watched for the whole capture, so an app that starts playing mid-share joins it, and a
/// stream that goes away takes its links along.
///
/// A stream's process is its client's: `application.process.id` (the app's own pid, also behind pipewire-pulse, whose
/// clients all share the server's `pipewire.sec.pid`) and `pipewire.sec.pid` (the socket peer). Either one being in
/// the tree counts.
#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use pipewire as pw;
    use std::{
        cell::RefCell,
        collections::HashMap,
        rc::{Rc, Weak},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc::{SyncSender, sync_channel},
        },
        time::Duration,
    };

    type Callback = Box<dyn FnMut(AudioChunk) + Send>;

    pub(super) struct Running {
        thread: Option<std::thread::JoinHandle<()>>,
        stop: Arc<AtomicBool>,
    }

    impl Running {
        pub(super) fn start(callback: Callback, mode: Mode) -> Result<Self> {
            let stop = Arc::new(AtomicBool::new(false));
            let (started, result) = sync_channel(1);
            let thread_stop = stop.clone();
            let thread = std::thread::Builder::new()
                .name("dc-media-audio".into())
                .spawn(move || {
                    let _unthrottled = crate::throttle::Guard::acquire();
                    if let Err(error) = run(&thread_stop, callback, started, mode) {
                        tracing::debug!("system audio: {error}");
                    }
                })
                .map_err(|_| Error::unavailable("System audio worker could not start"))?;
            let running = Self {
                thread: Some(thread),
                stop,
            };
            result
                .recv_timeout(Duration::from_secs(4))
                .map_err(|_| Error::unavailable("System audio could not start; PipeWire is required"))?;
            Ok(running)
        }

        pub(super) fn finished(&self) -> bool {
            self.thread
                .as_ref()
                .is_none_or(std::thread::JoinHandle::is_finished)
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Whether `pid` is `root` or descends from it, walking the parents in `/proc`. A pid that is gone reads as no.
    pub(super) fn in_tree(mut pid: u32, root: u32) -> bool {
        // Bounded, in case a parent chain is being torn down and reused under us.
        for _ in 0..64 {
            if pid == root {
                return true;
            }
            if pid <= 1 {
                return false;
            }
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            // The command name may hold spaces and parentheses: the parent is the second field after the last ')'.
            let Some(parent) = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                .and_then(|parent| parent.parse().ok())
            else {
                return false;
            };
            pid = parent;
        }
        false
    }

    fn wanted(mode: Mode, pids: &[u32]) -> bool {
        match mode {
            Mode::ExcludeOwnTree => !pids.iter().any(|&pid| in_tree(pid, std::process::id())),
            Mode::OnlyProcessTree(root) => pids.iter().any(|&pid| in_tree(pid, root)),
        }
    }

    struct Port {
        node: u32,
        output: bool,
        channel: String,
    }

    /// What the registry has shown so far, and the links made from it. Every proxy here dies with it.
    struct Graph {
        mode: Mode,
        /// The capture stream's node, once it is exported.
        own: Option<u32>,
        /// Every client, bound for its info; `None` until that info says whether its streams are wanted.
        clients: HashMap<u32, (pw::client::Client, pw::client::ClientListener, Option<bool>)>,
        /// Playback stream nodes and their client.
        nodes: HashMap<u32, u32>,
        ports: HashMap<u32, Port>,
        /// (output port, our input port) to the link made between them.
        links: HashMap<(u32, u32), pw::link::Link>,
    }

    impl Graph {
        /// Links every wanted output port not yet linked: FL to FL, FR to FR, a mono port to both.
        fn relink(&mut self, core: &pw::core::Core) {
            let Some(own) = self.own else { return };
            for (&out, port) in &self.ports {
                if !port.output {
                    continue;
                }
                let Some(client) = self.nodes.get(&port.node) else {
                    continue;
                };
                if !matches!(self.clients.get(client), Some((_, _, Some(true)))) {
                    continue;
                }
                for (&input, ours) in &self.ports {
                    if ours.node != own
                        || ours.output
                        || !(ours.channel == port.channel || port.channel == "MONO")
                        || self.links.contains_key(&(out, input))
                    {
                        continue;
                    }
                    let link = core.create_object::<pw::link::Link>(
                        "link-factory",
                        &pw::properties::properties! {
                            "link.output.node" => port.node.to_string(),
                            "link.output.port" => out.to_string(),
                            "link.input.node" => own.to_string(),
                            "link.input.port" => input.to_string(),
                        },
                    );
                    match link {
                        Ok(link) => {
                            self.links.insert((out, input), link);
                        }
                        Err(error) => tracing::debug!("system audio: link {out} -> {input}: {error}"),
                    }
                }
            }
        }

        fn remove(&mut self, id: u32) {
            self.clients.remove(&id);
            self.nodes.remove(&id);
            self.ports.remove(&id);
            self.links.retain(|&(out, input), _| out != id && input != id);
        }
    }

    fn run(stop: &Arc<AtomicBool>, callback: Callback, started: SyncSender<()>, mode: Mode) -> Result<()> {
        let unavailable = |what: &str, error: pw::Error| Error::unavailable(format!("{what}: {error}"));
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None)
            .map_err(|e| unavailable("the PipeWire loop did not start", e))?;
        let context = pw::context::ContextRc::new(&mainloop, None)
            .map_err(|e| unavailable("the PipeWire context did not start", e))?;
        let core = context
            .connect_rc(None)
            .map_err(|e| unavailable("PipeWire is not running", e))?;
        let registry = core
            .get_registry_rc()
            .map_err(|e| unavailable("the PipeWire registry is unreachable", e))?;
        // Declared after the core, so its proxies are destroyed before the connection closes.
        let graph = Rc::new(RefCell::new(Graph {
            mode,
            own: None,
            clients: HashMap::new(),
            nodes: HashMap::new(),
            ports: HashMap::new(),
            links: HashMap::new(),
        }));

        // A dead server or a failed stream ends the thread, which `finished` reports.
        let quit = mainloop.clone();
        let _core_listener = core
            .add_listener_local()
            .error(move |id, _, _, message| {
                if id == pw::core::PW_ID_CORE {
                    tracing::debug!("system audio: PipeWire: {message}");
                    quit.quit();
                }
            })
            .register();

        let _registry_listener = registry
            .add_listener_local()
            .global({
                let (graph, core, registry) = (graph.clone(), core.clone(), registry.clone());
                move |global| {
                    let Some(props) = global.props else { return };
                    let mut g = graph.borrow_mut();
                    match global.type_ {
                        pw::types::ObjectType::Client => {
                            let Ok(client) = registry.bind::<pw::client::Client, _>(global) else {
                                return;
                            };
                            let (weak, core, id) = (Rc::downgrade(&graph), core.clone(), global.id);
                            let listener = client
                                .add_listener_local()
                                .info(move |info| client_info(&weak, &core, id, info))
                                .register();
                            g.clients.insert(global.id, (client, listener, None));
                        }
                        pw::types::ObjectType::Node => {
                            let client = props.get("client.id").and_then(|id| id.parse().ok());
                            if let Some(client) = client
                                && props.get("media.class") == Some("Stream/Output/Audio")
                            {
                                g.nodes.insert(global.id, client);
                            }
                        }
                        pw::types::ObjectType::Port => {
                            let Some(node) = props.get("node.id").and_then(|id| id.parse().ok()) else {
                                return;
                            };
                            if props.get("port.monitor") == Some("true") {
                                return;
                            }
                            g.ports.insert(
                                global.id,
                                Port {
                                    node,
                                    output: props.get("port.direction") == Some("out"),
                                    channel: props.get("audio.channel").unwrap_or("MONO").to_owned(),
                                },
                            );
                        }
                        _ => return,
                    }
                    g.relink(&core);
                }
            })
            .global_remove({
                let graph = graph.clone();
                move |id| graph.borrow_mut().remove(id)
            })
            .register();

        let stream = pw::stream::StreamBox::new(
            &core,
            "gravecord-system-audio",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::NODE_NAME => "gravecord-system-audio",
                // Linked by hand below, never to a microphone or a sink monitor.
                *pw::keys::NODE_AUTOCONNECT => "false",
                // Scheduled even while nothing is linked, so the share's audio keeps flowing (silence) and an app
                // that starts later is heard at once.
                "node.always-process" => "true",
            },
        )
        .map_err(|e| unavailable("the PipeWire stream did not open", e))?;

        let mut started = Some(started);
        let _stream_listener = stream
            .add_local_listener_with_user_data(callback)
            .state_changed({
                let (graph, core, quit) = (graph.clone(), core.clone(), mainloop.clone());
                move |stream, _, _, state| match state {
                    pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming => {
                        let mut g = graph.borrow_mut();
                        if g.own.is_none() {
                            g.own = Some(stream.node_id());
                            g.relink(&core);
                        }
                        if let Some(started) = started.take() {
                            let _ = started.try_send(());
                        }
                    }
                    pw::stream::StreamState::Error(message) => {
                        tracing::debug!("system audio: stream: {message}");
                        quit.quit();
                    }
                    _ => {}
                }
            })
            .process(|stream, callback| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset.checked_add(size)?)) else {
                    return;
                };
                // Whole frames only; a quantum can exceed one chunk's bound, so it is split (the bound is even).
                let frames = bytes.len() / (CHANNELS * size_of::<f32>()) * CHANNELS * size_of::<f32>();
                let samples: Vec<f32> = bytes[..frames]
                    .chunks_exact(size_of::<f32>())
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .collect();
                for piece in samples.chunks(MAX_AUDIO_SAMPLES) {
                    let mut samples = piece.to_vec();
                    sanitize(&mut samples);
                    callback(AudioChunk { samples });
                }
            })
            .register()
            .map_err(|e| unavailable("the PipeWire stream did not register", e))?;

        let mut format = pw::spa::param::audio::AudioInfoRaw::new();
        format.set_format(pw::spa::param::audio::AudioFormat::F32LE);
        format.set_rate(SAMPLE_RATE);
        format.set_channels(CHANNELS as u32);
        let mut position = [0; 64];
        position[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_FR;
        format.set_position(position);
        let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pw::spa::pod::Value::Object(pw::spa::pod::Object {
                type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
                id: pw::spa::param::ParamType::EnumFormat.as_raw(),
                properties: format.into(),
            }),
        )
        .map_err(|_| Error::unavailable("the PipeWire format could not be built"))?
        .0
        .into_inner();
        let mut params = [pw::spa::pod::Pod::from_bytes(&values)
            .ok_or_else(|| Error::unavailable("the PipeWire format could not be built"))?];
        stream
            .connect(
                pw::spa::utils::Direction::Input,
                None,
                pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(|e| unavailable("the PipeWire stream did not connect", e))?;

        // The loop runs until the capture is dropped; a timer inside it watches the flag and quits.
        let (stop, quit) = (stop.clone(), mainloop.clone());
        let timer = mainloop.loop_().add_timer(move |_| {
            if stop.load(Ordering::Acquire) {
                quit.quit();
            }
        });
        timer.update_timer(Some(Duration::from_millis(50)), Some(Duration::from_millis(50)));
        mainloop.run();
        // The links go first, while the connection that made them is still open.
        graph.borrow_mut().links.clear();
        Ok(())
    }

    fn client_info(graph: &Weak<RefCell<Graph>>, core: &pw::core::Core, id: u32, info: &pw::client::ClientInfoRef) {
        let Some(graph) = graph.upgrade() else { return };
        let Some(props) = info.props() else { return };
        let pids: Vec<u32> = ["application.process.id", "pipewire.sec.pid"]
            .iter()
            .filter_map(|key| props.get(key)?.parse().ok())
            .collect();
        let mut g = graph.borrow_mut();
        let wanted = wanted(g.mode, &pids);
        if let Some(client) = g.clients.get_mut(&id) {
            client.2 = Some(wanted);
        }
        g.relink(core);
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Mutex;

        #[test]
        fn the_tree_is_this_process_and_its_descendants() {
            let own = std::process::id();
            assert!(in_tree(own, own));
            let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
            assert!(in_tree(child.id(), own));
            assert!(!in_tree(own, child.id()));
            assert!(!in_tree(1, own));
            let _ = child.kill();
            let _ = child.wait();
        }

        /// A 440 Hz tone, 48 kHz stereo 16-bit, as a WAV file `pw-play` can read.
        fn tone(path: &std::path::Path, seconds: u32) {
            let frames = 48_000 * seconds;
            let mut wav = Vec::new();
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + frames * 4).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            for word in [16u32, 1 | 2 << 16, 48_000, 48_000 * 4, 4 | 16 << 16] {
                wav.extend_from_slice(&word.to_le_bytes());
            }
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&(frames * 4).to_le_bytes());
            for n in 0..frames {
                let sample = ((n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.3 * 32767.0) as i16;
                wav.extend_from_slice(&sample.to_le_bytes());
                wav.extend_from_slice(&sample.to_le_bytes());
            }
            std::fs::write(path, wav).unwrap();
        }

        /// Plays the tone with `pw-play`, not linked to any speaker so the test is inaudible; `detached` plays it
        /// from outside this process tree (the shell exits and the player is reparented). The volume is explicit
        /// because WirePlumber restores the last one `pw-play` had.
        fn play(path: &std::path::Path, detached: bool) -> Option<std::process::Child> {
            let player = format!(
                "pw-play --volume 1 -P '{{ node.autoconnect=false node.always-process=true }}' '{}'",
                path.display()
            );
            if detached {
                std::process::Command::new("sh").arg("-c").arg(format!("{player} &")).status().unwrap();
                None
            } else {
                Some(std::process::Command::new("sh").arg("-c").arg(format!("exec {player}")).spawn().unwrap())
            }
        }

        fn peak_while(capture: impl FnOnce(Callback) -> Running, played: impl FnOnce()) -> f32 {
            let peak = Arc::new(Mutex::new(0f32));
            let seen = peak.clone();
            let running = capture(Box::new(move |chunk| {
                assert!(chunk.samples.len() <= MAX_AUDIO_SAMPLES && chunk.samples.len() % 2 == 0);
                let mut peak = seen.lock().unwrap();
                *peak = chunk.samples.iter().fold(*peak, |peak, s| peak.max(s.abs()));
            }));
            played();
            std::thread::sleep(Duration::from_millis(1500));
            assert!(!running.finished());
            drop(running);
            *peak.lock().unwrap()
        }

        /// Needs PipeWire and `pw-play`, and a machine playing nothing else (other sound would reach the exclusion
        /// check). `cargo test -p dc-media -- --ignored pipewire`
        #[test]
        #[ignore]
        fn pipewire_capture_hears_others_but_not_this_process_tree() {
            let dir = std::env::temp_dir().join(format!("dc-media-audio-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let wav = dir.join("tone.wav");
            tone(&wav, 3);
            let start = |callback: Callback| Running::start(callback, Mode::ExcludeOwnTree).unwrap();

            let mut own = None;
            let excluded = peak_while(start, || own = play(&wav, false));
            assert!(excluded < 0.01, "this process tree's sound leaked into the capture: {excluded}");

            let other = peak_while(start, || drop(play(&wav, true)));
            assert!(other > 0.1, "another process's sound was not captured: {other}");

            let mut child = None;
            let only = peak_while(
                |callback| {
                    child = play(&wav, false);
                    Running::start(callback, Mode::OnlyProcessTree(child.as_ref().unwrap().id())).unwrap()
                },
                || {},
            );
            assert!(only > 0.1, "the chosen process was not captured: {only}");
            for mut child in [own, child].into_iter().flatten() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_clamped_and_made_finite() {
        let mut samples = [
            0.5,
            -2.0,
            3.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -1.0,
        ];
        sanitize(&mut samples);
        assert_eq!(samples, [0.5, -1.0, 1.0, 0.0, 0.0, 0.0, -1.0]);
    }
}
