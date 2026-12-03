#![cfg(target_os = "linux")]

use dc_shared_controller::{Gamepad, VirtualGamepad, devices::SystemGamepad};

#[test]
#[ignore = "requires write access to /dev/uinput and creates a temporary system-wide gamepad"]
fn creates_and_removes_real_uinput_gamepad() {
    let mut device = SystemGamepad::open().expect("open the kernel uinput device");
    device
        .submit(Gamepad::default())
        .expect("submit a neutral snapshot");
    drop(device);
}

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::PathBuf,
    time::{Duration, Instant},
};

fn virtual_events() -> BTreeSet<PathBuf> {
    fs::read_dir("/sys/devices/virtual/input")
        .unwrap()
        .flatten()
        .filter(|entry| {
            fs::read_to_string(entry.path().join("name"))
                .is_ok_and(|name| name.trim() == "FockyTV Shared Gamepad")
        })
        .flat_map(|entry| fs::read_dir(entry.path()).into_iter().flatten().flatten())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("event"))
        .map(|entry| PathBuf::from("/dev/input").join(entry.file_name()))
        .collect()
}

fn read_exclusively(previous: &BTreeSet<PathBuf>) -> File {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        for path in virtual_events().difference(previous) {
            if let Ok(file) = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
            {
                // Grab only the test device. The simulated buttons stay out of other consumers.
                let result = unsafe {
                    libc::ioctl(file.as_raw_fd(), libc::_IOW::<i32>(b'E' as u32, 0x90), 1)
                };
                assert_eq!(result, 0, "{}", io::Error::last_os_error());
                return file;
            }
        }
        assert!(
            Instant::now() < deadline,
            "new evdev test device is unavailable"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn expect_south_button(file: &mut File, value: i32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut buffer = [0u8; size_of::<libc::input_event>()];
        match file.read(&mut buffer) {
            Ok(size) => {
                assert_eq!(size, buffer.len());
                // The bytes come from evdev and every input_event field admits all bit patterns.
                let event = unsafe { buffer.as_ptr().cast::<libc::input_event>().read_unaligned() };
                if event.type_ == 1 && event.code == 0x130 {
                    assert_eq!(event.value, value);
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "test button event was not observed"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("reading the test device: {error}"),
        }
    }
}

#[test]
#[ignore = "requires accessible evdev and two temporary gamepads"]
fn neutralizing_guest_leaves_other_controller_held() {
    let before = virtual_events();
    let mut other = SystemGamepad::open().unwrap();
    let mut other_events = read_exclusively(&before);
    let before_guest = virtual_events();
    let mut guest = SystemGamepad::open().unwrap();
    let mut guest_events = read_exclusively(&before_guest);

    let held = Gamepad {
        buttons: 0x1000,
        ..Gamepad::default()
    };
    other.submit(held).unwrap();
    guest.submit(held).unwrap();
    expect_south_button(&mut other_events, 1);
    expect_south_button(&mut guest_events, 1);

    guest.submit(Gamepad::default()).unwrap();
    expect_south_button(&mut guest_events, 0);
    let mut buffer = [0u8; size_of::<libc::input_event>()];
    while let Ok(count) = other_events.read(&mut buffer) {
        assert_eq!(count, buffer.len());
        let event = unsafe { buffer.as_ptr().cast::<libc::input_event>().read_unaligned() };
        assert!(!(event.type_ == 1 && event.code == 0x130 && event.value == 0));
    }
    other.submit(Gamepad::default()).unwrap();
    expect_south_button(&mut other_events, 0);
}
