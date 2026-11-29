//! Windows virtual keys in the shortcut machine's vocabulary: macOS virtual
//! key codes and `CGEventFlags` bits (`suppression`). Pure tables, so the
//! macOS test run checks them too.
//!
//! Letters, digits and punctuation map by virtual key, which Windows already
//! resolves through the active layout, so a recorded "V" and the hook's V
//! agree on every layout. Keys macOS has no code for get `UNMAPPED_BASE`
//! plus the virtual key: still distinct, still typing, never a macOS key.

use crate::app_settings::{
    COMMAND_KEY_MASK, CONTROL_KEY_MASK, LEFT_COMMAND_MASK, LEFT_CONTROL_MASK, LEFT_OPTION_MASK,
    LEFT_SHIFT_MASK, OPTION_KEY_MASK, RIGHT_COMMAND_MASK, RIGHT_CONTROL_MASK, RIGHT_OPTION_MASK,
    RIGHT_SHIFT_MASK, SHIFT_KEY_MASK,
};

pub const VK_BACK: u16 = 0x08;
pub const VK_TAB: u16 = 0x09;
pub const VK_CLEAR: u16 = 0x0C;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_CAPITAL: u16 = 0x14;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_SPACE: u16 = 0x20;
pub const VK_PRIOR: u16 = 0x21;
pub const VK_NEXT: u16 = 0x22;
pub const VK_END: u16 = 0x23;
pub const VK_HOME: u16 = 0x24;
pub const VK_LEFT: u16 = 0x25;
pub const VK_UP: u16 = 0x26;
pub const VK_RIGHT: u16 = 0x27;
pub const VK_DOWN: u16 = 0x28;
pub const VK_INSERT: u16 = 0x2D;
pub const VK_DELETE: u16 = 0x2E;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
pub const VK_APPS: u16 = 0x5D;
pub const VK_NUMPAD0: u16 = 0x60;
pub const VK_MULTIPLY: u16 = 0x6A;
pub const VK_ADD: u16 = 0x6B;
pub const VK_SUBTRACT: u16 = 0x6D;
pub const VK_DECIMAL: u16 = 0x6E;
pub const VK_DIVIDE: u16 = 0x6F;
pub const VK_F1: u16 = 0x70;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;
pub const VK_VOLUME_MUTE: u16 = 0xAD;
pub const VK_VOLUME_DOWN: u16 = 0xAE;
pub const VK_VOLUME_UP: u16 = 0xAF;
pub const VK_OEM_1: u16 = 0xBA;
pub const VK_OEM_PLUS: u16 = 0xBB;
pub const VK_OEM_COMMA: u16 = 0xBC;
pub const VK_OEM_MINUS: u16 = 0xBD;
pub const VK_OEM_PERIOD: u16 = 0xBE;
pub const VK_OEM_2: u16 = 0xBF;
pub const VK_OEM_3: u16 = 0xC0;
pub const VK_OEM_4: u16 = 0xDB;
pub const VK_OEM_5: u16 = 0xDC;
pub const VK_OEM_6: u16 = 0xDD;
pub const VK_OEM_7: u16 = 0xDE;
pub const VK_OEM_102: u16 = 0xE2;
/// Unassigned. Tapped before a masked Alt or Windows release so the system
/// sees a chord, not a lone tap that opens the menu bar or Start, as
/// AutoHotkey and PowerToys do.
pub const VK_MASK: u16 = 0xE8;

/// Codes at and above this are Windows virtual keys with no macOS code.
pub const UNMAPPED_BASE: u16 = 0x1000;

/// macOS F-key codes for F1–F20, in order.
const FUNCTION_KEYS: [u16; 20] = [
    122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111, 105, 107, 113, 106, 64, 79, 80, 90,
];

/// macOS codes for A–Z, in order.
const LETTERS: [u16; 26] = [
    0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7, 16, 6,
];

/// macOS codes for 0–9, in order.
const DIGITS: [u16; 10] = [29, 18, 19, 20, 21, 23, 22, 26, 28, 25];

/// macOS codes for keypad 0–9, in order.
const KEYPAD_DIGITS: [u16; 10] = [82, 83, 84, 85, 86, 87, 88, 89, 91, 92];

/// The modifier keys, each with the flags it holds.
const MODIFIERS: [(u16, u64); 8] = [
    (VK_LSHIFT, SHIFT_KEY_MASK | LEFT_SHIFT_MASK),
    (VK_RSHIFT, SHIFT_KEY_MASK | RIGHT_SHIFT_MASK),
    (VK_LCONTROL, CONTROL_KEY_MASK | LEFT_CONTROL_MASK),
    (VK_RCONTROL, CONTROL_KEY_MASK | RIGHT_CONTROL_MASK),
    (VK_LMENU, OPTION_KEY_MASK | LEFT_OPTION_MASK),
    (VK_RMENU, OPTION_KEY_MASK | RIGHT_OPTION_MASK),
    (VK_LWIN, COMMAND_KEY_MASK | LEFT_COMMAND_MASK),
    (VK_RWIN, COMMAND_KEY_MASK | RIGHT_COMMAND_MASK),
];

/// The flags a sided modifier key holds, or None for any other key.
pub fn modifier_flags(vk: u16) -> Option<u64> {
    MODIFIERS
        .iter()
        .find(|(key, _)| *key == vk)
        .map(|(_, flags)| *flags)
}

/// Combined flags for the sided modifier keys `down` reads as held. Each
/// side keeps its own device bit, so releasing one side of a pair leaves the
/// device-independent bit set while the other is held.
pub fn flags_from(down: impl Fn(u16) -> bool) -> u64 {
    MODIFIERS
        .iter()
        .filter(|(key, _)| down(*key))
        .fold(0, |flags, (_, bits)| flags | bits)
}

/// The shortcut machine's code for a Windows virtual key. `extended` is
/// the hook's extended-key flag, which tells keypad Enter from Return.
pub fn mac_code(vk: u16, extended: bool) -> u16 {
    let fixed = match vk {
        VK_RETURN if extended => Some(76),
        VK_RETURN => Some(36),
        VK_TAB => Some(48),
        VK_SPACE => Some(49),
        VK_BACK => Some(51),
        VK_ESCAPE => Some(53),
        VK_CAPITAL => Some(57),
        VK_CLEAR => Some(71),
        VK_PRIOR => Some(116),
        VK_NEXT => Some(121),
        VK_END => Some(119),
        VK_HOME => Some(115),
        VK_LEFT => Some(123),
        VK_UP => Some(126),
        VK_RIGHT => Some(124),
        VK_DOWN => Some(125),
        // The recorder already calls Insert "Help", its macOS position.
        VK_INSERT => Some(114),
        VK_DELETE => Some(117),
        VK_APPS => Some(110),
        VK_MULTIPLY => Some(67),
        VK_ADD => Some(69),
        VK_SUBTRACT => Some(78),
        VK_DECIMAL => Some(65),
        VK_DIVIDE => Some(75),
        VK_VOLUME_MUTE => Some(74),
        VK_VOLUME_DOWN => Some(73),
        VK_VOLUME_UP => Some(72),
        VK_OEM_1 => Some(41),
        VK_OEM_PLUS => Some(24),
        VK_OEM_COMMA => Some(43),
        VK_OEM_MINUS => Some(27),
        VK_OEM_PERIOD => Some(47),
        VK_OEM_2 => Some(44),
        VK_OEM_3 => Some(50),
        VK_OEM_4 => Some(33),
        VK_OEM_5 => Some(42),
        VK_OEM_6 => Some(30),
        VK_OEM_7 => Some(39),
        VK_OEM_102 => Some(10),
        VK_LSHIFT | VK_SHIFT => Some(56),
        VK_RSHIFT => Some(60),
        VK_LCONTROL | VK_CONTROL => Some(59),
        VK_RCONTROL => Some(62),
        VK_LMENU | VK_MENU => Some(58),
        VK_RMENU => Some(61),
        VK_LWIN => Some(55),
        VK_RWIN => Some(54),
        _ => None,
    };
    fixed
        .or_else(|| match vk {
            0x41..=0x5A => Some(LETTERS[usize::from(vk - 0x41)]),
            0x30..=0x39 => Some(DIGITS[usize::from(vk - 0x30)]),
            VK_NUMPAD0..=0x69 => Some(KEYPAD_DIGITS[usize::from(vk - VK_NUMPAD0)]),
            VK_F1..=0x83 => Some(FUNCTION_KEYS[usize::from(vk - VK_F1)]),
            _ => None,
        })
        .unwrap_or(UNMAPPED_BASE + vk)
}

fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_APPS
            | VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_UP
            | VK_RIGHT
            | VK_DOWN
            | VK_DIVIDE
    )
}

/// The Windows virtual key for a shortcut-machine code, and whether it is an
/// extended key. Modifier codes give the sided key.
pub fn virtual_key(code: u16) -> Option<(u16, bool)> {
    if code >= UNMAPPED_BASE {
        return u8::try_from(code - UNMAPPED_BASE)
            .ok()
            .map(|vk| (u16::from(vk), is_extended_vk(u16::from(vk))));
    }
    if code == 76 {
        return Some((VK_RETURN, true));
    }
    (0x08..=0xFE)
        .find(|&vk| !matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU) && mac_code(vk, false) == code)
        .map(|vk| (vk, is_extended_vk(vk)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suppression::{ESCAPE_KEY_CODE, KEYPAD_ENTER_KEY_CODE, RETURN_KEY_CODE};

    #[test]
    fn keys_the_shortcut_machine_names_map_to_their_macos_codes() {
        assert_eq!(mac_code(VK_ESCAPE, false), ESCAPE_KEY_CODE);
        assert_eq!(mac_code(VK_RETURN, false), RETURN_KEY_CODE);
        assert_eq!(mac_code(VK_RETURN, true), KEYPAD_ENTER_KEY_CODE);
        assert_eq!(mac_code(u16::from(b'V'), false), 9);
        assert_eq!(mac_code(u16::from(b'A'), false), 0);
        assert_eq!(mac_code(u16::from(b'Z'), false), 6);
        assert_eq!(mac_code(u16::from(b'0'), false), 29);
        assert_eq!(mac_code(VK_SPACE, false), 49);
        assert_eq!(mac_code(VK_F1, false), 122);
        assert_eq!(mac_code(VK_F1 + 19, false), 90);
    }

    #[test]
    fn the_recorder_and_the_hook_agree_on_special_keys() {
        // `hotkey_pane::hotkey_key` records these macOS codes by name.
        for (vk, code) in [
            (VK_TAB, 48),
            (VK_BACK, 51),
            (VK_UP, 126),
            (VK_DOWN, 125),
            (VK_LEFT, 123),
            (VK_RIGHT, 124),
            (VK_PRIOR, 116),
            (VK_NEXT, 121),
            (VK_HOME, 115),
            (VK_END, 119),
            (VK_DELETE, 117),
            (VK_INSERT, 114),
            (VK_F1 + 12, 105),
            (VK_F1 + 16, 64),
        ] {
            assert_eq!(mac_code(vk, false), code, "virtual key {vk:#x}");
        }
    }

    #[test]
    fn every_mapped_key_has_one_code_and_maps_back() {
        let mut seen = std::collections::HashMap::new();
        for vk in (0x08..=0xFE).filter(|vk| !matches!(*vk, VK_SHIFT | VK_CONTROL | VK_MENU)) {
            let code = mac_code(vk, false);
            if let Some(previous) = seen.insert(code, vk) {
                panic!("virtual keys {previous:#x} and {vk:#x} share code {code}");
            }
            assert_eq!(
                virtual_key(code),
                Some((vk, is_extended_vk(vk))),
                "virtual key {vk:#x}"
            );
        }
        assert_eq!(virtual_key(KEYPAD_ENTER_KEY_CODE), Some((VK_RETURN, true)));
        assert_eq!(virtual_key(RETURN_KEY_CODE), Some((VK_RETURN, false)));
        assert_eq!(virtual_key(115), Some((VK_HOME, true)));
    }

    #[test]
    fn unmapped_keys_stay_distinct_from_macos_codes() {
        let f24 = VK_F1 + 23;
        assert_eq!(mac_code(f24, false), UNMAPPED_BASE + f24);
        assert!(mac_code(0xE5, false) >= UNMAPPED_BASE);
    }

    #[test]
    fn sided_modifiers_set_the_device_bits_the_bindings_read() {
        let flags = flags_from(|vk| matches!(vk, VK_LMENU | VK_RSHIFT));
        assert_eq!(
            flags,
            OPTION_KEY_MASK | LEFT_OPTION_MASK | SHIFT_KEY_MASK | RIGHT_SHIFT_MASK
        );
        let left_option = crate::app_settings::RuntimeHotkey {
            modifiers: crate::app_settings::HotkeyModifiers {
                option: Some(crate::app_settings::ModifierSide::Left),
                ..Default::default()
            },
            key_code: None,
        };
        assert!(left_option.exact_modifiers(flags_from(|vk| vk == VK_LMENU)));
        assert!(!left_option.exact_modifiers(flags_from(|vk| vk == VK_RMENU)));
        assert_eq!(flags_from(|_| false), 0);
        assert_eq!(modifier_flags(VK_SPACE), None);
    }
}
