use super::{Gamepad, checked_state};
use crate::VirtualGamepad;
use libloading::Library;
use std::{ffi::c_void, io, path::Path, ptr::NonNull};

type Handle = *mut c_void;
type Allocate = unsafe extern "C" fn() -> Handle;
type Free = unsafe extern "C" fn(Handle);
type Open = unsafe extern "C" fn(Handle) -> u32;
type TargetAction = unsafe extern "C" fn(Handle, Handle) -> u32;
type Update = unsafe extern "C" fn(Handle, Handle, Report) -> u32;

const SUCCESS: u32 = 0x2000_0000;

#[repr(C)]
struct Report {
    buttons: u16,
    triggers: [u8; 2],
    sticks: [i16; 4],
}

pub struct SystemGamepad {
    client: NonNull<c_void>,
    target: Option<NonNull<c_void>>,
    connected: bool,
    added: bool,
    disconnect: Free,
    free_client: Free,
    free_target: Free,
    remove: TargetAction,
    update: Update,
    _library: Library,
}

impl SystemGamepad {
    /// # Safety
    /// The absolute path must refer to a trusted native library implementing the
    /// ViGEmClient C ABI. Loading it executes its initialization code.
    pub unsafe fn open(runtime: &Path) -> io::Result<Self> {
        if !runtime.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ViGEmClient requires an absolute runtime path",
            ));
        }
        // Symbols have the signatures declared in ViGEm/Client.h.
        unsafe {
            let library = super::load_runtime(runtime).map_err(io::Error::other)?;
            let alloc_client = *library
                .get::<Allocate>(b"vigem_alloc")
                .map_err(io::Error::other)?;
            let alloc_target = *library
                .get::<Allocate>(b"vigem_target_x360_alloc")
                .map_err(io::Error::other)?;
            let connect = *library
                .get::<Open>(b"vigem_connect")
                .map_err(io::Error::other)?;
            let add = *library
                .get::<TargetAction>(b"vigem_target_add")
                .map_err(io::Error::other)?;
            let disconnect = *library.get(b"vigem_disconnect").map_err(io::Error::other)?;
            let free_client = *library.get(b"vigem_free").map_err(io::Error::other)?;
            let free_target = *library
                .get(b"vigem_target_free")
                .map_err(io::Error::other)?;
            let remove = *library
                .get(b"vigem_target_remove")
                .map_err(io::Error::other)?;
            let update = *library
                .get(b"vigem_target_x360_update")
                .map_err(io::Error::other)?;

            let client = NonNull::new(alloc_client())
                .ok_or_else(|| io::Error::other("ViGEmClient allocation failed"))?;
            let mut device = Self {
                client,
                target: None,
                connected: false,
                added: false,
                disconnect,
                free_client,
                free_target,
                remove,
                update,
                _library: library,
            };
            check("connect", connect(client.as_ptr()))?;
            device.connected = true;
            let target = NonNull::new(alloc_target())
                .ok_or_else(|| io::Error::other("ViGEm target allocation failed"))?;
            device.target = Some(target);
            check("add target", add(client.as_ptr(), target.as_ptr()))?;
            device.added = true;
            Ok(device)
        }
    }
}

fn check(operation: &str, code: u32) -> io::Result<()> {
    if code == SUCCESS {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ViGEmClient {operation} failed ({code:#010x})"
        )))
    }
}

impl VirtualGamepad for SystemGamepad {
    type Error = io::Error;

    fn submit(&mut self, state: Gamepad) -> io::Result<()> {
        let state = checked_state(state);
        let [lx, ly, rx, ry] = state.sticks;
        let report = Report {
            buttons: state.buttons,
            triggers: state.triggers,
            sticks: [lx, ly.saturating_neg(), rx, ry.saturating_neg()],
        };
        let target = self
            .target
            .expect("a constructed output always owns a target");
        check("update", unsafe {
            (self.update)(self.client.as_ptr(), target.as_ptr(), report)
        })
    }
}

impl Drop for SystemGamepad {
    fn drop(&mut self) {
        if self.added {
            let _ = self.submit(Gamepad::default());
        }
        unsafe {
            if let Some(target) = self.target {
                if self.added {
                    (self.remove)(self.client.as_ptr(), target.as_ptr());
                }
                (self.free_target)(target.as_ptr());
            }
            if self.connected {
                (self.disconnect)(self.client.as_ptr());
            }
            (self.free_client)(self.client.as_ptr());
        }
    }
}
