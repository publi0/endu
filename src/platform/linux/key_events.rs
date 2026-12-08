//! Linux evdev events in the shortcut machine's terms. Pure, so the macOS test
//! run checks it too.

use super::keymap;
use crate::suppression::InputEvent;

/// Linux `EV_KEY` / `EV_REL` constants from `linux/input-event-codes.h`.
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

/// What a translated evdev event means for the input monitor.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TranslatedEvent {
    /// Deliver to `InputHook::observe(event, at, repeat)`.
    Input { event: InputEvent, repeat: bool },
    /// Scroll wheel motion invalidates Enter-to-submit without waking the
    /// listener at wheel rate.
    Scroll,
}

/// The modifier and key state kept between evdev events.
#[derive(Default)]
pub(crate) struct KeyState {
    /// Sided modifier evdev codes currently held.
    pub(crate) modifiers: Vec<u16>,
    /// Non-modifier evdev codes currently held.
    pub(crate) keys: Vec<u16>,
}

impl KeyState {
    pub(crate) fn flags(&self) -> u64 {
        keymap::flags_from(|code| self.modifiers.contains(&code))
    }

    pub(crate) fn clear(&mut self) {
        self.modifiers.clear();
        self.keys.clear();
    }
}

/// Translates one Linux `input_event` `(event_type, code, value)` into the
/// shortcut machine's vocabulary.
pub(crate) fn translate(
    state: &mut KeyState,
    event_type: u16,
    code: u16,
    value: i32,
) -> Option<TranslatedEvent> {
    if event_type == EV_REL {
        if matches!(code, REL_WHEEL | REL_HWHEEL) && value != 0 {
            return Some(TranslatedEvent::Scroll);
        }
        return None;
    }
    if event_type != EV_KEY {
        return None;
    }
    if matches!(
        code,
        BTN_LEFT | BTN_RIGHT | BTN_MIDDLE | BTN_SIDE | BTN_EXTRA
    ) {
        return (value == 1).then_some(TranslatedEvent::Input {
            event: InputEvent::MouseDown,
            repeat: false,
        });
    }
    // value: 0 = release, 1 = press, 2 = autorepeat
    let down = match value {
        0 => false,
        1 | 2 => true,
        _ => return None,
    };
    if keymap::modifier_flags(code).is_some() {
        let held = state.modifiers.contains(&code);
        if down == held {
            // Suppress modifier autorepeat; only state transitions emit Flags.
            return None;
        }
        if down {
            state.modifiers.push(code);
        } else {
            state.modifiers.retain(|held_code| *held_code != code);
        }
        return Some(TranslatedEvent::Input {
            event: InputEvent::Flags(state.flags()),
            repeat: false,
        });
    }
    let repeat = value == 2 || (down && state.keys.contains(&code));
    if down && !state.keys.contains(&code) {
        state.keys.push(code);
    } else if !down {
        state.keys.retain(|held_code| *held_code != code);
    }
    Some(TranslatedEvent::Input {
        event: InputEvent::Key {
            code: keymap::mac_code(code),
            down,
            flags: state.flags(),
        },
        repeat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_settings::{LEFT_OPTION_MASK, OPTION_KEY_MASK};

    #[test]
    fn modifier_press_repeat_and_release_emit_only_transitions() {
        let mut state = KeyState::default();
        assert!(matches!(
            translate(&mut state, EV_KEY, keymap::KEY_LEFTALT, 1),
            Some(TranslatedEvent::Input {
                event: InputEvent::Flags(flags),
                repeat: false,
            }) if flags == OPTION_KEY_MASK | LEFT_OPTION_MASK
        ));
        // Autorepeat value=2 is dropped for modifiers.
        assert!(translate(&mut state, EV_KEY, keymap::KEY_LEFTALT, 2).is_none());
        assert!(matches!(
            translate(&mut state, EV_KEY, keymap::KEY_LEFTALT, 0),
            Some(TranslatedEvent::Input {
                event: InputEvent::Flags(0),
                repeat: false,
            })
        ));
    }

    #[test]
    fn key_press_repeat_and_release_track_state() {
        let mut state = KeyState::default();
        assert!(matches!(
            translate(&mut state, EV_KEY, keymap::KEY_V, 1),
            Some(TranslatedEvent::Input {
                event: InputEvent::Key {
                    code: 9,
                    down: true,
                    flags: 0,
                },
                repeat: false,
            })
        ));
        assert!(matches!(
            translate(&mut state, EV_KEY, keymap::KEY_V, 2),
            Some(TranslatedEvent::Input {
                event: InputEvent::Key {
                    code: 9,
                    down: true,
                    flags: 0,
                },
                repeat: true,
            })
        ));
        assert!(matches!(
            translate(&mut state, EV_KEY, keymap::KEY_V, 0),
            Some(TranslatedEvent::Input {
                event: InputEvent::Key {
                    code: 9,
                    down: false,
                    flags: 0,
                },
                repeat: false,
            })
        ));
    }

    #[test]
    fn mouse_buttons_and_wheel_translate_appropriately() {
        let mut state = KeyState::default();
        assert!(matches!(
            translate(&mut state, EV_KEY, BTN_LEFT, 1),
            Some(TranslatedEvent::Input {
                event: InputEvent::MouseDown,
                repeat: false,
            })
        ));
        assert!(translate(&mut state, EV_KEY, BTN_LEFT, 0).is_none());
        assert!(matches!(
            translate(&mut state, EV_REL, REL_WHEEL, 1),
            Some(TranslatedEvent::Scroll)
        ));
        assert!(translate(&mut state, EV_REL, REL_WHEEL, 0).is_none());
    }
}
