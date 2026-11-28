//! Interface wording that names macOS places: the Keychain, the menu bar, the Dock.

use crate::i18n::t;

/// Where provider keys are kept, for the setup guide.
pub fn keys_stay_note() -> &'static str {
    t("Add a key in Providers, then choose its models in Models. Keys stay in your Keychain.")
}

/// Above the provider list.
pub fn provider_keys_note() -> &'static str {
    t("Keys added here are stored in the macOS Keychain.")
}

/// The action that moves a plaintext key into the credential store.
pub fn move_to_store() -> &'static str {
    t("Move to Keychain")
}

/// Beside a key held in the credential store.
pub fn stored_note() -> &'static str {
    t("Stored in the macOS Keychain, never in a file")
}

/// Beside a key read from openrouter.json.
pub fn plaintext_note() -> &'static str {
    t("Read from openrouter.json in plain text; moving it to the Keychain is safer")
}

/// Beside a provider without a key yet.
pub fn uses_store() -> &'static str {
    t("Uses your macOS Keychain")
}

/// Under the Paste Last shortcut.
pub fn paste_last_hint() -> &'static str {
    t("Pastes the most recent transcript again; also in the menu bar")
}

/// Under the HUD position choice.
pub fn hud_position_note() -> &'static str {
    t("Top or bottom of the visible display area, clear of the Dock.")
}
