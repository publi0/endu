//! Linux evdev key codes (`linux/input-event-codes.h`) in the shortcut
//! machine's vocabulary: macOS virtual key codes and `CGEventFlags` bits
//! (`suppression`). Pure tables, so the macOS test run checks them too.

use crate::app_settings::{
    COMMAND_KEY_MASK, CONTROL_KEY_MASK, LEFT_COMMAND_MASK, LEFT_CONTROL_MASK, LEFT_OPTION_MASK,
    LEFT_SHIFT_MASK, OPTION_KEY_MASK, RIGHT_COMMAND_MASK, RIGHT_CONTROL_MASK, RIGHT_OPTION_MASK,
    RIGHT_SHIFT_MASK, SHIFT_KEY_MASK,
};

// Standard Linux evdev key codes (from linux/input-event-codes.h).
pub const KEY_ESC: u16 = 1;
pub const KEY_1: u16 = 2;
pub const KEY_2: u16 = 3;
pub const KEY_3: u16 = 4;
pub const KEY_4: u16 = 5;
pub const KEY_5: u16 = 6;
pub const KEY_6: u16 = 7;
pub const KEY_7: u16 = 8;
pub const KEY_8: u16 = 9;
pub const KEY_9: u16 = 10;
pub const KEY_0: u16 = 11;
pub const KEY_MINUS: u16 = 12;
pub const KEY_EQUAL: u16 = 13;
pub const KEY_BACKSPACE: u16 = 14;
pub const KEY_TAB: u16 = 15;
pub const KEY_Q: u16 = 16;
pub const KEY_W: u16 = 17;
pub const KEY_E: u16 = 18;
pub const KEY_R: u16 = 19;
pub const KEY_T: u16 = 20;
pub const KEY_Y: u16 = 21;
pub const KEY_U: u16 = 22;
pub const KEY_I: u16 = 23;
pub const KEY_O: u16 = 24;
pub const KEY_P: u16 = 25;
pub const KEY_LEFTBRACE: u16 = 26;
pub const KEY_RIGHTBRACE: u16 = 27;
pub const KEY_ENTER: u16 = 28;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_A: u16 = 30;
pub const KEY_S: u16 = 31;
pub const KEY_D: u16 = 32;
pub const KEY_F: u16 = 33;
pub const KEY_G: u16 = 34;
pub const KEY_H: u16 = 35;
pub const KEY_J: u16 = 36;
pub const KEY_K: u16 = 37;
pub const KEY_L: u16 = 38;
pub const KEY_SEMICOLON: u16 = 39;
pub const KEY_APOSTROPHE: u16 = 40;
pub const KEY_GRAVE: u16 = 41;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_BACKSLASH: u16 = 43;
pub const KEY_Z: u16 = 44;
pub const KEY_X: u16 = 45;
pub const KEY_C: u16 = 46;
pub const KEY_V: u16 = 47;
pub const KEY_B: u16 = 48;
pub const KEY_N: u16 = 49;
pub const KEY_M: u16 = 50;
pub const KEY_COMMA: u16 = 51;
pub const KEY_DOT: u16 = 52;
pub const KEY_SLASH: u16 = 53;
pub const KEY_RIGHTSHIFT: u16 = 54;
pub const KEY_KPASTERISK: u16 = 55;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_SPACE: u16 = 57;
pub const KEY_CAPSLOCK: u16 = 58;
pub const KEY_F1: u16 = 59;
pub const KEY_F2: u16 = 60;
pub const KEY_F3: u16 = 61;
pub const KEY_F4: u16 = 62;
pub const KEY_F5: u16 = 63;
pub const KEY_F6: u16 = 64;
pub const KEY_F7: u16 = 65;
pub const KEY_F8: u16 = 66;
pub const KEY_F9: u16 = 67;
pub const KEY_F10: u16 = 68;
pub const KEY_NUMLOCK: u16 = 69;
pub const KEY_KP7: u16 = 71;
pub const KEY_KP8: u16 = 72;
pub const KEY_KP9: u16 = 73;
pub const KEY_KPMINUS: u16 = 74;
pub const KEY_KP4: u16 = 75;
pub const KEY_KP5: u16 = 76;
pub const KEY_KP6: u16 = 77;
pub const KEY_KPPLUS: u16 = 78;
pub const KEY_KP1: u16 = 79;
pub const KEY_KP2: u16 = 80;
pub const KEY_KP3: u16 = 81;
pub const KEY_KP0: u16 = 82;
pub const KEY_KPDOT: u16 = 83;
pub const KEY_102ND: u16 = 86;
pub const KEY_F11: u16 = 87;
pub const KEY_F12: u16 = 88;
pub const KEY_KPENTER: u16 = 96;
pub const KEY_RIGHTCTRL: u16 = 97;
pub const KEY_KPSLASH: u16 = 98;
pub const KEY_RIGHTALT: u16 = 100;
pub const KEY_HOME: u16 = 102;
pub const KEY_UP: u16 = 103;
pub const KEY_PAGEUP: u16 = 104;
pub const KEY_LEFT: u16 = 105;
pub const KEY_RIGHT: u16 = 106;
pub const KEY_END: u16 = 107;
pub const KEY_DOWN: u16 = 108;
pub const KEY_PAGEDOWN: u16 = 109;
pub const KEY_INSERT: u16 = 110;
pub const KEY_DELETE: u16 = 111;
pub const KEY_MUTE: u16 = 113;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_LEFTMETA: u16 = 125;
pub const KEY_RIGHTMETA: u16 = 126;
pub const KEY_F13: u16 = 183;
pub const KEY_F14: u16 = 184;
pub const KEY_F15: u16 = 185;
pub const KEY_F16: u16 = 186;
pub const KEY_F17: u16 = 187;
pub const KEY_F18: u16 = 188;
pub const KEY_F19: u16 = 189;
pub const KEY_F20: u16 = 190;

/// Codes at and above this are Linux evdev keys with no macOS code.
pub const UNMAPPED_BASE: u16 = 0x1000;

/// The modifier keys, each with the flags it holds.
const MODIFIERS: [(u16, u64); 8] = [
    (KEY_LEFTSHIFT, SHIFT_KEY_MASK | LEFT_SHIFT_MASK),
    (KEY_RIGHTSHIFT, SHIFT_KEY_MASK | RIGHT_SHIFT_MASK),
    (KEY_LEFTCTRL, CONTROL_KEY_MASK | LEFT_CONTROL_MASK),
    (KEY_RIGHTCTRL, CONTROL_KEY_MASK | RIGHT_CONTROL_MASK),
    (KEY_LEFTALT, OPTION_KEY_MASK | LEFT_OPTION_MASK),
    (KEY_RIGHTALT, OPTION_KEY_MASK | RIGHT_OPTION_MASK),
    (KEY_LEFTMETA, COMMAND_KEY_MASK | LEFT_COMMAND_MASK),
    (KEY_RIGHTMETA, COMMAND_KEY_MASK | RIGHT_COMMAND_MASK),
];

/// Pairs of `(evdev_code, mac_code)`.
const KEY_MAP: [(u16, u16); 112] = [
    (KEY_A, 0),
    (KEY_S, 1),
    (KEY_D, 2),
    (KEY_F, 3),
    (KEY_H, 4),
    (KEY_G, 5),
    (KEY_Z, 6),
    (KEY_X, 7),
    (KEY_C, 8),
    (KEY_V, 9),
    (KEY_102ND, 10),
    (KEY_B, 11),
    (KEY_Q, 12),
    (KEY_W, 13),
    (KEY_E, 14),
    (KEY_R, 15),
    (KEY_Y, 16),
    (KEY_T, 17),
    (KEY_1, 18),
    (KEY_2, 19),
    (KEY_3, 20),
    (KEY_4, 21),
    (KEY_6, 22),
    (KEY_5, 23),
    (KEY_EQUAL, 24),
    (KEY_9, 25),
    (KEY_7, 26),
    (KEY_MINUS, 27),
    (KEY_8, 28),
    (KEY_0, 29),
    (KEY_RIGHTBRACE, 30),
    (KEY_O, 31),
    (KEY_U, 32),
    (KEY_LEFTBRACE, 33),
    (KEY_I, 34),
    (KEY_P, 35),
    (KEY_ENTER, 36),
    (KEY_L, 37),
    (KEY_J, 38),
    (KEY_APOSTROPHE, 39),
    (KEY_K, 40),
    (KEY_SEMICOLON, 41),
    (KEY_BACKSLASH, 42),
    (KEY_COMMA, 43),
    (KEY_SLASH, 44),
    (KEY_N, 45),
    (KEY_M, 46),
    (KEY_DOT, 47),
    (KEY_TAB, 48),
    (KEY_SPACE, 49),
    (KEY_GRAVE, 50),
    (KEY_BACKSPACE, 51),
    (KEY_ESC, 53),
    (KEY_RIGHTMETA, 54),
    (KEY_LEFTMETA, 55),
    (KEY_LEFTSHIFT, 56),
    (KEY_CAPSLOCK, 57),
    (KEY_LEFTALT, 58),
    (KEY_LEFTCTRL, 59),
    (KEY_RIGHTSHIFT, 60),
    (KEY_RIGHTALT, 61),
    (KEY_RIGHTCTRL, 62),
    (KEY_F17, 64),
    (KEY_KPDOT, 65),
    (KEY_KPASTERISK, 67),
    (KEY_KPPLUS, 69),
    (KEY_NUMLOCK, 71),
    (KEY_VOLUMEUP, 72),
    (KEY_VOLUMEDOWN, 73),
    (KEY_MUTE, 74),
    (KEY_KPSLASH, 75),
    (KEY_KPENTER, 76),
    (KEY_KPMINUS, 78),
    (KEY_F18, 79),
    (KEY_F19, 80),
    (KEY_KP0, 82),
    (KEY_KP1, 83),
    (KEY_KP2, 84),
    (KEY_KP3, 85),
    (KEY_KP4, 86),
    (KEY_KP5, 87),
    (KEY_KP6, 88),
    (KEY_KP7, 89),
    (KEY_F20, 90),
    (KEY_KP8, 91),
    (KEY_KP9, 92),
    (KEY_F5, 96),
    (KEY_F6, 97),
    (KEY_F7, 98),
    (KEY_F3, 99),
    (KEY_F8, 100),
    (KEY_F9, 101),
    (KEY_F11, 103),
    (KEY_F13, 105),
    (KEY_F16, 106),
    (KEY_F14, 107),
    (KEY_F10, 109),
    (KEY_F12, 111),
    (KEY_F15, 113),
    (KEY_INSERT, 114),
    (KEY_HOME, 115),
    (KEY_PAGEUP, 116),
    (KEY_DELETE, 117),
    (KEY_F4, 118),
    (KEY_END, 119),
    (KEY_F2, 120),
    (KEY_PAGEDOWN, 121),
    (KEY_F1, 122),
    (KEY_LEFT, 123),
    (KEY_RIGHT, 124),
    (KEY_DOWN, 125),
    (KEY_UP, 126),
];

/// The flags a sided modifier key holds, or `None` for any other key.
pub fn modifier_flags(evdev: u16) -> Option<u64> {
    MODIFIERS
        .iter()
        .find(|(code, _)| *code == evdev)
        .map(|(_, flags)| *flags)
}

/// Combined flags for the sided modifier keys `down` reads as held.
pub fn flags_from(down: impl Fn(u16) -> bool) -> u64 {
    MODIFIERS
        .iter()
        .filter(|(code, _)| down(*code))
        .fold(0, |flags, (_, bits)| flags | bits)
}

/// The shortcut machine's key code for a Linux evdev key code.
pub fn mac_code(evdev: u16) -> u16 {
    KEY_MAP
        .iter()
        .find(|(linux, _)| *linux == evdev)
        .map(|(_, mac)| *mac)
        .unwrap_or(UNMAPPED_BASE.saturating_add(evdev))
}

/// The Linux evdev key code for a shortcut-machine key code.
pub fn evdev_code(mac: u16) -> Option<u16> {
    if mac >= UNMAPPED_BASE {
        return Some(mac - UNMAPPED_BASE);
    }
    KEY_MAP
        .iter()
        .find(|(_, mapped)| *mapped == mac)
        .map(|(linux, _)| *linux)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suppression::{ESCAPE_KEY_CODE, KEYPAD_ENTER_KEY_CODE, RETURN_KEY_CODE};

    #[test]
    fn keys_the_shortcut_machine_names_map_to_their_macos_codes() {
        assert_eq!(mac_code(KEY_ESC), ESCAPE_KEY_CODE);
        assert_eq!(mac_code(KEY_ENTER), RETURN_KEY_CODE);
        assert_eq!(mac_code(KEY_KPENTER), KEYPAD_ENTER_KEY_CODE);
        assert_eq!(mac_code(KEY_V), 9);
        assert_eq!(mac_code(KEY_A), 0);
        assert_eq!(mac_code(KEY_Z), 6);
        assert_eq!(mac_code(KEY_SPACE), 49);
        assert_eq!(mac_code(KEY_F1), 122);
        assert_eq!(mac_code(KEY_F20), 90);
    }

    #[test]
    fn every_mapped_key_has_a_unique_code_and_round_trips() {
        let mut seen_linux = std::collections::HashSet::new();
        let mut seen_mac = std::collections::HashSet::new();
        for (linux, mac) in KEY_MAP {
            assert!(seen_linux.insert(linux), "duplicate evdev key {linux}");
            assert!(seen_mac.insert(mac), "duplicate mac key {mac}");
            assert_eq!(mac_code(linux), mac);
            assert_eq!(evdev_code(mac), Some(linux));
        }
    }

    #[test]
    fn unmapped_keys_round_trip_above_unmapped_base() {
        let code = mac_code(240);
        assert!(code >= UNMAPPED_BASE);
        assert_eq!(evdev_code(code), Some(240));
    }

    #[test]
    fn sided_modifiers_set_device_bits() {
        let flags = flags_from(|code| matches!(code, KEY_LEFTALT | KEY_RIGHTSHIFT));
        assert_eq!(
            flags,
            OPTION_KEY_MASK | LEFT_OPTION_MASK | SHIFT_KEY_MASK | RIGHT_SHIFT_MASK
        );
        assert_eq!(modifier_flags(KEY_SPACE), None);
    }
}
