//! Live keyboard state from CoreGraphics event sources.

/// `kCGEventSourceStateHIDSystemState`: the physical keyboard.
const HID_SYSTEM_STATE: u32 = 1;
/// `kCGEventSourceStateCombinedSessionState`: everything the session sees,
/// including assistive and synthetic input.
const COMBINED_SESSION_STATE: u32 = 0;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    safe fn CGEventSourceFlagsState(state_id: u32) -> u64;
    safe fn CGEventSourceKeyState(state_id: u32, key: u16) -> bool;
}

/// Modifier flags of the physical keyboard.
pub fn hid_flags() -> u64 {
    CGEventSourceFlagsState(HID_SYSTEM_STATE)
}

/// Modifier flags as the login session sees them, assistive input included.
pub fn session_flags() -> u64 {
    CGEventSourceFlagsState(COMBINED_SESSION_STATE)
}

/// Whether `code` reads down on the physical keyboard (`hid`) or in the
/// session state.
pub fn key_down(hid: bool, code: u16) -> bool {
    CGEventSourceKeyState(
        if hid {
            HID_SYSTEM_STATE
        } else {
            COMBINED_SESSION_STATE
        },
        code,
    )
}
