//! Linux permissions. Desktop apps need no macOS-style TCC prompts for
//! microphone or paste; global shortcut capture via `/dev/input/event*`
//! requires membership in the `input` group.

use std::fs;

use crate::onboarding::PermissionState;

pub const SYSTEM_GRANTS: bool = false;

pub fn microphone() -> PermissionState {
    PermissionState::Ready
}

/// Ready when `/dev/input/event*` is readable (evdev), when X11 XInput2 is
/// available (rootless Xorg), or on Wayland (where rootless users trigger
/// dictation via `endu toggle` bound to a GNOME Custom Shortcut).
pub fn input_monitoring() -> PermissionState {
    if cfg!(test) {
        return PermissionState::Ready;
    }
    if !super::util::is_wayland() && super::x11::has_display() {
        return PermissionState::Ready;
    }
    if super::util::is_wayland() {
        return PermissionState::Ready;
    }
    let readable = fs::read_dir("/dev/input")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("event"))
        })
        .any(|entry| fs::File::open(entry.path()).is_ok());
    if readable {
        PermissionState::Ready
    } else {
        PermissionState::NeedsSettings
    }
}

pub fn accessibility() -> PermissionState {
    PermissionState::Ready
}

pub fn request_microphone() {}

pub fn open_permission_settings(_permission: &str) {}
