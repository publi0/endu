//! The input hook core every platform shares: what each observed event
//! does to the shortcut machine, the listener queue and the input-activity
//! counters, and which keyboard events the hook withholds from applications
//! (the shortcut itself, Escape while it cancels, and Enter-to-submit,
//! predicted with the listener's own gesture machine). The platform's hook
//! only translates native events into [`InputEvent`]s and applies the
//! verdict.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};

#[cfg(test)]
use crate::app_settings::HotkeyBinding;
use crate::app_settings::{DictationMode, HOTKEY_MODIFIERS_MASK, RuntimeHotkey, RuntimeHotkeys};
use crate::audio::CaptureInstant;
use crate::doorbell::Doorbell;
use crate::interaction_settings::DoubleTapSensitivity;
use crate::suppression::{
    DictationHotkey, ESCAPE_KEY_CODE, InputActivity, InputEvent, KEYPAD_ENTER_KEY_CODE,
    ObservedInputEvent, PendingInputEvents, PhysicalSample, RETURN_KEY_CODE, is_own_globe_key,
};

/// Bounds the hook-to-listener queue so a stalled listener cannot grow
/// memory without limit.
pub(crate) const INPUT_QUEUE_CAPACITY: usize = 256;

/// The settings the listener changes while the hook runs.
#[derive(Clone, Default)]
pub(crate) struct InputControls {
    escape_cancels: Arc<AtomicBool>,
    suspended: Arc<AtomicBool>,
    session_locked: Arc<AtomicBool>,
    submit_guard_state: Arc<AtomicU64>,
}

impl InputControls {
    pub(crate) fn set_escape_cancels(&self, enabled: bool) {
        self.escape_cancels.store(enabled, Ordering::Release);
    }

    pub(crate) fn set_suspended(&self, suspended: bool) {
        self.suspended.store(suspended, Ordering::Release);
    }

    /// Session lock (Linux lock screen): gestures never activate while the
    /// workstation is locked, independent of the listener's own suspension.
    #[cfg(target_os = "linux")]
    pub(crate) fn set_session_locked(&self, locked: bool) {
        self.session_locked.store(locked, Ordering::Release);
    }

    pub(crate) fn is_gated(&self) -> bool {
        self.suspended.load(Ordering::Acquire) || self.session_locked.load(Ordering::Acquire)
    }

    pub(crate) fn reset_submit_guard(&self, locked: bool) {
        let _ = self
            .submit_guard_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                Some((state & !1).wrapping_add(2) | u64::from(locked))
            });
    }

    pub(crate) fn submit_epoch(&self) -> u64 {
        self.submit_guard_state.load(Ordering::Acquire) & !1
    }
}

/// What the hook does with one native event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Verdict {
    Pass,
    Withhold,
}

pub(crate) struct InputHook {
    events: SyncSender<ObservedInputEvent>,
    wake: Arc<Doorbell>,
    pub(crate) activity: InputActivity,
    controls: InputControls,
    suppression: Mutex<ShortcutSuppression>,
    pending: PendingInputEvents,
    next_sequence: AtomicU64,
    disconnected: AtomicBool,
}

impl InputHook {
    pub(crate) fn new(
        events: SyncSender<ObservedInputEvent>,
        wake: Arc<Doorbell>,
        activity: InputActivity,
        controls: InputControls,
        pending: PendingInputEvents,
    ) -> Self {
        Self {
            events,
            wake,
            activity,
            controls,
            suppression: Mutex::new(ShortcutSuppression::default()),
            pending,
            next_sequence: AtomicU64::new(0),
            disconnected: AtomicBool::new(false),
        }
    }

    /// Whether the listener has gone; the platform then stops its hook.
    pub(crate) fn disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    /// Tells the listener the hook missed input it cannot replay.
    pub(crate) fn interrupted(&self) {
        self.activity.invalidate();
        self.send(InputEvent::TapDisabled, CaptureInstant::now());
    }

    /// Feeds one keyboard or mouse event stamped on the capture clock.
    /// `autorepeat` marks a held key's repeat, which is still the original
    /// press and must not count as new interaction.
    pub(crate) fn observe(
        &self,
        input: InputEvent,
        capture_at: CaptureInstant,
        autorepeat: bool,
    ) -> Verdict {
        let interaction_revision = if autorepeat {
            self.activity.interaction_revision()
        } else {
            self.activity.mark_interaction(input)
        };
        if crate::app_settings::hotkey_capture_active() {
            self.activity.observe(input, false);
            self.lock_suppression().reset();
            return Verdict::Pass;
        }
        if self.controls.is_gated() {
            self.lock_suppression().reset();
            let _ = self.send_with_submit(input, capture_at, None, interaction_revision, None);
            self.activity.observe(input, false);
            return Verdict::Pass;
        }
        let mut suppression = self.lock_suppression();
        let hotkeys = crate::app_settings::runtime_hotkeys();
        let submit_epoch = suppression.observe_submit(
            input,
            capture_at,
            hotkeys.dictation,
            SubmitOptions {
                mode: crate::app_settings::dictation_mode(),
                double_tap_only: crate::app_settings::double_tap_only(),
                sensitivity: crate::app_settings::double_tap_sensitivity(),
                enabled: crate::app_settings::enter_to_submit(),
            },
            self.controls.submit_guard_state.load(Ordering::Acquire),
        );
        let physical = suppression.take_physical_read();
        let delivered = self.send_with_submit(
            input,
            capture_at,
            submit_epoch,
            interaction_revision,
            physical,
        );
        let suppress = suppression.process_with_submit(
            input,
            hotkeys,
            delivered,
            self.controls.escape_cancels.load(Ordering::Acquire),
            submit_epoch.is_some(),
        );
        let own_globe = matches!(input, InputEvent::Key { code, .. }
            if is_own_globe_key(code, hotkeys.dictation));
        self.activity.observe(input, suppress || own_globe);
        if suppress {
            Verdict::Withhold
        } else {
            Verdict::Pass
        }
    }

    fn lock_suppression(&self) -> std::sync::MutexGuard<'_, ShortcutSuppression> {
        self.suppression
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn send(&self, event: InputEvent, capture_at: CaptureInstant) -> bool {
        self.send_with_submit(
            event,
            capture_at,
            None,
            self.activity.interaction_revision(),
            None,
        )
    }

    fn send_with_submit(
        &self,
        event: InputEvent,
        capture_at: CaptureInstant,
        submit_epoch: Option<u64>,
        interaction_revision: u64,
        physical: Option<PhysicalSample>,
    ) -> bool {
        let sequence = self.next_sequence.fetch_add(1, Ordering::Relaxed);
        self.pending.push(sequence, capture_at);
        match self.events.try_send(ObservedInputEvent {
            sequence,
            event,
            capture_at,
            submit_epoch,
            interaction_revision,
            physical,
        }) {
            Ok(()) => {
                self.wake.ring();
                true
            }
            Err(mpsc::TrySendError::Full(_)) => {
                self.pending.cancel(sequence);
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.pending.cancel(sequence);
                self.disconnected.store(true, Ordering::Release);
                false
            }
        }
    }
}

#[derive(Default)]
struct ShortcutSuppression {
    // Repeats and releases keep the original press's suppression decision.
    key_presses: HashMap<u16, bool>,
    submit_guard: Option<SubmitGuard>,
    /// The predictor's physical keyboard reading for the current event.
    physical_read: Option<PhysicalSample>,
}

#[derive(Clone, Copy)]
struct SubmitOptions {
    mode: DictationMode,
    double_tap_only: bool,
    sensitivity: DoubleTapSensitivity,
    enabled: bool,
}

struct SubmitGuard {
    epoch: u64,
    gesture: DictationHotkey,
}

impl ShortcutSuppression {
    fn reset(&mut self) {
        self.key_presses.clear();
        self.submit_guard = None;
        self.physical_read = None;
    }

    /// The physical keyboard reading the last `observe_submit` made.
    fn take_physical_read(&mut self) -> Option<PhysicalSample> {
        self.physical_read.take()
    }

    // Predict only whether Enter must be withheld. The listener still owns audio
    // and validates this request; sharing its gesture logic prevents a fast Enter
    // from reaching the input before the listener consumes the locking release.
    fn observe_submit(
        &mut self,
        input: InputEvent,
        at: CaptureInstant,
        binding: RuntimeHotkey,
        options: SubmitOptions,
        guard_state: u64,
    ) -> Option<u64> {
        let SubmitOptions {
            mode,
            double_tap_only,
            sensitivity,
            enabled,
        } = options;
        let epoch = guard_state & !1;
        if self
            .submit_guard
            .as_ref()
            .is_none_or(|guard| guard.epoch != epoch)
        {
            let gesture =
                DictationHotkey::submit_predictor(at, mode, binding, guard_state & 1 != 0);
            self.submit_guard = Some(SubmitGuard { epoch, gesture });
        }
        let guard = self.submit_guard.as_mut().unwrap();
        guard.gesture.set_mode(mode);
        // Double-tap-only eligibility depends on whether the new binding has a
        // key. Apply it first so imports take effect on this very first edge.
        guard.gesture.set_binding(binding);
        guard.gesture.set_double_tap_only(double_tap_only);
        guard.gesture.set_double_tap_sensitivity(sensitivity);
        let request = enabled
            && guard.gesture.is_locked()
            && matches!(input, InputEvent::Key { code: RETURN_KEY_CODE | KEYPAD_ENTER_KEY_CODE,
                down: true, flags } if flags & HOTKEY_MODIFIERS_MASK == 0)
            && match input {
                InputEvent::Key { code, .. } => !self.key_presses.contains_key(&code),
                _ => false,
            };
        guard.gesture.forget_physical_read();
        guard.gesture.process(input, at);
        self.physical_read = guard.gesture.take_physical_read();
        if request && guard.gesture.finish_locked() {
            Some(epoch)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn process_all(
        &mut self,
        input: InputEvent,
        hotkeys: RuntimeHotkeys,
        delivered: bool,
        escape_cancels: bool,
    ) -> bool {
        self.process_with_submit(input, hotkeys, delivered, escape_cancels, false)
    }

    fn process_with_submit(
        &mut self,
        input: InputEvent,
        hotkeys: RuntimeHotkeys,
        delivered: bool,
        escape_cancels: bool,
        submit: bool,
    ) -> bool {
        let bindings = [Some(hotkeys.dictation), hotkeys.paste_last];
        match input {
            InputEvent::Key {
                code,
                down: true,
                flags,
            } => *self.key_presses.entry(code).or_insert_with(|| {
                delivered
                    && (submit
                        || (code == ESCAPE_KEY_CODE && escape_cancels)
                        || bindings
                            .iter()
                            .flatten()
                            .any(|hotkey| hotkey.matches_key_press(code, flags)))
            }),
            InputEvent::Key {
                code, down: false, ..
            } => self.key_presses.remove(&code).unwrap_or(false),
            _ => false,
        }
    }

    #[cfg(test)]
    fn process(
        &mut self,
        input: InputEvent,
        paste_key_code: u16,
        hotkey: RuntimeHotkey,
        delivered: bool,
    ) -> bool {
        let mut paste_last = HotkeyBinding::paste_last_default().runtime();
        paste_last.key_code = Some(paste_key_code);
        self.process_all(
            input,
            RuntimeHotkeys {
                dictation: hotkey,
                paste_last: Some(paste_last),
            },
            delivered,
            false,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::app_settings::{
        FUNCTION_KEY_MASK, LEFT_OPTION_MASK, OPTION_KEY_MASK, SHIFT_KEY_MASK,
    };
    use crate::suppression::HotkeyAction;
    use crate::suppression::tests::*;

    #[test]
    fn fast_enter_is_withheld_without_waiting_for_the_listener() {
        let mut suppression = ShortcutSuppression::default();
        let binding = HotkeyBinding::default().runtime();
        let hotkeys = RuntimeHotkeys {
            dictation: binding,
            paste_last: None,
        };
        let options = SubmitOptions {
            mode: DictationMode::TapOrHold,
            double_tap_only: false,
            sensitivity: DoubleTapSensitivity::Normal,
            enabled: true,
        };
        let mut event = |input, millis| {
            let intent = suppression.observe_submit(input, at_ms(millis), binding, options, 0);
            let consumed =
                suppression.process_with_submit(input, hotkeys, true, false, intent.is_some());
            (intent, consumed)
        };
        assert_eq!(
            event(InputEvent::Flags(OPTION_KEY_MASK | LEFT_OPTION_MASK), 0),
            (None, false)
        );
        assert_eq!(event(InputEvent::Flags(0), 40), (None, false));
        let down = InputEvent::Key {
            code: RETURN_KEY_CODE,
            down: true,
            flags: 0,
        };
        let up = InputEvent::Key {
            code: RETURN_KEY_CODE,
            down: false,
            flags: 0,
        };
        assert_eq!(event(down, 41), (Some(0), true));
        assert_eq!(
            event(down, 42),
            (None, true),
            "repeat keeps the first suppression decision"
        );
        assert_eq!(event(up, 43), (None, true));
        assert_eq!(
            event(down, 60),
            (None, false),
            "outside recording Enter works normally"
        );
    }

    #[test]
    fn submit_requires_a_lock_bare_enter_and_an_enabled_option() {
        let binding = HotkeyBinding::default().runtime();
        for (locked, enabled, flags, expected) in [
            (false, true, 0, false),
            (true, false, 0, false),
            (true, true, SHIFT_KEY_MASK, false),
            (true, true, 0, true),
        ] {
            let mut suppression = ShortcutSuppression::default();
            let options = SubmitOptions {
                mode: DictationMode::TapOrHold,
                double_tap_only: false,
                sensitivity: DoubleTapSensitivity::Normal,
                enabled,
            };
            let result = suppression.observe_submit(
                InputEvent::Key {
                    code: KEYPAD_ENTER_KEY_CODE,
                    down: true,
                    flags,
                },
                at_ms(10),
                binding,
                options,
                u64::from(locked),
            );
            assert_eq!(result.is_some(), expected);
        }
    }

    #[test]
    fn an_external_cancel_invalidates_the_predicted_lock() {
        let binding = HotkeyBinding::default().runtime();
        let options = SubmitOptions {
            mode: DictationMode::TapOrHold,
            double_tap_only: false,
            sensitivity: DoubleTapSensitivity::Normal,
            enabled: true,
        };
        let mut suppression = ShortcutSuppression::default();
        suppression.observe_submit(
            InputEvent::Flags(OPTION_KEY_MASK | LEFT_OPTION_MASK),
            at_ms(0),
            binding,
            options,
            0,
        );
        suppression.observe_submit(InputEvent::Flags(0), at_ms(40), binding, options, 0);
        assert!(
            suppression
                .submit_guard
                .as_ref()
                .unwrap()
                .gesture
                .is_locked()
        );
        assert_eq!(
            suppression.observe_submit(
                InputEvent::Key {
                    code: RETURN_KEY_CODE,
                    down: true,
                    flags: 0
                },
                at_ms(41),
                binding,
                options,
                2
            ),
            None
        );
    }

    #[test]
    fn submit_prediction_uses_the_same_double_tap_preset_as_capture() {
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let hotkeys = RuntimeHotkeys {
            dictation: binding,
            paste_last: None,
        };
        for (sensitivity, second_release, locked) in [
            (DoubleTapSensitivity::Short, 290, false),
            (DoubleTapSensitivity::Normal, 290, true),
            (DoubleTapSensitivity::Tolerant, 390, true),
        ] {
            for double_tap_only in [false, true] {
                let options = SubmitOptions {
                    mode: DictationMode::DoubleTap,
                    double_tap_only,
                    sensitivity,
                    enabled: true,
                };
                let mut suppression = ShortcutSuppression::default();
                for (down, ms) in [(true, 0), (false, 40), (true, 150), (false, second_release)] {
                    let input = InputEvent::Key {
                        code: 49,
                        down,
                        flags: SHIFT_KEY_MASK,
                    };
                    let intent = suppression.observe_submit(input, at_ms(ms), binding, options, 0);
                    assert!(intent.is_none());
                    suppression.process_with_submit(input, hotkeys, true, false, false);
                }
                let input = InputEvent::Key {
                    code: RETURN_KEY_CODE,
                    down: true,
                    flags: 0,
                };
                let intent = suppression.observe_submit(
                    input,
                    at_ms(second_release + 1),
                    binding,
                    options,
                    0,
                );
                assert_eq!(
                    intent.is_some(),
                    locked,
                    "{sensitivity:?}, double_tap_only={double_tap_only}"
                );
                assert_eq!(
                    suppression.process_with_submit(input, hotkeys, true, false, intent.is_some()),
                    locked
                );
            }
        }
    }

    #[test]
    fn importing_a_key_binding_enables_double_tap_only_on_the_first_edge() {
        let old = HotkeyBinding::default().runtime();
        let new = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let mut suppression = ShortcutSuppression::default();
        let options = SubmitOptions {
            mode: DictationMode::DoubleTap,
            double_tap_only: false,
            sensitivity: DoubleTapSensitivity::Normal,
            enabled: true,
        };
        suppression.observe_submit(InputEvent::Flags(0), at_ms(0), old, options, 0);
        let options = SubmitOptions {
            double_tap_only: true,
            ..options
        };
        for (index, (down, ms)) in [(true, 100), (false, 140), (true, 200), (false, 240)]
            .into_iter()
            .enumerate()
        {
            let input = InputEvent::Key {
                code: 49,
                down,
                flags: SHIFT_KEY_MASK,
            };
            assert!(
                suppression
                    .observe_submit(input, at_ms(ms), new, options, 0)
                    .is_none()
            );
            let gesture = &suppression.submit_guard.as_ref().unwrap().gesture;
            assert!(
                gesture.double_tap_only,
                "the new key binding must be applied before eligibility"
            );
            assert_eq!(
                gesture.is_recording(),
                index == 3,
                "the first tap must never start capture"
            );
        }
        assert_eq!(
            suppression.observe_submit(
                InputEvent::Key {
                    code: RETURN_KEY_CODE,
                    down: true,
                    flags: 0
                },
                at_ms(241),
                new,
                options,
                0,
            ),
            Some(0)
        );
    }

    #[test]
    fn consumed_dictation_keys_preserve_continuation_but_typing_and_clicks_do_not() {
        for flags in [NO_FLAGS, SHIFT_KEY_MASK] {
            let activity = InputActivity::default();
            let mut suppression = ShortcutSuppression::default();
            let binding = RuntimeHotkey {
                modifiers: crate::app_settings::modifiers_from_flags(flags),
                key_code: Some(96),
            };
            let revision = activity.revision();
            for down in [true, true, false] {
                let input = InputEvent::Key {
                    code: 96,
                    down,
                    flags,
                };
                let suppressed = suppression.process(input, 47, binding, true);
                assert!(suppressed);
                activity.observe(input, suppressed);
            }
            assert_eq!(activity.revision(), revision);

            let typed = InputEvent::Key {
                code: 0,
                down: true,
                flags: NO_FLAGS,
            };
            activity.observe(typed, suppression.process(typed, 47, binding, true));
            assert_eq!(activity.revision(), revision + 1);
            activity.observe(InputEvent::MouseDown, false);
            assert_eq!(activity.revision(), revision + 2);

            let undelivered = InputEvent::Key {
                code: 96,
                down: true,
                flags,
            };
            activity.observe(
                undelivered,
                suppression.process(undelivered, 47, binding, false),
            );
            assert_eq!(activity.revision(), revision + 3);
        }
    }

    #[test]
    fn modifier_only_shortcuts_pass_through_after_delivery() {
        for (flags, binding) in [
            (OPTION_KEY_MASK, option_binding()),
            (FUNCTION_KEY_MASK, function_binding()),
        ] {
            let mut suppression = ShortcutSuppression::default();

            assert!(!suppression.process(InputEvent::Flags(flags), 47, binding, true));
            assert!(!suppression.process(InputEvent::Flags(NO_FLAGS), 47, binding, true));
        }
    }

    #[test]
    fn key_chord_starts_on_key_down_and_finishes_on_key_up() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
        let key_down = InputEvent::Key {
            code: 49,
            down: true,
            flags: SHIFT_KEY_MASK,
        };

        assert_eq!(hotkey.process(key_down, now), Some(HotkeyAction::Start));
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: 49,
                    down: false,
                    flags: SHIFT_KEY_MASK,
                },
                now + Duration::from_secs(1),
            ),
            Some(HotkeyAction::Finish)
        );

        let mut suppression = ShortcutSuppression::default();
        assert!(suppression.process(key_down, 42, binding, true));
        assert!(suppression.process(
            InputEvent::Key {
                code: 49,
                down: false,
                flags: SHIFT_KEY_MASK,
            },
            42,
            binding,
            true,
        ));
    }

    #[test]
    fn escape_is_suppressed_while_it_controls_dictation() {
        let mut suppression = ShortcutSuppression::default();
        let hotkeys = RuntimeHotkeys::default();
        let down = InputEvent::Key {
            code: ESCAPE_KEY_CODE,
            down: true,
            flags: NO_FLAGS,
        };
        let up = InputEvent::Key {
            code: ESCAPE_KEY_CODE,
            down: false,
            flags: NO_FLAGS,
        };

        assert!(!suppression.process_all(down, hotkeys, true, false));
        assert!(!suppression.process_all(up, hotkeys, true, false));
        assert!(!suppression.process_all(down, hotkeys, false, true));
        assert!(!suppression.process_all(up, hotkeys, false, true));

        // Cancelling the capture clears escape_cancels before the key lifts;
        // the repeat and release keep the press's suppression decision.
        assert!(suppression.process_all(down, hotkeys, true, true));
        assert!(suppression.process_all(down, hotkeys, true, false));
        assert!(suppression.process_all(up, hotkeys, true, false));
        assert!(!suppression.process_all(down, hotkeys, true, false));
    }

    #[test]
    fn option_shift_v_pastes_last_transcript() {
        let now = capture_time();
        let mut hotkey = test_hotkey(true, now);
        let paste_key_code = HotkeyBinding::paste_last_default()
            .key
            .expect("default paste key")
            .code;
        let key_down = InputEvent::Key {
            code: paste_key_code,
            down: true,
            flags: OPTION_KEY_MASK | SHIFT_KEY_MASK,
        };
        assert_eq!(
            hotkey.process(key_down, now + Duration::from_millis(50)),
            Some(HotkeyAction::PasteLast)
        );
        assert_eq!(
            hotkey.process(key_down, now + Duration::from_millis(60)),
            None
        );
        assert!(!hotkey.is_recording());
        let mut suppression = ShortcutSuppression::default();
        assert!(suppression.process(key_down, paste_key_code, option_binding(), true));
        assert!(suppression.process(key_down, paste_key_code, option_binding(), true));
        assert!(suppression.process(
            InputEvent::Key {
                code: paste_key_code,
                down: false,
                flags: OPTION_KEY_MASK | SHIFT_KEY_MASK,
            },
            paste_key_code,
            option_binding(),
            true,
        ));
    }
}
