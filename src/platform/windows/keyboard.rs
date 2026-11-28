//! The keyboard layout on Windows. Virtual keys already follow the active
//! layout, so there is nothing to cache or observe.

use color_eyre::eyre::{Result, bail};
use windows::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW;

use super::keymap;

/// `dwExtraInfo` on every event Endu injects, so its own hook skips them.
pub const SYNTHETIC_EVENT_MARKER: usize = 0x0056_4f49_4345;

/// The virtual key code that types `character` on the current layout.
pub fn key_code_for(character: char) -> Result<u16> {
    let mut units = [0u16; 2];
    let [unit] = character.encode_utf16(&mut units) else {
        bail!("{character:?} needs more than one UTF-16 unit");
    };
    // SAFETY: A pure layout query for the calling thread's layout.
    let scan = unsafe { VkKeyScanW(*unit) };
    if scan == -1 {
        bail!("no key types {character:?} on the current keyboard layout");
    }
    Ok(keymap::mac_code((scan as u16) & 0xFF, false))
}

pub fn initialize_layout() -> Result<()> {
    Ok(())
}

pub fn observe_layout_changes() {}

/// The virtual key `character` types on the current layout, for posting it.
pub(crate) fn virtual_key_for(character: char) -> Option<u16> {
    let mut units = [0u16; 2];
    let [unit] = character.encode_utf16(&mut units) else {
        return None;
    };
    // SAFETY: A pure layout query.
    let scan = unsafe { VkKeyScanW(*unit) };
    (scan != -1).then_some((scan as u16) & 0xFF)
}
