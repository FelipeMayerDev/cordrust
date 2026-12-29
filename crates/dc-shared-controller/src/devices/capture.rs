use super::{BUTTONS, Gamepad};
use libloading::Library;
use std::{ffi::c_void, io, path::Path, ptr::NonNull};

const SDL_INIT_GAMECONTROLLER: u32 = 0x2000;

pub struct PhysicalGamepad {
    controller: NonNull<c_void>,
    update: unsafe extern "C" fn(),
    attached: unsafe extern "C" fn(*mut c_void) -> i32,
    axis: unsafe extern "C" fn(*mut c_void, i32) -> i16,
    button: unsafe extern "C" fn(*mut c_void, i32) -> u8,
    close: unsafe extern "C" fn(*mut c_void),
    quit: unsafe extern "C" fn(u32),
    _library: Library,
}

impl PhysicalGamepad {
    /// # Safety
    /// The absolute path must refer to a trusted SDL2 library with the SDL2 C ABI.
    /// Loading the library executes its initialization code.
    ///
    /// Without a `joystick_index`, the first device SDL2 knows as a gamepad is taken: a wheel or another joystick may
    /// come before it.
    pub unsafe fn open(runtime: &Path, joystick_index: Option<i32>) -> io::Result<Self> {
        if !runtime.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "SDL2 requires an absolute runtime path",
            ));
        }

        // SDL2's exported routines use the C ABI. Keep its library loaded for their lifetime.
        unsafe {
            let library = super::load_runtime(runtime).map_err(io::Error::other)?;
            let init = *library
                .get::<unsafe extern "C" fn(u32) -> i32>(b"SDL_InitSubSystem")
                .map_err(io::Error::other)?;
            let quit = *library
                .get::<unsafe extern "C" fn(u32)>(b"SDL_QuitSubSystem")
                .map_err(io::Error::other)?;
            let open = *library
                .get::<unsafe extern "C" fn(i32) -> *mut c_void>(b"SDL_GameControllerOpen")
                .map_err(io::Error::other)?;
            let count = *library
                .get::<unsafe extern "C" fn() -> i32>(b"SDL_NumJoysticks")
                .map_err(io::Error::other)?;
            let is_gamepad = *library
                .get::<unsafe extern "C" fn(i32) -> i32>(b"SDL_IsGameController")
                .map_err(io::Error::other)?;
            let close = *library
                .get(b"SDL_GameControllerClose")
                .map_err(io::Error::other)?;
            let update = *library
                .get(b"SDL_GameControllerUpdate")
                .map_err(io::Error::other)?;
            let attached = *library
                .get(b"SDL_GameControllerGetAttached")
                .map_err(io::Error::other)?;
            let axis = *library
                .get(b"SDL_GameControllerGetAxis")
                .map_err(io::Error::other)?;
            let button = *library
                .get(b"SDL_GameControllerGetButton")
                .map_err(io::Error::other)?;
            if init(SDL_INIT_GAMECONTROLLER) != 0 {
                return Err(io::Error::other(
                    "SDL2 could not initialize gamepad capture",
                ));
            }
            let index = joystick_index.or_else(|| (0..count()).find(|index| is_gamepad(*index) != 0));
            let Some(controller) = index.and_then(|index| NonNull::new(open(index))) else {
                quit(SDL_INIT_GAMECONTROLLER);
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "nenhum controle conectado",
                ));
            };
            Ok(Self {
                controller,
                update,
                attached,
                axis,
                button,
                close,
                quit,
                _library: library,
            })
        }
    }

    pub fn state(&mut self) -> Option<Gamepad> {
        unsafe {
            (self.update)();
            let device = self.controller.as_ptr();
            if (self.attached)(device) == 0 {
                return None;
            }
            let buttons = BUTTONS
                .iter()
                .filter(|(button, _)| (self.button)(device, *button) != 0)
                .fold(0, |value, (_, mask)| value | mask);
            let sticks = std::array::from_fn(|axis| (self.axis)(device, axis as i32));
            let triggers = std::array::from_fn(|axis| {
                (i32::from((self.axis)(device, 4 + axis as i32).max(0)) * 255 / 32767) as u8
            });
            Some(Gamepad {
                buttons,
                sticks,
                triggers,
            })
        }
    }
}

impl Drop for PhysicalGamepad {
    fn drop(&mut self) {
        unsafe {
            (self.close)(self.controller.as_ptr());
            (self.quit)(SDL_INIT_GAMECONTROLLER);
        }
    }
}
