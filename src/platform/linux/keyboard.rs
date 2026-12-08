//! Keyboard layout queries on Linux.

use color_eyre::eyre::{Result, bail};

use super::keymap;

/// The shortcut-machine virtual key code that types `character` on a standard
/// Latin keyboard layout.
pub fn key_code_for(character: char) -> Result<u16> {
    let evdev = match character.to_ascii_lowercase() {
        'a' => keymap::KEY_A,
        'b' => keymap::KEY_B,
        'c' => keymap::KEY_C,
        'd' => keymap::KEY_D,
        'e' => keymap::KEY_E,
        'f' => keymap::KEY_F,
        'g' => keymap::KEY_G,
        'h' => keymap::KEY_H,
        'i' => keymap::KEY_I,
        'j' => keymap::KEY_J,
        'k' => keymap::KEY_K,
        'l' => keymap::KEY_L,
        'm' => keymap::KEY_M,
        'n' => keymap::KEY_N,
        'o' => keymap::KEY_O,
        'p' => keymap::KEY_P,
        'q' => keymap::KEY_Q,
        'r' => keymap::KEY_R,
        's' => keymap::KEY_S,
        't' => keymap::KEY_T,
        'u' => keymap::KEY_U,
        'v' => keymap::KEY_V,
        'w' => keymap::KEY_W,
        'x' => keymap::KEY_X,
        'y' => keymap::KEY_Y,
        'z' => keymap::KEY_Z,
        '0' => keymap::KEY_0,
        '1' => keymap::KEY_1,
        '2' => keymap::KEY_2,
        '3' => keymap::KEY_3,
        '4' => keymap::KEY_4,
        '5' => keymap::KEY_5,
        '6' => keymap::KEY_6,
        '7' => keymap::KEY_7,
        '8' => keymap::KEY_8,
        '9' => keymap::KEY_9,
        ' ' => keymap::KEY_SPACE,
        _ => bail!("no key mapping for {character:?} on Linux"),
    };
    Ok(keymap::mac_code(evdev))
}

pub fn initialize_layout() -> Result<()> {
    Ok(())
}

pub fn observe_layout_changes() {}
