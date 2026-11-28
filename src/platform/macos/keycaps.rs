//! How macOS labels modifier keys in shortcuts.

use crate::app_settings::{ModifierKey, ModifierSide};

/// Option alone, either side, is the default dictation shortcut.
pub const DICTATION_OPTION_SIDE: ModifierSide = ModifierSide::Either;

/// The keycap a shortcut shows for a modifier.
pub fn modifier_keycap(key: ModifierKey, side: Option<ModifierSide>) -> &'static str {
    let side = side.unwrap_or_default();
    match (key, side) {
        (ModifierKey::Function, _) => "fn",
        (ModifierKey::Control, ModifierSide::Left) => "L⌃",
        (ModifierKey::Control, ModifierSide::Right) => "R⌃",
        (ModifierKey::Control, ModifierSide::Either) => "⌃",
        (ModifierKey::Option, ModifierSide::Left) => "L⌥",
        (ModifierKey::Option, ModifierSide::Right) => "R⌥",
        (ModifierKey::Option, ModifierSide::Either) => "⌥",
        (ModifierKey::Shift, ModifierSide::Left) => "L⇧",
        (ModifierKey::Shift, ModifierSide::Right) => "R⇧",
        (ModifierKey::Shift, ModifierSide::Either) => "⇧",
        (ModifierKey::Command, ModifierSide::Left) => "L⌘",
        (ModifierKey::Command, ModifierSide::Right) => "R⌘",
        (ModifierKey::Command, ModifierSide::Either) => "⌘",
    }
}
