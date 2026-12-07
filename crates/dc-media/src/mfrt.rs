//! COM and Media Foundation start-up held by the thread that owns the objects.
//!
//! Adapted from the `Runtime` guards in Serein's `crates/discord-voice/src/camera/windows.rs` and
//! `crates/platform/src/video/media_foundation.rs` (MIT OR Apache-2.0). Locals holding COM objects must be declared
//! after the guard so they release first; the guard is `!Send` because both calls belong to one thread.
#![allow(unsafe_code)]

use crate::{Error, Result};
use std::{marker::PhantomData, rc::Rc};
use windows::Win32::{
    Foundation::RPC_E_CHANGED_MODE,
    Media::MediaFoundation::{MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup},
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
};

pub(crate) struct Runtime {
    com_initialized: bool,
    _not_send: PhantomData<Rc<()>>,
}

impl Runtime {
    pub(crate) fn open() -> Result<Self> {
        // SAFETY: balanced by Drop on the same thread; a failed MFStartup undoes the COM call before returning.
        // If COM is already initialized in another apartment mode (e.g. STA on the UI thread), we reuse it and
        // do not call CoUninitialize on drop.
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let com_initialized = if hr == RPC_E_CHANGED_MODE {
                false
            } else {
                hr.ok().map_err(|e| {
                    Error::unavailable(format!("COM could not start on this thread: {e}"))
                })?;
                true
            };
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                if com_initialized {
                    CoUninitialize();
                }
                return Err(Error::unavailable(format!(
                    "Windows Media Foundation is unavailable (Windows N needs the Media Feature Pack): {e}"
                )));
            }
            Ok(Self {
                com_initialized,
                _not_send: PhantomData,
            })
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: balanced with `open` on this thread, after every COM object of the owner has dropped.
        unsafe {
            let _ = MFShutdown();
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}
