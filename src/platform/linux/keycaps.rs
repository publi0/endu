//! How Linux keyboards label modifier keys in shortcuts.

use crate::app_settings::{ModifierKey, ModifierSide};

/// Left Alt alone is the default dictation shortcut: AltGr presses the right
/// Alt for every character it types on international layouts.
pub const DICTATION_OPTION_SIDE: ModifierSide = ModifierSide::Left;

/// The keycap a shortcut shows for a modifier, as PC/Linux keyboards label
/// them.
pub fn modifier_keycap(key: ModifierKey, side: Option<ModifierSide>) -> &'static str {
    let side = side.unwrap_or_default();
    match (key, side) {
        (ModifierKey::Function, _) => "Fn",
        (ModifierKey::Control, ModifierSide::Left) => "LCtrl",
        (ModifierKey::Control, ModifierSide::Right) => "RCtrl",
        (ModifierKey::Control, ModifierSide::Either) => "Ctrl",
        (ModifierKey::Option, ModifierSide::Left) => "LAlt",
        (ModifierKey::Option, ModifierSide::Right) => "RAlt",
        (ModifierKey::Option, ModifierSide::Either) => "Alt",
        (ModifierKey::Shift, ModifierSide::Left) => "L⇧",
        (ModifierKey::Shift, ModifierSide::Right) => "R⇧",
        (ModifierKey::Shift, ModifierSide::Either) => "⇧",
        (ModifierKey::Command, ModifierSide::Left) => "LSuper",
        (ModifierKey::Command, ModifierSide::Right) => "RSuper",
        (ModifierKey::Command, ModifierSide::Either) => "Super",
    }
}
