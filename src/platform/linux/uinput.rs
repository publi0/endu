//! Native Linux `/dev/uinput` virtual keyboard for sending `Ctrl+V` and
//! `Return` on Wayland compositors that do not implement
//! `zwp_virtual_keyboard_v1` (notably GNOME/Mutter on RHEL 9).
//!
//! Creates a single virtual keyboard lazily on first use (`"Endu Virtual
//! Keyboard"`, ignored by our own `evdev` reader) so subsequent posts have
//! zero device-setup latency.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use super::key_events::EV_KEY;
use super::keymap::{KEY_ENTER, KEY_LEFTCTRL, KEY_V};

const EV_SYN: u16 = 0x00;
const SYN_REPORT: u16 = 0x00;
const BUS_VIRTUAL: u16 = 0x06;

// Linux uinput ioctl numbers (`linux/uinput.h`, x86_64 / arm64).
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;

const DEVICE_NAME: &[u8] = b"Endu Virtual Keyboard";

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    kind: u16,
    code: u16,
    value: i32,
}

struct VirtualKeyboard {
    file: File,
}

impl VirtualKeyboard {
    fn open() -> Option<Self> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uinput")
            .ok()?;
        let fd = file.as_raw_fd();
        // SAFETY: Configures standard uinput event and key capabilities on
        // the descriptor opened above.
        unsafe {
            if libc::ioctl(fd, UI_SET_EVBIT as _, libc::c_int::from(EV_KEY)) < 0
                || libc::ioctl(fd, UI_SET_EVBIT as _, libc::c_int::from(EV_SYN)) < 0
                || libc::ioctl(fd, UI_SET_KEYBIT as _, libc::c_int::from(KEY_LEFTCTRL)) < 0
                || libc::ioctl(fd, UI_SET_KEYBIT as _, libc::c_int::from(KEY_V)) < 0
                || libc::ioctl(fd, UI_SET_KEYBIT as _, libc::c_int::from(KEY_ENTER)) < 0
            {
                return None;
            }
            let mut setup = UinputSetup {
                id: InputId {
                    bustype: BUS_VIRTUAL,
                    vendor: 0x1234,
                    product: 0x5678,
                    version: 1,
                },
                name: [0u8; 80],
                ff_effects_max: 0,
            };
            setup.name[..DEVICE_NAME.len()].copy_from_slice(DEVICE_NAME);
            if libc::ioctl(fd, UI_DEV_SETUP as _, &setup) < 0
                || libc::ioctl(fd, UI_DEV_CREATE as _) < 0
            {
                return None;
            }
        }
        // Give udev/libinput a moment to attach the new virtual keyboard once.
        thread::sleep(Duration::from_millis(80));
        Some(Self { file })
    }

    fn emit(&mut self, kind: u16, code: u16, value: i32) -> bool {
        let event = RawInputEvent {
            tv_sec: 0,
            tv_usec: 0,
            kind,
            code,
            value,
        };
        // SAFETY: `event` is a plain `#[repr(C)]` struct with no padding UB.
        let bytes = unsafe {
            std::slice::from_raw_parts((&raw const event).cast::<u8>(), size_of::<RawInputEvent>())
        };
        self.file.write_all(bytes).is_ok()
    }

    fn sync(&mut self) -> bool {
        self.emit(EV_SYN, SYN_REPORT, 0)
    }

    fn send_ctrl_v(&mut self) -> bool {
        if !self.emit(EV_KEY, KEY_LEFTCTRL, 1) || !self.sync() {
            return false;
        }
        thread::sleep(Duration::from_millis(8));
        let v_down = self.emit(EV_KEY, KEY_V, 1) && self.sync();
        if v_down {
            thread::sleep(Duration::from_millis(8));
        }
        // Always release both keys with spacing and without short-circuiting so
        // Ctrl never remains stuck on the virtual device after a partial write.
        let v_up = !v_down || (self.emit(EV_KEY, KEY_V, 0) & self.sync());
        thread::sleep(Duration::from_millis(8));
        let ctrl_up = self.emit(EV_KEY, KEY_LEFTCTRL, 0) & self.sync();
        v_down && v_up && ctrl_up
    }

    fn send_return(&mut self) -> bool {
        if !self.emit(EV_KEY, KEY_ENTER, 1) || !self.sync() {
            return false;
        }
        thread::sleep(Duration::from_millis(8));
        self.emit(EV_KEY, KEY_ENTER, 0) & self.sync()
    }
}

impl Drop for VirtualKeyboard {
    fn drop(&mut self) {
        // SAFETY: Destroys the virtual device created by this struct.
        unsafe {
            let _ = libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY as _);
        }
    }
}

static KEYBOARD: Mutex<Option<VirtualKeyboard>> = Mutex::new(None);

fn with_keyboard(f: impl FnOnce(&mut VirtualKeyboard) -> bool) -> bool {
    let Ok(mut guard) = KEYBOARD.lock() else {
        return false;
    };
    if guard.is_none() {
        *guard = VirtualKeyboard::open();
    }
    let Some(keyboard) = guard.as_mut() else {
        return false;
    };
    f(keyboard)
}

/// Pre-opens the virtual keyboard on a background thread so Mutter/libinput
/// attaches it before the first dictation finishes.
pub fn warm_up() {
    let _ = std::thread::Builder::new()
        .name("endu-uinput-warmup".into())
        .spawn(|| {
            let _ = with_keyboard(|_| true);
        });
}

pub fn send_ctrl_v() -> bool {
    with_keyboard(VirtualKeyboard::send_ctrl_v)
}

pub fn send_return() -> bool {
    with_keyboard(VirtualKeyboard::send_return)
}
