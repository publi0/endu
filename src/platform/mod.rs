//! Operating-system services the portable core needs, behind one API.
//!
//! `macos` holds the shipped implementation and `windows` the port in
//! progress, which takes the items it has not implemented yet from
//! `fallback`. `fallback` declares the whole API with conservative behaviour
//! so every other target compiles and its tests run there.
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

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::{
    app, appearance, audio, clamshell, credentials, dictation_hud, event_tap, foreground,
    hud_screen, input_state, keyboard, keycaps, login_item, paste, paste_notice, permission_guide,
    permissions, recording_environment, status_item, text, update_check,
};
// The key translation is pure; check it on every test run.
#[cfg(all(test, not(target_os = "windows")))]
#[path = "windows"]
#[allow(dead_code)]
mod windows_pure {
    mod endpoint_bus;
    mod hud_paint;
    mod key_events;
    pub(crate) mod keymap;
}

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
// Pure Linux parsers and evdev key translation; check them on every test run.
#[cfg(all(test, not(target_os = "linux")))]
#[path = "linux"]
#[allow(dead_code)]
mod linux_pure {
    mod key_events;
    pub(crate) mod keymap;
    mod parsers;
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub use fallback::{
    app, appearance, audio, clamshell, credentials, dictation_hud, event_tap, foreground,
    hud_screen, input_state, keyboard, keycaps, login_item, paste, paste_notice, permission_guide,
    permissions, recording_environment, status_item, text, update_check,
};
