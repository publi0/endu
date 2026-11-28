//! The keyboard as Windows reads it right now, in the shortcut machine's
//! codes and flags.

use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

use super::keymap;

fn vk_down(vk: u16) -> bool {
    // SAFETY: Reads the asynchronous key state; no other effect.
    (unsafe { GetAsyncKeyState(i32::from(vk)) } as u16) & 0x8000 != 0
}

/// Windows has one asynchronous key state for physical and injected input,
/// so the device and session reads agree.
pub fn hid_flags() -> u64 {
    keymap::flags_from(vk_down)
}

pub fn session_flags() -> u64 {
    keymap::flags_from(vk_down)
}

pub fn key_down(_hid: bool, code: u16) -> bool {
    keymap::virtual_key(code).is_some_and(|(vk, _)| vk_down(vk))
}
