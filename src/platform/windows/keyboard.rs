//! The keyboard layout on Windows. Virtual keys already follow the active
//! layout, so there is nothing to cache or observe.

use color_eyre::eyre::{Result, bail};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, VkKeyScanExW};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::keymap;

/// `dwExtraInfo` on every event Endu injects, so its own hook skips them.
pub const SYNTHETIC_EVENT_MARKER: usize = 0x0056_4f49_4345;

fn scan_foreground_key(unit: u16) -> i16 {
    // SAFETY: Queries the foreground thread's keyboard layout, falling back
    // to the calling thread's layout when no foreground window exists.
    unsafe {
        let window = GetForegroundWindow();
        let thread = if window.is_invalid() {
            0
        } else {
            GetWindowThreadProcessId(window, None)
        };
        VkKeyScanExW(unit, GetKeyboardLayout(thread))
    }
}

/// The virtual key code that types `character` on the active layout.
pub fn key_code_for(character: char) -> Result<u16> {
    let mut units = [0u16; 2];
    let [unit] = character.encode_utf16(&mut units) else {
        bail!("{character:?} needs more than one UTF-16 unit");
    };
    let scan = scan_foreground_key(*unit);
    if scan == -1 {
        bail!("no key types {character:?} on the current keyboard layout");
    }
    Ok(keymap::mac_code((scan as u16) & 0xFF, false))
}

pub fn initialize_layout() -> Result<()> {
    Ok(())
}

pub fn observe_layout_changes() {}

/// The virtual key `character` types on the foreground layout, for posting it.
pub(crate) fn virtual_key_for(character: char) -> Option<u16> {
    let mut units = [0u16; 2];
    let [unit] = character.encode_utf16(&mut units) else {
        return None;
    };
    let scan = scan_foreground_key(*unit);
    (scan != -1).then_some((scan as u16) & 0xFF)
}
