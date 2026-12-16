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
use super::keymap::{KEY_ENTER, KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_V};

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
                || libc::ioctl(fd, UI_SET_KEYBIT as _, libc::c_int::from(KEY_LEFTSHIFT)) < 0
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

    fn send_paste(&mut self, with_shift: bool) -> bool {
        let ctrl_emitted = self.emit(EV_KEY, KEY_LEFTCTRL, 1);
        let ctrl_synced = ctrl_emitted && self.sync();
        if !ctrl_emitted {
            return false;
        }
        let mut shift_emitted = false;
        let mut shift_synced = !with_shift;
        let mut v_emitted = false;
        let mut v_synced = false;

        if ctrl_synced {
            thread::sleep(Duration::from_millis(8));
            if with_shift {
                shift_emitted = self.emit(EV_KEY, KEY_LEFTSHIFT, 1);
                shift_synced = shift_emitted && self.sync();
                if shift_synced {
                    thread::sleep(Duration::from_millis(8));
                }
            }
            if shift_synced {
                v_emitted = self.emit(EV_KEY, KEY_V, 1);
                v_synced = v_emitted && self.sync();
                if v_synced {
                    thread::sleep(Duration::from_millis(8));
                }
            }
        }

        // Always emit releases for every key whose press write succeeded, even
        // if a sync failed, so no key stays stuck on the virtual device.
        let v_up = !v_emitted || (self.emit(EV_KEY, KEY_V, 0) & self.sync());
        if v_emitted {
            thread::sleep(Duration::from_millis(8));
        }
        let shift_up = !shift_emitted || (self.emit(EV_KEY, KEY_LEFTSHIFT, 0) & self.sync());
        if shift_emitted {
            thread::sleep(Duration::from_millis(8));
        }
        let ctrl_up = self.emit(EV_KEY, KEY_LEFTCTRL, 0) & self.sync();
        ctrl_synced && shift_synced && v_synced && v_up && shift_up && ctrl_up
    }

    fn send_return(&mut self) -> bool {
        let emitted = self.emit(EV_KEY, KEY_ENTER, 1);
        if !emitted {
            return false;
        }
        let synced = self.sync();
        if synced {
            thread::sleep(Duration::from_millis(8));
        }
        let released = self.emit(EV_KEY, KEY_ENTER, 0) & self.sync();
        synced && released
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
    let ok = f(keyboard);
    if !ok {
        // Destroy and clear the virtual keyboard on any write failure so a
        // partially written press can never remain latched across later posts.
        *guard = None;
    }
    ok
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

pub fn send_paste(with_shift: bool) -> bool {
    with_keyboard(|kb| kb.send_paste(with_shift))
}

pub fn send_return() -> bool {
    with_keyboard(VirtualKeyboard::send_return)
}
