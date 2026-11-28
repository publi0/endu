//! The keyboard as Windows reads it right now, in the shortcut machine's
//! codes and flags.

use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

use super::keymap;

/// Virtual keys held whose press the hook withheld: Windows' key state never
/// saw them go down, but they are down.
static WITHHELD: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) fn set_withheld(keys: &[u16]) {
    let mut words = [0u64; 4];
    for vk in keys {
        if let Some(word) = words.get_mut(usize::from(*vk / 64)) {
            *word |= 1 << (vk % 64);
        }
    }
    for (slot, word) in WITHHELD.iter().zip(words) {
        slot.store(word, Ordering::Release);
    }
}

fn withheld(vk: u16) -> bool {
    WITHHELD
        .get(usize::from(vk / 64))
        .is_some_and(|word| word.load(Ordering::Acquire) & (1 << (vk % 64)) != 0)
}

/// Windows' asynchronous state of `vk`, which lags the hook by the event
/// being handled.
pub(crate) fn vk_down(vk: u16) -> bool {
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
    keymap::virtual_key(code).is_some_and(|(vk, _)| vk_down(vk) || withheld(vk))
}
