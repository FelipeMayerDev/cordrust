use super::{Gamepad, checked_state};
use crate::VirtualGamepad;
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::fd::AsRawFd,
};

const BASE: u32 = b'U' as u32;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const KEYS: [(u16, u16); 10] = [
    (0x1000, 0x130),
    (0x2000, 0x131),
    (0x4000, 0x134),
    (0x8000, 0x133),
    (0x20, 0x13a),
    (0x10, 0x13b),
    (0x40, 0x13d),
    (0x80, 0x13e),
    (0x100, 0x136),
    (0x200, 0x137),
];
const STICKS: [u16; 4] = [0, 1, 3, 4];
const TRIGGERS: [u16; 2] = [2, 5];
const HAT: [u16; 2] = [16, 17];

#[repr(C)]
struct Setup {
    id: libc::input_id,
    name: [u8; 80],
    effects: u32,
}

#[repr(C)]
struct AxisSetup {
    code: u16,
    _padding: u16,
    info: [i32; 6],
}

pub struct SystemGamepad(File);

impl SystemGamepad {
    pub fn open() -> io::Result<Self> {
        let device = OpenOptions::new().write(true).open("/dev/uinput")?;
        let fd = device.as_raw_fd();
        let set = |request, value| {
            check(unsafe { libc::ioctl(fd, libc::_IOW::<i32>(BASE, request), i32::from(value)) })
        };
        set(100, EV_KEY)?;
        set(100, EV_ABS)?;
        for (_, code) in KEYS {
            set(101, code)?;
        }
        let mut setup = Setup {
            id: libc::input_id {
                bustype: 6,
                vendor: 0,
                product: 0,
                version: 1,
            },
            name: [0; 80],
            effects: 0,
        };
        let name = b"FockyTV Shared Gamepad";
        setup.name[..name.len()].copy_from_slice(name);
        check(unsafe { libc::ioctl(fd, libc::_IOW::<Setup>(BASE, 3), &setup) })?;
        for (codes, min, max) in [
            (&STICKS[..], -32768, 32767),
            (&TRIGGERS[..], 0, 255),
            (&HAT[..], -1, 1),
        ] {
            for &code in codes {
                let axis = AxisSetup {
                    code,
                    _padding: 0,
                    info: [0, min, max, 0, 0, 0],
                };
                check(unsafe { libc::ioctl(fd, libc::_IOW::<AxisSetup>(BASE, 4), &axis) })?;
            }
        }
        check(unsafe { libc::ioctl(fd, libc::_IO(BASE, 1)) })?;
        Ok(Self(device))
    }
}

fn check(result: i32) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl VirtualGamepad for SystemGamepad {
    type Error = io::Error;

    fn submit(&mut self, state: Gamepad) -> io::Result<()> {
        let state = checked_state(state);
        let mut report: [libc::input_event; 19] = unsafe { std::mem::zeroed() };
        let mut entries = report.iter_mut();
        let mut add = |kind, code, value| {
            let event = entries.next().expect("fixed gamepad report length");
            event.type_ = kind;
            event.code = code;
            event.value = value;
        };
        let pressed = |mask| i32::from(state.buttons & mask != 0);
        for (mask, code) in KEYS {
            add(EV_KEY, code, pressed(mask));
        }
        for (code, value) in STICKS.into_iter().zip(state.sticks) {
            add(EV_ABS, code, i32::from(value));
        }
        for (code, value) in TRIGGERS.into_iter().zip(state.triggers) {
            add(EV_ABS, code, i32::from(value));
        }
        add(EV_ABS, HAT[0], pressed(8) - pressed(4));
        add(EV_ABS, HAT[1], pressed(2) - pressed(1));
        add(0, 0, 0);
        // The kernel takes an array of native input_event structures.
        let bytes = unsafe {
            std::slice::from_raw_parts(report.as_ptr().cast(), std::mem::size_of_val(&report))
        };
        self.0.write_all(bytes)
    }
}

impl Drop for SystemGamepad {
    fn drop(&mut self) {
        let _ = self.submit(Gamepad::default());
        let _ = unsafe { libc::ioctl(self.0.as_raw_fd(), libc::_IO(BASE, 2)) };
    }
}
