//! Windows key events in the shortcut machine's terms, and what the hook
//! does with each natively. Pure, so the macOS test run checks it too.

use super::keymap::{self, VK_LCONTROL, VK_LMENU, VK_LWIN, VK_RMENU, VK_RWIN};
use crate::suppression::InputEvent;
use crate::suppression::hook::Verdict;

/// AltGr arrives as a synthesized Left Ctrl whose scan code carries this bit,
/// then Right Alt. That Ctrl is no Ctrl the user pressed.
const ALTGR_SCAN_CODE: u32 = 0x200;

/// What the keyboard hook does with a native key event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Action {
    Pass,
    Withhold,
    /// Swallow this Alt or Windows release and replay it after the mask key.
    Mask,
}

/// The translation state the keyboard hook keeps between events.
#[derive(Default)]
pub(crate) struct KeyState {
    /// Sided modifier keys held, as virtual keys.
    pub(crate) modifiers: Vec<u16>,
    /// Other keys held, as virtual keys; a second key-down is a repeat.
    keys: Vec<u16>,
    /// Held keys whose press Endu withheld, so Windows' own key state never
    /// saw them go down.
    pub(crate) withheld: Vec<u16>,
    /// Alt or Windows went down in a way only Endu saw, so its lone release
    /// must not reach the system as a tap.
    pub(crate) mask_release: bool,
}

/// One native key event, as the hook reads it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeKey {
    pub(crate) vk: u16,
    pub(crate) scan: u32,
    pub(crate) extended: bool,
    pub(crate) down: bool,
}

/// The shortcut machine's event for a native key, or None when the event
/// changes nothing it tracks; and whether it is a held key's repeat.
pub(crate) fn translate(state: &mut KeyState, key: NativeKey) -> Option<(InputEvent, bool)> {
    if key.vk == VK_LCONTROL && key.scan & ALTGR_SCAN_CODE != 0 {
        return None;
    }
    if keymap::modifier_flags(key.vk).is_some() {
        let held = state.modifiers.contains(&key.vk);
        if key.down == held {
            // Windows repeats a held modifier's key-down; macOS reports a
            // modifier only when it changes.
            return None;
        }
        if key.down {
            state.modifiers.push(key.vk);
        } else {
            state.modifiers.retain(|vk| *vk != key.vk);
        }
        return Some((InputEvent::Flags(flags(state)), false));
    }
    let repeat = key.down && state.keys.contains(&key.vk);
    if key.down && !repeat {
        state.keys.push(key.vk);
    } else if !key.down {
        state.keys.retain(|vk| *vk != key.vk);
    }
    Some((
        InputEvent::Key {
            code: keymap::mac_code(key.vk, key.extended),
            down: key.down,
            flags: flags(state),
        },
        repeat,
    ))
}

/// Forgets keys Windows says are up, other than `current`: their releases
/// happened where the hook is not called (the lock screen, a UAC prompt,
/// an elevated window). Withheld keys are kept, since Windows never saw
/// them down. Returns the new flags when a modifier was forgotten.
pub(crate) fn forget_released(
    state: &mut KeyState,
    current: u16,
    is_down: impl Fn(u16) -> bool,
) -> Option<u64> {
    let modifiers = state.modifiers.len();
    state.modifiers.retain(|vk| *vk == current || is_down(*vk));
    let withheld = &state.withheld;
    state
        .keys
        .retain(|vk| *vk == current || is_down(*vk) || withheld.contains(vk));
    if state.modifiers.len() == modifiers {
        return None;
    }
    // Releases were lost, so withheld presses may be stale too.
    state.withheld.retain(|vk| *vk == current);
    state.keys.retain(|vk| *vk == current || is_down(*vk));
    Some(flags(state))
}

fn flags(state: &KeyState) -> u64 {
    keymap::flags_from(|vk| state.modifiers.contains(&vk))
}

fn is_menu_modifier(vk: u16) -> bool {
    matches!(vk, VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN)
}

fn holds_menu_modifier(state: &KeyState) -> bool {
    state.modifiers.iter().any(|vk| is_menu_modifier(*vk))
}

/// Decides the native fate of a key event after the shortcut machine's
/// verdict. `modifier_only_menu_binding` is whether the dictation shortcut
/// is Alt or Windows (with other modifiers) and no key.
pub(crate) fn settle(
    state: &mut KeyState,
    key: NativeKey,
    verdict: Verdict,
    modifier_only_menu_binding: bool,
) -> Action {
    let modifier = keymap::modifier_flags(key.vk).is_some();
    if key.down && is_menu_modifier(key.vk) && modifier_only_menu_binding {
        state.mask_release = true;
    }
    if verdict == Verdict::Withhold && holds_menu_modifier(state) {
        // The app saw Alt or Windows down but not this key: alone, their
        // release would read as a tap.
        state.mask_release = true;
    }
    if !modifier && key.down && verdict == Verdict::Pass {
        // The app sees a real chord now.
        state.mask_release = false;
    }
    if !modifier {
        if key.down && verdict == Verdict::Withhold {
            if !state.withheld.contains(&key.vk) {
                state.withheld.push(key.vk);
            }
        } else if !key.down {
            state.withheld.retain(|vk| *vk != key.vk);
        }
    }
    if !key.down && is_menu_modifier(key.vk) && state.mask_release {
        if !holds_menu_modifier(state) {
            state.mask_release = false;
        }
        return Action::Mask;
    }
    match verdict {
        Verdict::Withhold => Action::Withhold,
        Verdict::Pass => Action::Pass,
    }
}

/// How long ago an event happened, from its own tick (`KBDLLHOOKSTRUCT::time`)
/// and the tick when the hook ran. The tick moves in 10–16 ms steps, so
/// shorter delays read as none; longer ones mean the hook thread stalled and
/// the event's own time is the better boundary.
pub fn hook_delay(now_tick: u32, event_tick: u32) -> std::time::Duration {
    const RESOLUTION_MS: u32 = 32;
    const LONGEST_MS: u32 = 5_000;
    let delay = now_tick.wrapping_sub(event_tick);
    if (RESOLUTION_MS..=LONGEST_MS).contains(&delay) {
        std::time::Duration::from_millis(u64::from(delay))
    } else {
        std::time::Duration::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_settings::{LEFT_OPTION_MASK, OPTION_KEY_MASK};
    use crate::suppression::hook::Verdict;

    fn key(vk: u16, down: bool) -> NativeKey {
        NativeKey {
            vk,
            scan: 0,
            extended: false,
            down,
        }
    }

    #[test]
    fn modifiers_become_flag_changes_and_their_repeats_vanish() {
        let mut state = KeyState::default();
        let (event, _) = translate(&mut state, key(VK_LMENU, true)).unwrap();
        assert!(
            matches!(event, InputEvent::Flags(flags) if flags == OPTION_KEY_MASK | LEFT_OPTION_MASK)
        );
        assert!(translate(&mut state, key(VK_LMENU, true)).is_none());
        let (event, _) = translate(&mut state, key(VK_LMENU, false)).unwrap();
        assert!(matches!(event, InputEvent::Flags(0)));
    }

    #[test]
    fn altgr_synthesized_control_is_not_a_control_press() {
        let mut state = KeyState::default();
        let altgr_control = NativeKey {
            vk: VK_LCONTROL,
            scan: 0x21D,
            extended: false,
            down: true,
        };
        assert!(translate(&mut state, altgr_control).is_none());
        assert!(state.modifiers.is_empty());
    }

    #[test]
    fn a_held_key_repeats_without_a_second_press() {
        let mut state = KeyState::default();
        let v = u16::from(b'V');
        assert!(!translate(&mut state, key(v, true)).unwrap().1);
        assert!(translate(&mut state, key(v, true)).unwrap().1);
        assert!(!translate(&mut state, key(v, false)).unwrap().1);
        assert!(!translate(&mut state, key(v, true)).unwrap().1);
    }

    #[test]
    fn a_lone_alt_shortcut_masks_its_release() {
        let mut state = KeyState::default();
        let press = key(VK_LMENU, true);
        translate(&mut state, press);
        assert_eq!(settle(&mut state, press, Verdict::Pass, true), Action::Pass);
        let release = key(VK_LMENU, false);
        translate(&mut state, release);
        assert_eq!(
            settle(&mut state, release, Verdict::Pass, true),
            Action::Mask
        );
        assert!(!state.mask_release);
    }

    #[test]
    fn alt_used_for_a_real_chord_is_released_normally() {
        let mut state = KeyState::default();
        let press = key(VK_LMENU, true);
        translate(&mut state, press);
        settle(&mut state, press, Verdict::Pass, true);
        let tab = key(0x09, true);
        translate(&mut state, tab);
        assert_eq!(settle(&mut state, tab, Verdict::Pass, true), Action::Pass);
        let release = key(VK_LMENU, false);
        translate(&mut state, release);
        assert_eq!(
            settle(&mut state, release, Verdict::Pass, true),
            Action::Pass
        );
    }

    #[test]
    fn a_withheld_chord_key_masks_the_alt_release() {
        let mut state = KeyState::default();
        let press = key(VK_LMENU, true);
        translate(&mut state, press);
        assert_eq!(
            settle(&mut state, press, Verdict::Pass, false),
            Action::Pass
        );
        let v = key(u16::from(b'V'), true);
        translate(&mut state, v);
        assert_eq!(
            settle(&mut state, v, Verdict::Withhold, false),
            Action::Withhold
        );
        let release = key(VK_LMENU, false);
        translate(&mut state, release);
        assert_eq!(
            settle(&mut state, release, Verdict::Pass, false),
            Action::Mask
        );
    }

    #[test]
    fn without_a_menu_shortcut_alt_taps_reach_the_system() {
        let mut state = KeyState::default();
        let press = key(VK_LMENU, true);
        translate(&mut state, press);
        settle(&mut state, press, Verdict::Pass, false);
        let release = key(VK_LMENU, false);
        translate(&mut state, release);
        assert_eq!(
            settle(&mut state, release, Verdict::Pass, false),
            Action::Pass
        );
    }

    #[test]
    fn modifiers_released_out_of_sight_are_forgotten() {
        let mut state = KeyState::default();
        translate(&mut state, key(VK_LWIN, true));
        let v = u16::from(b'V');
        assert_eq!(forget_released(&mut state, v, |vk| vk == VK_LWIN), None);
        assert_eq!(forget_released(&mut state, v, |_| false), Some(0));
        assert!(state.modifiers.is_empty());
        // The next real press is a press, not a repeat.
        assert!(translate(&mut state, key(VK_LWIN, true)).is_some());
    }

    #[test]
    fn withheld_keys_survive_until_their_release() {
        let mut state = KeyState::default();
        let space = key(0x20, true);
        translate(&mut state, space);
        settle(&mut state, space, Verdict::Withhold, false);
        assert_eq!(forget_released(&mut state, 0x41, |_| false), None);
        assert!(
            translate(&mut state, space).unwrap().1,
            "still held: a repeat"
        );
        let release = key(0x20, false);
        translate(&mut state, release);
        settle(&mut state, release, Verdict::Withhold, false);
        assert!(state.withheld.is_empty());
    }

    #[test]
    fn only_stalls_longer_than_the_tick_shift_event_times() {
        use std::time::Duration;
        assert_eq!(hook_delay(1_000, 1_000), Duration::ZERO);
        assert_eq!(hook_delay(1_016, 1_000), Duration::ZERO, "one tick step");
        assert_eq!(hook_delay(1_250, 1_000), Duration::from_millis(250));
        assert_eq!(
            hook_delay(5, u32::MAX - 94),
            Duration::from_millis(100),
            "wraps"
        );
        assert_eq!(
            hook_delay(1_000, 1_016),
            Duration::ZERO,
            "event after the hook"
        );
        assert_eq!(hook_delay(60_000, 1_000), Duration::ZERO, "implausible");
    }
}
