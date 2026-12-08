//! Interface wording that names Linux places: system keyring, tray, panels.

use crate::i18n::t;

/// Where provider keys are kept, for the setup guide.
pub fn keys_stay_note() -> &'static str {
    t("Add a key in Providers, then choose its models in Models. Keys stay in the system keyring.")
}

/// Above the provider list.
pub fn provider_keys_note() -> &'static str {
    t("Keys added here are stored in the system keyring.")
}

/// The action that moves a plaintext key into the credential store.
pub fn move_to_store() -> &'static str {
    t("Move to system keyring")
}

/// Beside a key held in the credential store.
pub fn stored_note() -> &'static str {
    t("Stored in the system keyring, never in a file")
}

/// Beside a key read from openrouter.json.
pub fn plaintext_note() -> &'static str {
    t("Read from openrouter.json in plain text; moving it to the system keyring is safer")
}

/// Beside a provider without a key yet.
pub fn uses_store() -> &'static str {
    t("Uses the system keyring")
}

/// Under the Paste Last shortcut.
pub fn paste_last_hint() -> &'static str {
    t("Pastes the most recent transcript again; also in the tray menu")
}

/// Under the HUD position choice.
pub fn hud_position_note() -> &'static str {
    t("Top or bottom of the visible display area, clear of panels.")
}
