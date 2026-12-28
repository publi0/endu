//! Operating-system services the portable core needs, behind one API.
//!
//! `macos` and `linux` hold the native implementations (`linux` takes any
//! unimplemented items from `fallback`). `fallback` declares the whole API
//! with conservative behaviour so any other target still compiles.
//!
//! `fs`, `locale` and `time` are small enough to keep their per-OS branches
//! side by side.

pub mod fs;
pub mod locale;
pub mod time;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{
    app, appearance, audio, clamshell, credentials, dictation_hud, event_tap, foreground,
    hud_screen, input_state, keyboard, keycaps, login_item, overlay_visibility, paste,
    paste_notice, permission_guide, permissions, recording_environment, status_item, text,
    update_check,
};

#[cfg(not(target_os = "macos"))]
mod fallback;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::util;
#[cfg(target_os = "linux")]
pub use linux::{
    app, appearance, audio, clamshell, control_socket, credentials, dictation_hud, event_tap,
    foreground, hud_screen, input_state, keyboard, keycaps, login_item, paste, paste_notice,
    permission_guide, permissions, recording_environment, status_item, text, update_check,
};
// Pure Linux parsers, HUD/tray rasterizers, and evdev key translation; check them on every test run.
#[cfg(all(test, not(target_os = "linux")))]
#[path = "linux"]
#[allow(dead_code)]
mod linux_pure {
    mod hud_paint;
    mod input_catalog;
    mod key_events;
    pub(crate) mod keymap;
    mod parsers;
    mod tray_icon;
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use fallback::{
    app, appearance, audio, clamshell, credentials, dictation_hud, event_tap, foreground,
    hud_screen, input_state, keyboard, keycaps, login_item, paste, paste_notice, permission_guide,
    permissions, recording_environment, status_item, text, update_check,
};
