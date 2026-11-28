//! Operating-system services the portable core needs, behind one API.
//!
//! `macos` holds the shipped implementation. Every other target gets
//! `fallback`, which declares the same API with conservative behaviour so the
//! core compiles and its tests run there; a port replaces it with a real
//! `windows` or `linux` module exposing the same items. Subsystems that are
//! still macOS-only as a whole (event tap, CoreAudio capture, paste, HUD, menu
//! bar item) stay in their own modules until they get a second
//! implementation, then move behind this boundary.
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
    hud_screen, input_state, keyboard, login_item, overlay_visibility, paste, paste_notice,
    permission_guide, permissions, recording_environment, status_item, update_check,
};

#[cfg(not(target_os = "macos"))]
mod fallback;
#[cfg(not(target_os = "macos"))]
pub use fallback::{
    app, appearance, audio, clamshell, credentials, dictation_hud, event_tap, foreground,
    hud_screen, input_state, keyboard, login_item, paste, paste_notice, permission_guide,
    permissions, recording_environment, status_item, update_check,
};
