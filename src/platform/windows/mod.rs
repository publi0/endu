//! The Windows port. Items it does not implement yet come from `fallback`.

pub mod app;
pub mod appearance;
pub mod audio;
pub mod credentials;
pub mod event_tap;
pub mod foreground;
pub mod input_state;
mod key_events;
pub mod keyboard;
pub mod keycaps;
pub(crate) mod keymap;
pub mod login_item;
pub mod paste;
pub mod permissions;
pub mod recording_environment;
pub mod status_item;
mod util;

pub use super::fallback::{
    clamshell, dictation_hud, hud_screen, paste_notice, permission_guide, update_check,
};
