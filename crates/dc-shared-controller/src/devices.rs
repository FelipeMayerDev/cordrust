//! Native gamepad devices. Call capture from the SDL event thread.
use crate::Gamepad;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::SystemGamepad;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::SystemGamepad;

mod capture;
pub use capture::PhysicalGamepad;

// SDL button order to the wire's XInput button layout. Guide is intentionally omitted.
const BUTTONS: [(i32, u16); 14] = [
    (0, 0x1000),
    (1, 0x2000),
    (2, 0x4000),
    (3, 0x8000),
    (4, 0x0020),
    (6, 0x0010),
    (7, 0x0040),
    (8, 0x0080),
    (9, 0x0100),
    (10, 0x0200),
    (11, 1),
    (12, 2),
    (13, 4),
    (14, 8),
];

fn checked_state(mut state: Gamepad) -> Gamepad {
    state.buttons &= BUTTONS.iter().fold(0, |bits, (_, mask)| bits | mask);
    state
}

/// Load a trusted native library, limiting dependent DLL lookup on Windows.
unsafe fn load_runtime(path: &std::path::Path) -> Result<libloading::Library, libloading::Error> {
    #[cfg(target_os = "windows")]
    {
        use libloading::os::windows::{
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, Library,
        };
        unsafe {
            Library::load_with_flags(
                path,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map(Into::into)
    }
    #[cfg(target_os = "linux")]
    unsafe {
        libloading::Library::new(path)
    }
}
