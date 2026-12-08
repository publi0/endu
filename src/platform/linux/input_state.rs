//! Atomic snapshot of modifier flags and pressed keys maintained by the
//! Linux `evdev` input monitor.

use std::sync::atomic::{AtomicU64, Ordering};

use super::keymap;

static FLAGS: AtomicU64 = AtomicU64::new(0);
/// Bitset covering evdev key codes `0..512` (all standard keyboard keys).
static KEYS: [AtomicU64; 8] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

pub(crate) fn update(flags: u64, pressed_evdev: &[u16]) {
    FLAGS.store(flags, Ordering::Release);
    let mut words = [0u64; 8];
    for &code in pressed_evdev {
        let idx = usize::from(code);
        if idx < 512 {
            words[idx / 64] |= 1u64 << (idx % 64);
        }
    }
    for (slot, word) in KEYS.iter().zip(words) {
        slot.store(word, Ordering::Release);
    }
}

pub(crate) fn clear() {
    update(0, &[]);
}

pub fn hid_flags() -> u64 {
    FLAGS.load(Ordering::Acquire)
}

pub fn session_flags() -> u64 {
    hid_flags()
}

pub fn key_down(_hid: bool, code: u16) -> bool {
    let Some(evdev) = keymap::evdev_code(code) else {
        return false;
    };
    let idx = usize::from(evdev);
    if idx >= 512 {
        return false;
    }
    (KEYS[idx / 64].load(Ordering::Acquire) & (1u64 << (idx % 64))) != 0
}
