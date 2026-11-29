//! Windows privacy settings. Desktop apps need no grant to observe input or
//! post keys; the microphone has a per-user and a device-wide switch.

use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use super::util;
use crate::onboarding::PermissionState;

const CONSENT_STORE: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";

/// Denied when the device-wide switch, "Microphone access" for this user,
/// or "Let desktop apps access your microphone" is off. Windows has no
/// prompt for desktop apps, so a denial always needs Settings.
pub fn microphone() -> PermissionState {
    let denied = |value: Option<String>| {
        value
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("deny"))
    };
    if denied(util::machine_string(
        HKEY_LOCAL_MACHINE,
        CONSENT_STORE,
        "Value",
    )) || denied(util::user_string(CONSENT_STORE, "Value"))
        || denied(util::user_string(
            &format!(r"{CONSENT_STORE}\NonPackaged"),
            "Value",
        ))
    {
        PermissionState::NeedsSettings
    } else {
        PermissionState::Ready
    }
}

pub fn input_monitoring() -> PermissionState {
    PermissionState::Ready
}

pub fn accessibility() -> PermissionState {
    PermissionState::Ready
}

pub fn request_microphone() {}

pub fn open_permission_settings(permission: &str) {
    if permission == "microphone" {
        util::open_uri("ms-settings:privacy-microphone");
    }
}

/// Windows asks no grant for input observation or synthetic keys.
pub const SYSTEM_GRANTS: bool = false;
