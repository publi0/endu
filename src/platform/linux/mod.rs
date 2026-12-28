//! The Linux port (X11 and Wayland). Items not yet wired natively fall back
//! conservatively through `super::fallback`.

pub mod app;
pub mod appearance;
pub mod audio;
pub mod clamshell;
pub mod control_socket;
pub mod credentials;
pub mod dictation_hud;
pub mod event_tap;
pub mod foreground;
mod hud_paint;
pub mod hud_screen;
mod input_catalog;
pub mod input_state;
mod key_events;
pub mod keyboard;
pub mod keycaps;
pub(crate) mod keymap;
pub mod login_item;
mod parsers;
pub mod paste;
pub mod paste_notice;
pub mod permissions;
pub mod recording_environment;
pub mod session_lock;
pub mod status_item;
pub mod text;
mod tray_icon;
mod uinput;
pub mod update_check;
pub(crate) mod util;
pub mod x11;

pub use super::fallback::permission_guide;
