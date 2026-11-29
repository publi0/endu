//! The Windows port. Items it does not implement yet come from `fallback`.

pub mod app;
pub mod appearance;
pub mod audio;
pub mod clamshell;
pub mod credentials;
pub mod dictation_hud;
mod endpoint_bus;
pub mod event_tap;
pub mod foreground;
mod hud_paint;
pub mod hud_screen;
pub mod input_state;
mod key_events;
pub mod keyboard;
pub mod keycaps;
pub(crate) mod keymap;
pub mod login_item;
mod overlay;
pub mod paste;
pub mod paste_notice;
pub mod permissions;
pub mod recording_environment;
pub mod status_item;
pub mod text;
pub mod update_check;
mod util;

pub use super::fallback::permission_guide;
