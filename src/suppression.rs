//! The dictation shortcut: input events, the hotkey state machine (tap,
//! hold, double tap, chords, stale-key recovery) and input activity
//! counters. The platform's event source (`InputMonitor`) feeds it; on macOS
//! that is the CoreGraphics event tap in `platform::event_tap`.
//!
//! Key codes and modifier flags use the macOS virtual key codes and
//! `CGEventFlags` bits; other platforms translate into them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(test)]
use crate::app_settings::HotkeyBinding;
use crate::app_settings::{DictationMode, HOTKEY_MODIFIERS_MASK, RuntimeHotkey, RuntimeHotkeys};
use crate::audio::CaptureInstant;
use crate::dictation::MINIMUM_HOLD_DURATION;
use crate::interaction_settings::DoubleTapSensitivity;
use crate::platform::input_state;

pub(crate) mod hook;

pub use crate::platform::event_tap::InputMonitor;

pub(crate) const ESCAPE_KEY_CODE: u16 = 53;
pub(crate) const RETURN_KEY_CODE: u16 = 36;
pub(crate) const KEYPAD_ENTER_KEY_CODE: u16 = 76;
/// The key code the Globe (Fn) key reports in its own key events.
pub(crate) const GLOBE_KEY_CODE: u16 = 179;
pub(crate) const STALE_KEY_NEUTRAL_DURATION: Duration = Duration::from_millis(100);
/// A held key repeats well within this (macOS's slowest key-repeat setting is
/// under 2 s), so a tracked key with no key event for this long is not held,
/// even when both system key states still read it down.
const TRACKED_KEY_REPEAT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
pub enum InputEvent {
    Flags(u64),
    Key { code: u16, down: bool, flags: u64 },
    MouseDown,
    TapDisabled,
}

impl InputEvent {
    pub fn is_escape_down(self) -> bool {
        matches!(
            self,
            Self::Key {
                code: ESCAPE_KEY_CODE,
                down: true,
                ..
            }
        )
    }
}

/// The modifier flags the physical keyboard holds right now.
pub fn physical_modifier_flags() -> u64 {
    input_state::hid_flags()
}

#[derive(Clone, Copy, Debug)]
pub struct ObservedInputEvent {
    pub(crate) sequence: u64,
    pub event: InputEvent,
    pub capture_at: CaptureInstant,
    pub submit_epoch: Option<u64>,
    pub interaction_revision: u64,
    /// The physical keyboard as the tap's Enter predictor read it for this
    /// event, so the listener's machine decides a stale-press resync from the
    /// same reading instead of sampling the keyboard again later.
    pub physical: Option<PhysicalSample>,
}

#[derive(Clone, Default)]
pub struct PendingInputEvents(Arc<Mutex<VecDeque<(u64, CaptureInstant)>>>);

impl PendingInputEvents {
    #[cfg(test)]
    pub fn with_pending_for_test(at: CaptureInstant) -> (Self, impl FnOnce()) {
        let pending = Self::default();
        pending.push(0, at);
        let acknowledge = pending.clone();
        (pending, move || acknowledge.acknowledge(0))
    }

    pub fn oldest(&self) -> Option<CaptureInstant> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .front()
            .map(|(_, at)| *at)
    }

    pub(crate) fn push(&self, sequence: u64, at: CaptureInstant) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back((sequence, at));
    }

    pub(crate) fn acknowledge(&self, sequence: u64) {
        let mut pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if pending.front().is_some_and(|(next, _)| *next == sequence) {
            pending.pop_front();
        }
    }

    /// Removes an entry whose event was never delivered to the listener
    /// (e.g. bounded channel full or disconnected), preventing a permanently
    /// wedged front entry.
    pub(crate) fn cancel(&self, sequence: u64) {
        let mut pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if pending.back().is_some_and(|(last, _)| *last == sequence) {
            pending.pop_back();
        } else if let Some(index) = pending.iter().position(|(seq, _)| *seq == sequence) {
            pending.remove(index);
        }
    }
}

pub struct PendingInputAcknowledgement<'a> {
    pub(crate) pending: &'a PendingInputEvents,
    pub(crate) sequence: u64,
}

impl Drop for PendingInputAcknowledgement<'_> {
    fn drop(&mut self) {
        self.pending.acknowledge(self.sequence);
    }
}

#[derive(Default)]
struct ActivityCounters {
    typing: AtomicU64,
    interaction: AtomicU64,
}

#[derive(Clone, Default)]
pub struct InputActivity(Arc<ActivityCounters>);

impl InputActivity {
    pub fn revision(&self) -> u64 {
        self.0.typing.load(Ordering::Acquire)
    }

    pub fn invalidate(&self) {
        self.0.typing.fetch_add(1, Ordering::AcqRel);
        self.0.interaction.fetch_add(1, Ordering::AcqRel);
    }

    pub fn interaction_revision(&self) -> u64 {
        self.0.interaction.load(Ordering::Acquire)
    }

    pub(crate) fn mark_interaction(&self, input: InputEvent) -> u64 {
        if matches!(
            input,
            InputEvent::Key { down: true, .. } | InputEvent::MouseDown | InputEvent::Flags(_)
        ) {
            self.0.interaction.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.interaction_revision()
        }
    }

    pub(crate) fn observe(&self, input: InputEvent, suppressed: bool) {
        if !suppressed
            && matches!(
                input,
                InputEvent::Key { down: true, .. } | InputEvent::MouseDown
            )
        {
            self.0.typing.fetch_add(1, Ordering::AcqRel);
        }
    }
}

fn paste_action(input: InputEvent, hotkeys: RuntimeHotkeys) -> Option<HotkeyAction> {
    let InputEvent::Key {
        code,
        down: true,
        flags,
    } = input
    else {
        return None;
    };
    hotkeys
        .paste_last
        .filter(|binding| binding.matches_key_press(code, flags))
        .map(|_| HotkeyAction::PasteLast)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HotkeyAction {
    Start,
    Finish,
    FinishAndSubmit,
    Discard,
    Cancel,
    PasteLast,
}

#[derive(Debug)]
pub(crate) enum State {
    Idle {
        // The last Recording release, kept only while double-tap lock may
        // still pair the next press with it.
        last_release_at: Option<CaptureInstant>,
    },
    FirstTapPressed,
    AwaitingSecondTap {
        released_at: CaptureInstant,
    },
    SecondTapPressed {
        first_released_at: CaptureInstant,
    },
    Recording {
        started_at: CaptureInstant,
        previous_release: Option<CaptureInstant>,
    },
    Locked,
    Dirty,
}

impl State {
    const IDLE: Self = Self::Idle {
        last_release_at: None,
    };

    /// A double-tap-only gesture that has not yet locked.
    fn is_pending_gesture(&self) -> bool {
        matches!(
            self,
            Self::FirstTapPressed | Self::AwaitingSecondTap { .. } | Self::SecondTapPressed { .. }
        )
    }
}

/// Modifier changes seen since the keyboard last reported no modifiers.
/// Only modifier-change events feed it: key events can carry Fn as
/// navigation metadata.
#[derive(Clone, Copy, Debug)]
struct ModifierHistory {
    flags: u64,
    flags_at: CaptureInstant,
    since_neutral: u64,
    neutral_at: Option<CaptureInstant>,
}

impl ModifierHistory {
    /// No evidence, and none from events stamped before `at`.
    const fn reset(at: CaptureInstant) -> Self {
        Self {
            flags: 0,
            flags_at: at,
            since_neutral: 0,
            neutral_at: None,
        }
    }
}

/// What a stale-press check read from the physical keyboard: the modifier
/// flags, if read, and the state of each queried key code below 128. Kept
/// small, since every observed input event carries one; anything it lacks
/// is read live.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicalSample {
    flags: Option<u32>,
    queried: [u64; 2],
    down: [u64; 2],
}

impl PhysicalSample {
    fn key(&self, code: u16) -> Option<bool> {
        let (word, bit) = (usize::from(code / 64), code % 64);
        (word < 2 && self.queried[word] & (1 << bit) != 0)
            .then(|| self.down[word] & (1 << bit) != 0)
    }

    fn record_key(&mut self, code: u16, down: bool) {
        let (word, bit) = (usize::from(code / 64), code % 64);
        if word < 2 {
            self.queried[word] |= 1 << bit;
            if down {
                self.down[word] |= 1 << bit;
            }
        }
    }
}

/// Live keyboard state, read only by the stale-press check.
#[derive(Clone, Copy)]
struct PhysicalKeyboard {
    flags: fn() -> u64,
    key_down: fn(u16) -> bool,
}

impl PhysicalKeyboard {
    // Same sources as `recover_stale_keys`. Unit tests never read the real
    // keyboard: their default reads as everything up, so every shortcut test
    // can take the fast path, and tests that need a held key set their own.
    const SESSION: Self = if cfg!(test) {
        Self {
            flags: || 0,
            key_down: |_| false,
        }
    } else {
        Self {
            flags: input_state::session_flags,
            key_down: input_is_held,
        }
    };
}

pub struct DictationHotkey {
    pub(crate) state: State,
    pub(crate) pressed_keys: HashSet<u16>,
    double_tap_enabled: bool,
    tap_to_toggle: bool,
    pub(crate) double_tap_only: bool,
    double_tap_window: Duration,
    binding: RuntimeHotkey,
    stale_keys_neutral_since: Option<CaptureInstant>,
    recovery_ignore_through: Option<CaptureInstant>,
    recovery_updated_keys: HashSet<u16>,
    // Fn evidence comes only from modifier events; None marks a blind period.
    // The timestamp prevents delayed events from restoring invalidated evidence.
    function_modifier: (CaptureInstant, Option<bool>),
    modifier_history: ModifierHistory,
    // When each tracked key last went down, key repeats included.
    key_down_at: HashMap<u16, CaptureInstant>,
    physical: PhysicalKeyboard,
    /// A reading made elsewhere for the event being processed; it answers
    /// before the live keyboard does.
    physical_given: Option<PhysicalSample>,
    /// What the last processed event read, for another machine to reuse.
    physical_read: Option<PhysicalSample>,
}

impl DictationHotkey {
    /// A machine that mirrors the listener's gesture to predict Enter
    /// suppression, optionally starting from a locked recording.
    pub(crate) fn submit_predictor(
        at: CaptureInstant,
        mode: DictationMode,
        binding: RuntimeHotkey,
        locked: bool,
    ) -> Self {
        let mut gesture = Self::with_binding(false, at, mode == DictationMode::DoubleTap, binding);
        gesture.set_mode(mode);
        if locked {
            gesture.state = State::Locked;
        }
        gesture
    }

    pub(crate) fn forget_physical_read(&mut self) {
        self.physical_read = None;
    }

    pub fn new(now: CaptureInstant, mode: DictationMode, binding: RuntimeHotkey) -> Self {
        let mut hotkey = Self::with_binding(
            trigger_is_physically_down(binding),
            now,
            mode == DictationMode::DoubleTap,
            binding,
        );
        hotkey.tap_to_toggle = mode == DictationMode::TapOrHold;
        hotkey
    }

    pub fn set_mode(&mut self, mode: DictationMode) {
        // A gesture keeps the interpretation it had at its initial press.
        if self.is_recording() {
            return;
        }
        self.tap_to_toggle = mode == DictationMode::TapOrHold;
        self.set_double_tap_enabled(mode == DictationMode::DoubleTap);
        if self.tap_to_toggle && self.state.is_pending_gesture() {
            self.state = State::IDLE;
        }
    }

    pub fn is_locked(&self) -> bool {
        matches!(self.state, State::Locked)
    }

    pub fn finish_locked(&mut self) -> bool {
        if !self.is_locked() {
            return false;
        }
        self.state = State::Dirty;
        true
    }

    pub(crate) fn with_binding(
        trigger_down: bool,
        now: CaptureInstant,
        double_tap_enabled: bool,
        binding: RuntimeHotkey,
    ) -> Self {
        Self {
            state: if trigger_down {
                State::Recording {
                    started_at: now,
                    previous_release: None,
                }
            } else {
                State::IDLE
            },
            pressed_keys: HashSet::new(),
            double_tap_enabled,
            tap_to_toggle: false,
            double_tap_only: false,
            double_tap_window: DoubleTapSensitivity::Normal.window(),
            binding,
            stale_keys_neutral_since: None,
            recovery_ignore_through: None,
            recovery_updated_keys: HashSet::new(),
            function_modifier: (CaptureInstant::ZERO, None),
            modifier_history: ModifierHistory::reset(CaptureInstant::ZERO),
            key_down_at: HashMap::new(),
            physical: PhysicalKeyboard::SESSION,
            physical_given: None,
            physical_read: None,
        }
    }

    pub fn is_recording(&self) -> bool {
        matches!(self.state, State::Recording { .. } | State::Locked)
    }

    /// Only a new input event can change this machine: no key is held and no
    /// stale-key repair is waiting on time. Double-tap windows are measured
    /// against the next event's timestamp, so waiting never expires them.
    pub fn is_quiescent(&self) -> bool {
        matches!(
            self.state,
            State::Idle { .. } | State::AwaitingSecondTap { .. }
        ) && self.pressed_keys.is_empty()
    }

    pub fn set_double_tap_enabled(&mut self, enabled: bool) {
        self.double_tap_enabled = enabled;
        if !enabled {
            match &mut self.state {
                State::Idle { last_release_at } => *last_release_at = None,
                State::Recording {
                    previous_release, ..
                } => *previous_release = None,
                _ => {}
            }
        }
    }

    /// A new timing preference cannot complete a gesture begun under the old one.
    /// Keep active capture boundaries and physical key tracking untouched.
    pub fn set_double_tap_sensitivity(&mut self, sensitivity: DoubleTapSensitivity) {
        let window = sensitivity.window();
        if self.double_tap_window == window {
            return;
        }
        self.double_tap_window = window;
        match &mut self.state {
            State::Idle { last_release_at } => *last_release_at = None,
            State::Recording {
                previous_release, ..
            } => *previous_release = None,
            state if state.is_pending_gesture() => *state = State::IDLE,
            _ => {}
        }
    }

    pub fn set_double_tap_only(&mut self, enabled: bool) {
        self.double_tap_only =
            enabled && self.binding.key_code.is_some() && self.double_tap_enabled;
        // Active captures still need their release or Escape to reach the audio owner.
        if !self.double_tap_only && self.state.is_pending_gesture() {
            self.state = State::IDLE;
        }
    }

    pub fn set_binding(&mut self, binding: RuntimeHotkey) {
        if !self.is_recording() && self.binding != binding {
            self.binding = binding;
            // Imports can change the binding without using shortcut-capture UI.
            // A pending gesture from the old shortcut must never finish on the new one.
            self.state = State::IDLE;
        }
    }

    pub fn suspend(&mut self) -> Option<HotkeyAction> {
        let was_recording = self.is_recording();
        let now = CaptureInstant::now();
        self.function_modifier = (now, None);
        // Suspension may never see a held modifier's release.
        self.modifier_history = ModifierHistory::reset(now);
        self.state = State::IDLE;
        self.pressed_keys.clear();
        self.key_down_at.clear();
        self.stale_keys_neutral_since = None;
        was_recording.then_some(HotkeyAction::Cancel)
    }

    #[cfg(test)]
    fn disarm_pending_gesture(&mut self) {
        if !self.is_recording() {
            if matches!(self.state, State::Idle { .. }) || self.state.is_pending_gesture() {
                self.state = State::IDLE;
            }
            self.stale_keys_neutral_since = None;
        }
    }

    #[cfg(test)]
    fn suppress_until_release(&mut self) {
        self.state = State::Dirty;
        self.stale_keys_neutral_since = None;
    }

    // Call only after draining input. Polling repairs bookkeeping, never capture boundaries.
    pub fn recover_stale_keys(&mut self) -> bool {
        self.recover_stale_keys_with(
            CaptureInstant::now,
            // Match the annotated-session tap, including assistive keyboard input.
            input_state::session_flags,
            input_is_held,
        )
    }

    pub(crate) fn recover_stale_keys_with(
        &mut self,
        now: impl FnOnce() -> CaptureInstant,
        mut flags: impl FnMut() -> u64,
        mut key_down: impl FnMut(u16) -> bool,
    ) -> bool {
        // Arrow key metadata can leave SecondaryFn set after release. Only ignore
        // it when modifier-change events independently say Fn is not held.
        let modifiers_mask = if self.function_modifier.1 == Some(false) {
            HOTKEY_MODIFIERS_MASK & !crate::app_settings::FUNCTION_KEY_MASK
        } else {
            HOTKEY_MODIFIERS_MASK
        };
        // A missed modifier release would make the next real press of that
        // modifier read as no change.
        let stale_modifiers = self.modifier_history.flags & modifiers_mask != 0;
        let recoverable = match self.state {
            State::Dirty => true,
            // A lock captures while the keyboard sits idle. A missed key-up would
            // otherwise block the fresh shortcut press that finishes it.
            State::Idle { .. } | State::Locked => !self.pressed_keys.is_empty() || stale_modifiers,
            _ => false,
        };
        if !recoverable {
            self.stale_keys_neutral_since = None;
            return false;
        }
        // A missing modifier release can leave Dirty with no ordinary keys tracked.
        // Avoid a full scan when a tracked key is still physically held.
        let sampled_flags = flags();
        if sampled_flags & modifiers_mask != 0
            || self.pressed_keys.iter().any(|&code| key_down(code))
            || (0..128).any(&mut key_down)
            || flags() & modifiers_mask != 0
        {
            self.stale_keys_neutral_since = None;
            return false;
        }
        let sampled_through = now();
        let Some(neutral_since) = self.stale_keys_neutral_since else {
            self.stale_keys_neutral_since = Some(sampled_through);
            return false;
        };
        if sampled_through.duration_since(neutral_since) < STALE_KEY_NEUTRAL_DURATION {
            return false;
        }
        let locked = matches!(self.state, State::Locked);
        tracing::warn!(
            key_count = self.pressed_keys.len(),
            locked,
            "resynchronized stale input tracking after neutral keyboard"
        );
        self.pressed_keys.clear();
        self.key_down_at.clear();
        self.modifier_history = ModifierHistory {
            flags: sampled_flags,
            flags_at: sampled_through,
            since_neutral: 0,
            neutral_at: Some(sampled_through),
        };
        // Repair bookkeeping only: a lock keeps capturing until a fresh press or Escape.
        if !locked {
            self.state = State::IDLE;
        }
        self.stale_keys_neutral_since = None;
        self.recovery_ignore_through = Some(sampled_through);
        self.recovery_updated_keys.clear();
        true
    }

    // Suspended shortcut matching must still observe releases of previously held keys.
    pub fn track_key_state(&mut self, event: InputEvent, at: CaptureInstant) -> Option<bool> {
        if let InputEvent::Key { code, .. } = event
            && is_own_globe_key(code, self.binding)
        {
            return None;
        }
        self.stale_keys_neutral_since = None;
        let fenced = self
            .recovery_ignore_through
            .is_some_and(|fence| at <= fence);
        if let InputEvent::Flags(flags) = event
            && at >= self.function_modifier.0
        {
            self.function_modifier = (
                at,
                Some(flags & crate::app_settings::FUNCTION_KEY_MASK != 0),
            );
        } else if matches!(event, InputEvent::TapDisabled) {
            let now = CaptureInstant::now();
            self.function_modifier = (now, None);
            self.modifier_history = ModifierHistory::reset(now);
        }
        // Fenced edges predate the evidence that replaced them.
        if let InputEvent::Flags(flags) = event
            && !fenced
            && at >= self.modifier_history.flags_at
        {
            let history = &mut self.modifier_history;
            history.flags = flags;
            history.flags_at = at;
            if flags & HOTKEY_MODIFIERS_MASK == 0 {
                history.since_neutral = 0;
                history.neutral_at = Some(at);
            } else {
                history.since_neutral |= flags & HOTKEY_MODIFIERS_MASK;
            }
        }
        if let InputEvent::Key { code, .. } = event
            && let Some(fence) = self.recovery_ignore_through
        {
            // A delayed pre-recovery release must not erase a newer press of that key.
            if at <= fence && self.recovery_updated_keys.contains(&code) {
                return None;
            }
            if at > fence {
                self.recovery_updated_keys.insert(code);
            }
        }
        Some(match event {
            InputEvent::Key { code, down, .. } => {
                if down {
                    let down_at = self.key_down_at.entry(code).or_insert(at);
                    *down_at = (*down_at).max(at);
                    self.pressed_keys.insert(code)
                } else {
                    self.pressed_keys.remove(&code);
                    self.key_down_at.remove(&code);
                    false
                }
            }
            InputEvent::Flags(_) | InputEvent::MouseDown | InputEvent::TapDisabled => false,
        })
    }

    pub fn process(&mut self, event: InputEvent, now: CaptureInstant) -> Option<HotkeyAction> {
        self.stale_keys_neutral_since = None;
        if matches!(event, InputEvent::TapDisabled) {
            let was_recording = self.is_recording();
            let at = CaptureInstant::now();
            self.function_modifier = (at, None);
            self.modifier_history = ModifierHistory::reset(at);
            self.state = State::Dirty;
            return was_recording.then_some(HotkeyAction::Cancel);
        }
        let prior_flags = self.modifier_history.flags;
        let fresh_key_down = self.track_key_state(event, now)?;
        let binding_press = self.binding_press(event, fresh_key_down, prior_flags);

        if self
            .recovery_ignore_through
            .is_some_and(|sampled_through| now <= sampled_through)
        {
            if binding_press {
                self.log_ignored_press("inside a stale-key recovery window");
            }
            // A key can go down during the non-atomic scan. Retain its edge but
            // require a later neutral event before accepting another gesture.
            // An old neutral release cannot invalidate the recovery's neutral sample.
            let neutral = matches!(
                event,
                InputEvent::Flags(flags) | InputEvent::Key { flags, .. }
                    if flags & HOTKEY_MODIFIERS_MASK == 0 && self.pressed_keys.is_empty()
            );
            if !neutral && matches!(self.state, State::Idle { .. } | State::Dirty) {
                self.state = State::Dirty;
            }
            return None;
        }

        if fresh_key_down
            && let Some(action) = paste_action(event, crate::app_settings::runtime_hotkeys())
        {
            self.state = State::Dirty;
            return Some(action);
        }
        if matches!(
            event,
            InputEvent::Key {
                code: ESCAPE_KEY_CODE,
                down: true,
                ..
            }
        ) && self.is_recording()
        {
            self.state = State::Dirty;
            return Some(HotkeyAction::Cancel);
        }

        let ignored_because = binding_press
            .then(|| self.resync_stale_press(now))
            .flatten();
        let trigger_pressed = self.trigger_pressed(event, fresh_key_down, prior_flags);
        let flags = match event {
            InputEvent::Flags(flags) | InputEvent::Key { flags, .. } => Some(flags),
            InputEvent::MouseDown | InputEvent::TapDisabled => None,
        };
        let trigger_down = flags.is_some_and(|flags| {
            self.binding.required_modifiers_down(flags)
                && self
                    .binding
                    .key_code
                    .is_none_or(|code| self.pressed_keys.contains(&code))
        });
        let trigger_released = flags.is_some() && !trigger_down;
        let unrelated_key_down = matches!(
            event,
            InputEvent::Key {
                code,
                down: true,
                ..
            } if self.binding.key_code != Some(code)
        );
        let extra_modifiers = flags.is_some_and(|flags| {
            self.binding.required_modifiers_down(flags) && !self.binding.exact_modifiers(flags)
        });

        let action = match self.state {
            State::Idle { .. } if self.double_tap_only && trigger_pressed => {
                self.state = State::FirstTapPressed;
                None
            }
            State::FirstTapPressed if trigger_released => {
                self.state = State::AwaitingSecondTap { released_at: now };
                None
            }
            State::AwaitingSecondTap { released_at }
                if trigger_pressed && now.duration_since(released_at) < self.double_tap_window =>
            {
                self.state = State::SecondTapPressed {
                    first_released_at: released_at,
                };
                None
            }
            State::SecondTapPressed { first_released_at }
                if trigger_released
                    && now.duration_since(first_released_at) < self.double_tap_window =>
            {
                self.state = State::Locked;
                Some(HotkeyAction::Start)
            }
            State::SecondTapPressed { .. } if trigger_released => {
                self.state = State::IDLE;
                None
            }
            State::AwaitingSecondTap { .. }
            | State::FirstTapPressed
            | State::SecondTapPressed { .. }
                if unrelated_key_down
                    || extra_modifiers
                    || matches!(event, InputEvent::MouseDown) =>
            {
                self.state = State::Dirty;
                None
            }
            State::AwaitingSecondTap { released_at }
                if now.duration_since(released_at) >= self.double_tap_window =>
            {
                self.state = if trigger_pressed {
                    State::FirstTapPressed
                } else {
                    State::IDLE
                };
                None
            }
            State::Locked if trigger_pressed => {
                self.state = State::Dirty;
                Some(HotkeyAction::Finish)
            }
            State::Idle { last_release_at } if trigger_pressed => {
                let previous_release = last_release_at.filter(|released| {
                    self.double_tap_enabled
                        && now.duration_since(*released) < self.double_tap_window
                });
                self.state = State::Recording {
                    started_at: now,
                    previous_release,
                };
                Some(HotkeyAction::Start)
            }
            State::Recording { started_at, .. }
                if self.tap_to_toggle
                    && now.duration_since(started_at) < MINIMUM_HOLD_DURATION
                    && (unrelated_key_down
                        || extra_modifiers
                        || matches!(event, InputEvent::MouseDown)) =>
            {
                self.state = State::Dirty;
                Some(HotkeyAction::Discard)
            }
            State::Recording { started_at, .. }
                if self.tap_to_toggle
                    && trigger_released
                    && now.duration_since(started_at) < MINIMUM_HOLD_DURATION =>
            {
                self.state = State::Locked;
                None
            }
            State::Recording {
                previous_release: Some(released),
                ..
            } if trigger_released && now.duration_since(released) < self.double_tap_window => {
                self.state = State::Locked;
                None
            }
            State::Recording { .. } if trigger_released => {
                self.state = State::Idle {
                    last_release_at: self.double_tap_enabled.then_some(now),
                };
                Some(HotkeyAction::Finish)
            }
            State::Recording { started_at, .. }
                if now.duration_since(started_at) < MINIMUM_HOLD_DURATION
                    && (unrelated_key_down
                        || matches!(event, InputEvent::MouseDown)
                        || extra_modifiers) =>
            {
                self.state = State::Dirty;
                Some(HotkeyAction::Discard)
            }
            State::Dirty
                if flags.is_some_and(|flags| flags & HOTKEY_MODIFIERS_MASK == 0)
                    && self.pressed_keys.is_empty() =>
            {
                self.state = State::IDLE;
                None
            }
            _ => None,
        };
        if action.is_none()
            && let Some(reason) = ignored_because
        {
            self.log_ignored_press(reason);
        }
        action
    }

    /// A down edge of the binding, whether or not tracked keys block it.
    fn binding_press(&self, event: InputEvent, fresh_key_down: bool, prior_flags: u64) -> bool {
        match self.binding.key_code {
            Some(_) => self.trigger_pressed(event, fresh_key_down, prior_flags),
            None => self.modifiers_went_down(event, prior_flags),
        }
    }

    /// The modifier-only binding's modifiers went down, from up, to exactly
    /// themselves. Lifting Shift off a held Shift-Option is no Option press,
    /// nor is Caps Lock or the other Option key changing while Option is held.
    /// macOS sends a modifier change only when the flags change, so one that
    /// repeats the last recorded flags proves a release went unseen.
    fn modifiers_went_down(&self, event: InputEvent, prior_flags: u64) -> bool {
        matches!(event, InputEvent::Flags(flags)
            if self.binding.exact_modifiers(flags)
                && (!self.binding.required_modifiers_down(prior_flags) || flags == prior_flags))
            && !self.binding.modifiers.is_empty()
    }

    /// A system shortcut such as Command-Tab swallows its key's release, and
    /// the stale key blocks the next press until `recover_stale_keys` has
    /// sampled 100 ms of neutral keyboard. A press of the binding itself
    /// resynchronizes at once, as a fresh press, when the keyboard reported no
    /// modifiers after each tracked key's own press, only the binding's
    /// modifiers went down since, and both the tracked keys and every other
    /// modifier read up now. A tracked key that reads down but sent no key
    /// event, not even a repeat, for `TRACKED_KEY_REPEAT_TIMEOUT` is latched,
    /// not held. A lock stays locked, so the press finishes it. Returns why
    /// the press stays ignored.
    /// One key's physical state, from the given reading when it has it.
    fn physical_key_down(&mut self, code: u16) -> bool {
        let down = self
            .physical_given
            .and_then(|sample| sample.key(code))
            .unwrap_or_else(|| (self.physical.key_down)(code));
        self.physical_read
            .get_or_insert_with(PhysicalSample::default)
            .record_key(code, down);
        down
    }

    /// The physical modifier flags, from the given reading when it has them.
    fn physical_flags(&mut self) -> u64 {
        let flags = self
            .physical_given
            .and_then(|sample| sample.flags)
            .map(u64::from)
            .unwrap_or_else(|| (self.physical.flags)());
        // Every modifier the check compares lives in the low 32 bits.
        self.physical_read
            .get_or_insert_with(PhysicalSample::default)
            .flags = Some(flags as u32);
        flags
    }

    /// Processes `event` deciding any stale-press resync from `physical`,
    /// the reading another machine made for the same event.
    pub fn process_with_physical(
        &mut self,
        event: InputEvent,
        now: CaptureInstant,
        physical: Option<PhysicalSample>,
    ) -> Option<HotkeyAction> {
        self.physical_given = physical;
        let action = self.process(event, now);
        self.physical_given = None;
        action
    }

    /// What the last processed event read from the physical keyboard.
    pub(crate) fn take_physical_read(&mut self) -> Option<PhysicalSample> {
        self.physical_read.take()
    }

    fn resync_stale_press(&mut self, now: CaptureInstant) -> Option<&'static str> {
        let binding_key = self.binding.key_code;
        let stale = |code: &u16| Some(*code) != binding_key;
        let has_stale = self.pressed_keys.iter().any(stale);
        match self.state {
            State::Dirty if has_stale => {}
            State::Dirty => return Some("waiting for a neutral keyboard"),
            // Tracked keys block only modifier-only presses outside Dirty.
            State::Idle { .. } | State::Locked if has_stale && binding_key.is_none() => {}
            _ => return None,
        }
        let history = self.modifier_history;
        // Typing after the switch is fine; only the stale keys' own presses count.
        let neutral_since_down = |code: &u16| {
            history
                .neutral_at
                .zip(self.key_down_at.get(code).copied())
                .is_some_and(|(neutral, down)| neutral > down)
        };
        if !self
            .pressed_keys
            .iter()
            .filter(|code| stale(code))
            .all(neutral_since_down)
        {
            return Some("no neutral keyboard since the tracked keys went down");
        }
        let binding_mask = modifier_mask(self.binding.modifiers);
        if history.since_neutral & !binding_mask != 0 {
            return Some("another modifier went down since the keyboard was neutral");
        }
        let stale_codes: Vec<u16> = self
            .pressed_keys
            .iter()
            .filter(|code| stale(code))
            .copied()
            .collect();
        let held: Vec<u16> = stale_codes
            .into_iter()
            .filter(|&code| self.physical_key_down(code))
            .collect();
        // Key repeats refresh `key_down_at`, so a silent key is latched.
        let silent = |code: &u16| {
            self.key_down_at.get(code).is_some_and(|down| {
                now.checked_duration_since(*down)
                    .is_some_and(|age| age >= TRACKED_KEY_REPEAT_TIMEOUT)
            })
        };
        if !held.iter().all(silent) {
            return Some("a tracked key is physically down");
        }
        // As in recovery, arrow keys can leave SecondaryFn set after release.
        let mut others = HOTKEY_MODIFIERS_MASK & !binding_mask;
        if self.function_modifier.1 == Some(false) {
            others &= !crate::app_settings::FUNCTION_KEY_MASK;
        }
        if self.physical_flags() & others != 0 {
            return Some("another modifier is physically down");
        }
        if !held.is_empty() {
            tracing::info!(key_codes = ?held, "tracked keys sent no key repeat; released");
        }
        tracing::info!(
            key_codes = ?self.pressed_keys,
            "resynchronized stale input tracking on a shortcut press"
        );
        self.pressed_keys.retain(|code| !stale(code));
        let pressed = &self.pressed_keys;
        self.key_down_at.retain(|code, _| pressed.contains(code));
        // Command-Tab while hands-free: the press finishes the lock.
        if !matches!(self.state, State::Locked) {
            self.state = State::IDLE;
        }
        self.stale_keys_neutral_since = None;
        // Edges stamped before the press must not finish or restart it, and a
        // delayed older release must not untrack the binding's key. Edges at
        // the press itself still count, so a same-tick chord discards it.
        self.recovery_ignore_through = now.checked_sub(Duration::from_nanos(1));
        self.recovery_updated_keys = binding_key
            .filter(|code| self.pressed_keys.contains(code))
            .into_iter()
            .collect();
        None
    }

    fn log_ignored_press(&self, reason: &'static str) {
        tracing::info!(
            reason,
            key_codes = ?self.pressed_keys,
            "shortcut press ignored"
        );
    }

    fn trigger_pressed(&self, event: InputEvent, fresh_key_down: bool, prior_flags: u64) -> bool {
        match self.binding.key_code {
            Some(key_code) => {
                fresh_key_down
                    && matches!(
                        event,
                        InputEvent::Key {
                            code,
                            down: true,
                            flags,
                        } if code == key_code && self.binding.exact_modifiers(flags)
                    )
            }
            None => self.pressed_keys.is_empty() && self.modifiers_went_down(event, prior_flags),
        }
    }
}

/// The device-independent flag bits of `modifiers`, either side.
fn modifier_mask(modifiers: crate::app_settings::HotkeyModifiers) -> u64 {
    use crate::app_settings::{
        COMMAND_KEY_MASK, CONTROL_KEY_MASK, FUNCTION_KEY_MASK, OPTION_KEY_MASK, SHIFT_KEY_MASK,
    };
    [
        (modifiers.control.is_some(), CONTROL_KEY_MASK),
        (modifiers.option.is_some(), OPTION_KEY_MASK),
        (modifiers.shift.is_some(), SHIFT_KEY_MASK),
        (modifiers.command.is_some(), COMMAND_KEY_MASK),
        (modifiers.function, FUNCTION_KEY_MASK),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .fold(0, |mask, (_, bit)| mask | bit)
}

/// The Globe key's own key event, which some keyboards and remappers
/// (Karabiner-Elements) send beside the Fn modifier change. For a binding
/// that holds Fn it is the shortcut itself: never a chord, a tracked key or
/// typing.
pub(crate) fn is_own_globe_key(code: u16, binding: RuntimeHotkey) -> bool {
    code == GLOBE_KEY_CODE && binding.modifiers.function && binding.key_code != Some(code)
}

/// Whether a key the shortcut machine tracks still reads as held. Combined-
/// session state can keep a key down for good after a system shortcut
/// swallows its release (Tab after Command-Tab, Q after Command-Q), which
/// blocked every shortcut press until Endu restarted, so HID state, the
/// physical keyboard, must agree.
fn input_is_held(code: u16) -> bool {
    reads_held(code, input_state::key_down)
}

/// `down(hid, code)` reads the session state (`hid == false`) or the
/// physical keyboard (`hid == true`).
fn reads_held(code: u16, down: impl Fn(bool, u16) -> bool) -> bool {
    down(false, code) && down(true, code)
}

fn trigger_is_physically_down(binding: RuntimeHotkey) -> bool {
    // HID state reflects the physical keyboard. Combined-session state can
    // remain latched after synthetic events or application switching.
    !binding.is_empty()
        && binding.exact_modifiers(input_state::hid_flags())
        && binding
            .key_code
            .is_none_or(|code| input_state::key_down(true, code))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::app_settings::{
        COMMAND_KEY_MASK, CONTROL_KEY_MASK, FUNCTION_KEY_MASK, LEFT_OPTION_MASK, OPTION_KEY_MASK,
        SHIFT_KEY_MASK,
    };

    pub(crate) fn tap_mode(binding: RuntimeHotkey) -> DictationHotkey {
        let mut hotkey = DictationHotkey::with_binding(false, CaptureInstant::ZERO, false, binding);
        hotkey.set_mode(DictationMode::TapOrHold);
        hotkey
    }

    pub(crate) fn at_ms(ms: u64) -> CaptureInstant {
        CaptureInstant::from_nanos(ms * 1_000_000)
    }

    #[test]
    fn a_single_tap_locks_but_a_hold_finishes_on_release() {
        for key_code in [None, Some(49)] {
            let binding = RuntimeHotkey {
                modifiers: crate::app_settings::HotkeyModifiers::option(),
                key_code,
            };
            let press = if let Some(code) = key_code {
                InputEvent::Key {
                    code,
                    down: true,
                    flags: OPTION_KEY_MASK,
                }
            } else {
                InputEvent::Flags(OPTION_KEY_MASK)
            };
            let release = if let Some(code) = key_code {
                InputEvent::Key {
                    code,
                    down: false,
                    flags: OPTION_KEY_MASK,
                }
            } else {
                InputEvent::Flags(0)
            };
            for duration in [30, 299, 300, 900] {
                let mut hotkey = tap_mode(binding);
                assert_eq!(hotkey.process(press, at_ms(0)), Some(HotkeyAction::Start));
                if duration < 300 {
                    assert_eq!(hotkey.process(release, at_ms(duration)), None);
                    assert!(hotkey.is_locked());
                    assert_eq!(
                        hotkey.process(press, at_ms(1_000)),
                        Some(HotkeyAction::Finish)
                    );
                    assert_eq!(hotkey.process(release, at_ms(1_010)), None);
                    assert!(!hotkey.is_recording());
                } else {
                    assert_eq!(
                        hotkey.process(release, at_ms(duration)),
                        Some(HotkeyAction::Finish)
                    );
                    assert!(!hotkey.is_recording());
                }
            }
        }
    }

    #[test]
    fn a_quick_unrelated_key_or_click_does_not_lock_a_modifier_capture() {
        for input in [
            InputEvent::MouseDown,
            InputEvent::Key {
                code: 0,
                down: true,
                flags: 0,
            },
            InputEvent::Key {
                code: 0,
                down: true,
                flags: OPTION_KEY_MASK,
            },
        ] {
            let mut hotkey = tap_mode(HotkeyBinding::default().runtime());
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK | LEFT_OPTION_MASK),
                at_ms(0),
            );
            assert_eq!(
                hotkey.process(input, at_ms(50)),
                Some(HotkeyAction::Discard)
            );
            assert!(!hotkey.is_recording());
            hotkey.process(InputEvent::Flags(0), at_ms(60));
            assert!(!hotkey.is_locked());
        }
    }

    #[test]
    fn mode_changes_wait_until_the_current_capture_ends() {
        let mut hotkey = tap_mode(HotkeyBinding::default().runtime());
        hotkey.process(
            InputEvent::Flags(OPTION_KEY_MASK | LEFT_OPTION_MASK),
            at_ms(0),
        );
        hotkey.set_mode(DictationMode::Hold);
        assert_eq!(hotkey.process(InputEvent::Flags(0), at_ms(80)), None);
        assert!(hotkey.is_locked());
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK | LEFT_OPTION_MASK),
                at_ms(400)
            ),
            Some(HotkeyAction::Finish)
        );
        hotkey.process(InputEvent::Flags(0), at_ms(450));
        hotkey.set_mode(DictationMode::Hold);
        hotkey.process(
            InputEvent::Flags(OPTION_KEY_MASK | LEFT_OPTION_MASK),
            at_ms(500),
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(0), at_ms(550)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn submit_intent_tracks_suppressed_user_actions_but_not_key_release() {
        let activity = InputActivity::default();
        let enter = InputEvent::Key {
            code: RETURN_KEY_CODE,
            down: true,
            flags: 0,
        };
        let intent = activity.mark_interaction(enter);
        activity.observe(enter, true);
        assert_eq!(activity.revision(), 0);
        assert_eq!(
            activity.mark_interaction(InputEvent::Key {
                code: RETURN_KEY_CODE,
                down: false,
                flags: 0
            }),
            intent
        );
        activity.mark_interaction(InputEvent::Key {
            code: ESCAPE_KEY_CODE,
            down: true,
            flags: 0,
        });
        assert_ne!(
            activity.interaction_revision(),
            intent,
            "even a suppressed Escape invalidates sending"
        );
        let next_intent = activity.mark_interaction(enter);
        activity.mark_interaction(InputEvent::Flags(OPTION_KEY_MASK));
        assert_ne!(
            activity.interaction_revision(),
            next_intent,
            "starting a modifier-only dictation must invalidate the previous submit intent"
        );
        assert_eq!(
            activity.revision(),
            0,
            "dictation gestures still preserve continuation"
        );
    }

    #[test]
    fn importing_a_new_shortcut_disarms_pending_taps_from_the_old_binding() {
        let old = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let new = RuntimeHotkey {
            key_code: Some(40),
            ..old
        };
        let event = |code, down| InputEvent::Key {
            code,
            down,
            flags: SHIFT_KEY_MASK,
        };
        let mut hotkey = DictationHotkey::with_binding(false, at_ms(0), true, old);
        hotkey.set_double_tap_only(true);
        hotkey.process(event(49, true), at_ms(0));
        hotkey.process(event(49, false), at_ms(40));
        hotkey.set_binding(new);
        assert_eq!(hotkey.process(event(49, true), at_ms(100)), None);
        assert_eq!(hotkey.process(event(49, false), at_ms(140)), None);
        assert!(!hotkey.is_recording());
        for (down, ms) in [(true, 200), (false, 240), (true, 300)] {
            assert_eq!(hotkey.process(event(40, down), at_ms(ms)), None);
        }
        assert_eq!(
            hotkey.process(event(40, false), at_ms(340)),
            Some(HotkeyAction::Start)
        );
    }

    #[test]
    fn suspended_key_tracking_preserves_held_keys_and_observes_releases() {
        let now = capture_time();
        let ordinary = |down| InputEvent::Key {
            code: 0,
            down,
            flags: 0,
        };
        {
            for pressed_before in [false, true] {
                for released_during in [false, true] {
                    let mut hotkey = test_hotkey(false, now);
                    if pressed_before {
                        assert_eq!(hotkey.process(ordinary(true), now), None);
                    } else {
                        assert_eq!(hotkey.track_key_state(ordinary(true), now), Some(true));
                    }
                    hotkey.track_key_state(InputEvent::Flags(OPTION_KEY_MASK), now);
                    hotkey.track_key_state(InputEvent::Flags(0), now);
                    if released_during {
                        hotkey.track_key_state(ordinary(false), now);
                    }
                    assert!(!hotkey.is_recording());
                    assert_eq!(
                        hotkey.process(
                            InputEvent::Flags(OPTION_KEY_MASK),
                            now + Duration::from_secs(1)
                        ),
                        released_during.then_some(HotkeyAction::Start)
                    );
                    if !released_during {
                        hotkey.process(InputEvent::Flags(0), now + Duration::from_secs(1));
                        hotkey.process(ordinary(false), now + Duration::from_secs(1));
                        assert_eq!(
                            hotkey.process(
                                InputEvent::Flags(OPTION_KEY_MASK),
                                now + Duration::from_secs(2)
                            ),
                            Some(HotkeyAction::Start)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn suspended_escape_and_double_taps_never_activate_a_gesture() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        for event in [
            InputEvent::Flags(OPTION_KEY_MASK),
            InputEvent::Flags(0),
            InputEvent::Flags(OPTION_KEY_MASK),
            InputEvent::Flags(0),
            InputEvent::Key {
                code: ESCAPE_KEY_CODE,
                down: true,
                flags: 0,
            },
        ] {
            hotkey.track_key_state(event, now);
            assert!(!hotkey.is_recording());
        }
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: ESCAPE_KEY_CODE,
                    down: false,
                    flags: 0
                },
                now
            ),
            None
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(0), now + Duration::from_millis(80)),
            Some(HotkeyAction::Finish)
        );
    }

    pub(crate) const NO_FLAGS: u64 = 0;

    pub(crate) fn capture_time() -> CaptureInstant {
        CaptureInstant::from_nanos(60_000_000_000)
    }

    // One second of 0.25 from `start`, one second of 0.5, then half a second of
    // 0.75 past the release at `start + 1s`, so clips expose their boundaries.
    pub(crate) fn ingest_timeline(start: CaptureInstant) -> crate::dictation::DictationCapture {
        let mut capture = crate::dictation::DictationCapture::new(16_000);
        capture.ingest(&vec![0.25; 16_000], start);
        capture.ingest(&vec![0.5; 16_000], start + Duration::from_secs(1));
        capture.ingest(&vec![0.75; 8_000], start + Duration::from_millis(1_500));
        capture
    }

    pub(crate) fn option_binding() -> RuntimeHotkey {
        RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(OPTION_KEY_MASK),
            key_code: None,
        }
    }

    pub(crate) fn function_binding() -> RuntimeHotkey {
        RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(FUNCTION_KEY_MASK),
            key_code: None,
        }
    }

    #[test]
    fn standalone_function_modifier_starts_and_finishes_dictation() {
        let now = capture_time();
        let mut hotkey = DictationHotkey::with_binding(false, now, true, function_binding());

        assert_eq!(
            hotkey.process(InputEvent::Flags(FUNCTION_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(NO_FLAGS), now + Duration::from_secs(1)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn globe_key_events_are_not_a_chord_with_the_function_shortcut() {
        let now = capture_time();
        let globe = |down| InputEvent::Key {
            code: GLOBE_KEY_CODE,
            down,
            flags: FUNCTION_KEY_MASK,
        };
        let mut hotkey = tap_mode(function_binding());
        let ms = |millis| now + Duration::from_millis(millis);
        for (at, event, expected) in [
            (ms(0), globe(true), None),
            (
                ms(0),
                InputEvent::Flags(FUNCTION_KEY_MASK),
                Some(HotkeyAction::Start),
            ),
            (ms(60), globe(false), None),
            (ms(90), InputEvent::Flags(NO_FLAGS), None),
            (ms(1_000), globe(true), None),
            (
                ms(1_000),
                InputEvent::Flags(FUNCTION_KEY_MASK),
                Some(HotkeyAction::Finish),
            ),
        ] {
            assert_eq!(hotkey.process(event, at), expected);
        }
        assert!(hotkey.pressed_keys.is_empty());

        // A Fn hold is not discarded by the Globe key event inside the threshold.
        let mut hotkey = DictationHotkey::with_binding(false, now, false, function_binding());
        assert_eq!(
            hotkey.process(InputEvent::Flags(FUNCTION_KEY_MASK), ms(0)),
            Some(HotkeyAction::Start)
        );
        assert_eq!(hotkey.process(globe(true), ms(40)), None);
        assert!(hotkey.is_recording());

        // Another key held with Fn is still a chord, and Globe is an ordinary
        // key for a shortcut without Fn.
        assert!(is_own_globe_key(GLOBE_KEY_CODE, function_binding()));
        assert!(!is_own_globe_key(0, function_binding()));
        assert!(!is_own_globe_key(GLOBE_KEY_CODE, option_binding()));
        let mut hotkey = DictationHotkey::with_binding(false, now, false, option_binding());
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), ms(0)),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: GLOBE_KEY_CODE,
                    down: true,
                    flags: OPTION_KEY_MASK,
                },
                ms(40)
            ),
            Some(HotkeyAction::Discard)
        );
    }

    #[test]
    fn function_keys_match_despite_the_fn_flag_macos_adds() {
        const F14: u16 = 107;
        let bare = RuntimeHotkey {
            modifiers: crate::app_settings::HotkeyModifiers::default(),
            key_code: Some(F14),
        };
        let command = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(COMMAND_KEY_MASK),
            key_code: Some(F14),
        };
        for (binding, held) in [(bare, 0), (command, COMMAND_KEY_MASK)] {
            let flags = held | FUNCTION_KEY_MASK;
            assert!(binding.matches_key_press(F14, flags));
            assert!(binding.matches_key_press(F14, held));
            assert!(!binding.matches_key_press(F14, held | SHIFT_KEY_MASK | FUNCTION_KEY_MASK));
            let now = capture_time();
            let mut hotkey = DictationHotkey::with_binding(false, now, false, binding);
            if held != 0 {
                assert_eq!(hotkey.process(InputEvent::Flags(held), now), None);
            }
            let key = |down| InputEvent::Key {
                code: F14,
                down,
                flags,
            };
            assert_eq!(
                hotkey.process(key(true), now + Duration::from_millis(10)),
                Some(HotkeyAction::Start)
            );
            // Autorepeat carries the same flags and is not a chord.
            assert_eq!(
                hotkey.process(key(true), now + Duration::from_millis(100)),
                None
            );
            assert_eq!(
                hotkey.process(key(false), now + Duration::from_secs(1)),
                Some(HotkeyAction::Finish)
            );
        }
        // Fn stays significant for keys macOS does not mark with it, and for
        // a binding that asks for it.
        let space = RuntimeHotkey {
            key_code: Some(49),
            ..command
        };
        assert!(!space.matches_key_press(49, COMMAND_KEY_MASK | FUNCTION_KEY_MASK));
        let function_f14 = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(FUNCTION_KEY_MASK),
            key_code: Some(F14),
        };
        assert!(function_f14.matches_key_press(F14, FUNCTION_KEY_MASK));
        assert!(!function_f14.matches_key_press(F14, NO_FLAGS));
    }

    pub(crate) fn test_hotkey(trigger_down: bool, now: CaptureInstant) -> DictationHotkey {
        DictationHotkey::with_binding(trigger_down, now, true, option_binding())
    }

    #[test]
    fn stale_key_recovery_restores_a_fresh_hold_without_changing_its_boundaries() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        let down = InputEvent::Key {
            code: 0,
            down: true,
            flags: 0,
        };
        assert_eq!(hotkey.process(down, now), None);
        // The ordinary key's release never reached the reducer.
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            None
        );
        let first = now + Duration::from_secs(1);
        hotkey.recover_stale_keys_with(|| first, || 0, |_| false);
        hotkey.recover_stale_keys_with(|| first + Duration::from_millis(99), || 0, |_| false);
        assert!(hotkey.pressed_keys.contains(&0));
        let repaired = first + STALE_KEY_NEUTRAL_DURATION;
        hotkey.recover_stale_keys_with(|| repaired, || 0, |_| false);
        assert!(hotkey.pressed_keys.is_empty());
        let press = repaired + Duration::from_millis(1);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), press),
            Some(HotkeyAction::Start)
        );
        let mut capture = crate::dictation::DictationCapture::new(16_000);
        capture.start_at(press);
        capture.ingest(&vec![0.5; 16_000], press + Duration::from_secs(1));
        let release = press + Duration::from_millis(500);
        assert_eq!(
            hotkey.process(InputEvent::Flags(0), release),
            Some(HotkeyAction::Finish)
        );
        let crate::dictation::Finish::Transcribe(clip) = capture.finish(release) else {
            panic!("the fresh hold must transcribe");
        };
        assert_eq!(clip.duration_ms(), 500);
    }

    #[test]
    fn a_key_latched_only_in_session_state_reads_as_released() {
        const TAB: u16 = 48;
        let state = |session: bool, hid: bool| {
            move |physical: bool, _: u16| {
                if physical { hid } else { session }
            }
        };
        // Command-Tab swallowed Tab's release: the session still says down,
        // the physical keyboard says up.
        assert!(!reads_held(TAB, state(true, false)));
        assert!(reads_held(TAB, state(true, true)));
        assert!(!reads_held(TAB, state(false, true)));
        assert!(!reads_held(TAB, state(false, false)));
    }

    pub(crate) fn key_binding(code: u16) -> RuntimeHotkey {
        RuntimeHotkey {
            modifiers: crate::app_settings::HotkeyModifiers::default(),
            key_code: Some(code),
        }
    }

    pub(crate) fn option_command_binding() -> RuntimeHotkey {
        RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(
                OPTION_KEY_MASK | COMMAND_KEY_MASK,
            ),
            key_code: None,
        }
    }

    /// Samples a neutral keyboard twice, as the listener's idle turns do,
    /// and returns the repaired instant.
    pub(crate) fn recover_after_neutral_window(
        hotkey: &mut DictationHotkey,
        at: CaptureInstant,
    ) -> CaptureInstant {
        assert!(!hotkey.recover_stale_keys_with(|| at, || 0, |_| false));
        let repaired = at + STALE_KEY_NEUTRAL_DURATION;
        assert!(hotkey.recover_stale_keys_with(|| repaired, || 0, |_| false));
        repaired
    }

    /// Command-Tab: the app switcher swallows Tab's key-up, leaving Tab tracked.
    pub(crate) fn command_tab(hotkey: &mut DictationHotkey, at: CaptureInstant) -> CaptureInstant {
        let tab = InputEvent::Key {
            code: 48,
            down: true,
            flags: COMMAND_KEY_MASK,
        };
        for (offset, event) in [
            (0, InputEvent::Flags(COMMAND_KEY_MASK)),
            (40, tab),
            (120, InputEvent::Flags(NO_FLAGS)),
        ] {
            assert_eq!(
                hotkey.process(event, at + Duration::from_millis(offset)),
                None
            );
        }
        assert!(hotkey.pressed_keys.contains(&48));
        at + Duration::from_millis(120)
    }

    #[test]
    fn lifting_shift_off_shift_option_is_not_an_option_press() {
        // A key or macro sends Shift-Option-Left and lifts Shift just before
        // Option. Two bursts inside the double-tap window must not lock.
        let shift_option = OPTION_KEY_MASK | SHIFT_KEY_MASK;
        let left = |down| InputEvent::Key {
            code: 123,
            down,
            flags: shift_option,
        };
        for option_first in [false, true] {
            let now = capture_time();
            let mut hotkey = test_hotkey(false, now);
            let at = |ms: u64| now + Duration::from_millis(ms);
            for burst in [0, 70] {
                let first = if option_first {
                    OPTION_KEY_MASK
                } else {
                    SHIFT_KEY_MASK
                };
                let mut actions = Vec::new();
                for (offset, event) in [
                    (0, InputEvent::Flags(first)),
                    (2, InputEvent::Flags(shift_option)),
                    (4, left(true)),
                    (6, left(false)),
                    (8, InputEvent::Flags(OPTION_KEY_MASK)),
                    (10, InputEvent::Flags(NO_FLAGS)),
                ] {
                    actions.extend(hotkey.process(event, at(burst + offset)));
                }
                let expected: &[HotkeyAction] = if option_first {
                    &[HotkeyAction::Start, HotkeyAction::Discard]
                } else {
                    &[]
                };
                assert_eq!(actions, expected, "option_first={option_first}");
                assert!(!hotkey.is_recording(), "option_first={option_first}");
            }
            // A real Option press still starts and finishes.
            assert_eq!(
                hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), at(1_000)),
                Some(HotkeyAction::Start)
            );
            assert_eq!(
                hotkey.process(InputEvent::Flags(NO_FLAGS), at(2_000)),
                Some(HotkeyAction::Finish)
            );
        }
    }

    #[test]
    fn lifting_shift_cannot_finish_a_locked_option_capture() {
        let now = capture_time();
        let at = |ms: u64| now + Duration::from_millis(ms);
        let mut hotkey = tap_mode(option_binding());
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), at(0)),
            Some(HotkeyAction::Start)
        );
        assert_eq!(hotkey.process(InputEvent::Flags(NO_FLAGS), at(80)), None);
        assert!(hotkey.is_locked());
        for (ms, flags) in [
            (1_000, SHIFT_KEY_MASK),
            (1_010, SHIFT_KEY_MASK | OPTION_KEY_MASK),
            (1_020, OPTION_KEY_MASK),
        ] {
            assert_eq!(hotkey.process(InputEvent::Flags(flags), at(ms)), None);
        }
        assert!(hotkey.is_locked());
    }

    #[test]
    fn caps_lock_while_option_is_held_is_not_an_option_press() {
        const CAPS_LOCK_MASK: u64 = 1 << 16;
        let now = capture_time();
        let at = |ms: u64| now + Duration::from_millis(ms);
        let mut hotkey = test_hotkey(false, now);
        for (ms, flags) in [
            (0, SHIFT_KEY_MASK),
            (10, SHIFT_KEY_MASK | OPTION_KEY_MASK),
            (20, OPTION_KEY_MASK),
            (30, OPTION_KEY_MASK | CAPS_LOCK_MASK),
            (40, OPTION_KEY_MASK),
            (50, OPTION_KEY_MASK | CAPS_LOCK_MASK),
            (60, CAPS_LOCK_MASK),
        ] {
            assert_eq!(hotkey.process(InputEvent::Flags(flags), at(ms)), None);
            assert!(!hotkey.is_recording());
        }
        // Option pressed with Caps Lock on is a press.
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK | CAPS_LOCK_MASK),
                at(1_000)
            ),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), at(1_200)),
            None
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(NO_FLAGS), at(2_000)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn the_other_option_key_is_not_a_fresh_press_of_an_either_binding() {
        use crate::app_settings::{LEFT_OPTION_MASK, LEFT_SHIFT_MASK, RIGHT_OPTION_MASK};
        let left_option = OPTION_KEY_MASK | LEFT_OPTION_MASK;
        let right_option = OPTION_KEY_MASK | RIGHT_OPTION_MASK;
        let both_options = left_option | right_option;
        let shift = SHIFT_KEY_MASK | LEFT_SHIFT_MASK;
        let now = capture_time();
        let at = |ms: u64| now + Duration::from_millis(ms);
        let mut hotkey = test_hotkey(false, now);
        for (ms, flags) in [
            (0, shift),
            (10, shift | left_option),
            (20, left_option),
            (30, both_options),
            (40, right_option),
            (50, NO_FLAGS),
        ] {
            assert_eq!(hotkey.process(InputEvent::Flags(flags), at(ms)), None);
            assert!(!hotkey.is_recording());
        }
        // Either Option alone presses, and the other joining it changes nothing.
        assert_eq!(
            hotkey.process(InputEvent::Flags(right_option), at(1_000)),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(both_options), at(1_400)),
            None
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(left_option), at(1_500)),
            None
        );
        assert!(hotkey.is_recording());
        assert_eq!(
            hotkey.process(InputEvent::Flags(NO_FLAGS), at(2_000)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn option_double_tap_still_locks() {
        let now = capture_time();
        let at = |ms: u64| now + Duration::from_millis(ms);
        let press = InputEvent::Flags(OPTION_KEY_MASK);
        let release = InputEvent::Flags(NO_FLAGS);
        let mut hotkey = test_hotkey(false, now);
        assert_eq!(hotkey.process(press, at(0)), Some(HotkeyAction::Start));
        assert_eq!(hotkey.process(release, at(80)), Some(HotkeyAction::Finish));
        assert_eq!(hotkey.process(press, at(150)), Some(HotkeyAction::Start));
        assert_eq!(hotkey.process(release, at(230)), None);
        assert!(hotkey.is_locked());
        assert_eq!(hotkey.process(press, at(1_000)), Some(HotkeyAction::Finish));
        assert_eq!(hotkey.process(release, at(1_080)), None);
        assert!(!hotkey.is_recording());
    }

    #[test]
    fn neutral_keyboard_rebuilds_modifier_history_after_a_missed_release() {
        let now = capture_time();
        let option = InputEvent::Flags(OPTION_KEY_MASK);
        let mut hotkey = test_hotkey(false, now);
        // Shift-Option went down while matching was suspended; neither
        // release ever came, so lifting Shift reads as no Option press.
        hotkey.track_key_state(InputEvent::Flags(OPTION_KEY_MASK | SHIFT_KEY_MASK), now);
        assert_eq!(hotkey.process(option, now + Duration::from_secs(1)), None);
        // Idle tracks no key, yet the stale modifier is reason to repair.
        let repaired = recover_after_neutral_window(&mut hotkey, now + Duration::from_secs(2));
        assert_eq!(hotkey.modifier_history.flags, NO_FLAGS);
        assert_eq!(hotkey.modifier_history.neutral_at, Some(repaired));
        assert_eq!(
            hotkey.process(option, repaired + Duration::from_secs(1)),
            Some(HotkeyAction::Start)
        );
    }

    #[test]
    fn a_repeated_modifier_change_proves_a_missed_release() {
        // macOS sends a modifier change only when the flags change. The same
        // Option flags again means Option's release went unseen.
        let now = capture_time();
        let option = InputEvent::Flags(OPTION_KEY_MASK);
        let mut hotkey = test_hotkey(false, now);
        hotkey.track_key_state(option, now);
        assert_eq!(
            hotkey.process(option, now + Duration::from_secs(1)),
            Some(HotkeyAction::Start)
        );
    }

    #[test]
    fn option_soon_after_command_tab_records() {
        for double_tap_enabled in [false, true] {
            let now = capture_time();
            let mut hotkey = test_hotkey(false, now);
            hotkey.set_double_tap_enabled(double_tap_enabled);
            let released = command_tab(&mut hotkey, now);
            assert!(matches!(hotkey.state, State::Idle { .. }));
            // Well inside the 100 ms that `recover_stale_keys` needs.
            let press = released + Duration::from_millis(30);
            assert_eq!(
                hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), press),
                Some(HotkeyAction::Start)
            );
            assert!(hotkey.pressed_keys.is_empty());
            let mut capture = ingest_timeline(press);
            capture.start_at(press);
            // An older queued edge cannot finish the fresh press.
            assert_eq!(hotkey.process(InputEvent::Flags(NO_FLAGS), released), None);
            assert!(hotkey.is_recording());
            let release = press + Duration::from_secs(1);
            assert_eq!(
                hotkey.process(InputEvent::Flags(NO_FLAGS), release),
                Some(HotkeyAction::Finish)
            );
            let crate::dictation::Finish::Transcribe(clip) = capture.finish(release) else {
                panic!("the hold must transcribe");
            };
            assert_eq!(clip.duration_ms(), 1_450);
        }
    }

    #[test]
    fn shortcut_press_after_command_tab_from_dirty_records() {
        let now = capture_time();
        for binding in [option_binding(), key_binding(96)] {
            let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
            let (press, release, extra, lift) = match binding.key_code {
                None => (
                    InputEvent::Flags(OPTION_KEY_MASK),
                    InputEvent::Flags(NO_FLAGS),
                    OPTION_KEY_MASK | COMMAND_KEY_MASK,
                    InputEvent::Flags(COMMAND_KEY_MASK),
                ),
                Some(code) => (
                    InputEvent::Key {
                        code,
                        down: true,
                        flags: NO_FLAGS,
                    },
                    InputEvent::Key {
                        code,
                        down: false,
                        flags: NO_FLAGS,
                    },
                    COMMAND_KEY_MASK,
                    InputEvent::Key {
                        code,
                        down: false,
                        flags: COMMAND_KEY_MASK,
                    },
                ),
            };
            // Command-Tab while holding the shortcut discards it, then the
            // switcher swallows Tab's release.
            assert_eq!(hotkey.process(press, now), Some(HotkeyAction::Start));
            assert_eq!(
                hotkey.process(InputEvent::Flags(extra), now + Duration::from_millis(50)),
                Some(HotkeyAction::Discard)
            );
            for (offset, event) in [
                (
                    100,
                    InputEvent::Key {
                        code: 48,
                        down: true,
                        flags: extra,
                    },
                ),
                (200, lift),
                (250, InputEvent::Flags(NO_FLAGS)),
            ] {
                assert_eq!(
                    hotkey.process(event, now + Duration::from_millis(offset)),
                    None
                );
            }
            assert!(matches!(hotkey.state, State::Dirty));
            let again = now + Duration::from_millis(280);
            assert_eq!(hotkey.process(press, again), Some(HotkeyAction::Start));
            assert_eq!(
                hotkey.process(release, again + Duration::from_secs(1)),
                Some(HotkeyAction::Finish)
            );
        }
    }

    #[test]
    fn stale_press_waits_for_recovery_while_anything_else_is_held() {
        let now = capture_time();
        let option = InputEvent::Flags(OPTION_KEY_MASK);
        for keyboard in [
            // Tab really is still down.
            PhysicalKeyboard {
                flags: || NO_FLAGS,
                key_down: |code| code == 48,
            },
            // Another modifier went down after the press was queued.
            PhysicalKeyboard {
                flags: || OPTION_KEY_MASK | SHIFT_KEY_MASK,
                key_down: |_| false,
            },
        ] {
            let mut hotkey = test_hotkey(false, now);
            hotkey.physical = keyboard;
            let released = command_tab(&mut hotkey, now);
            let press = released + Duration::from_millis(30);
            assert_eq!(hotkey.process(option, press), None);
            assert!(hotkey.pressed_keys.contains(&48));
            // The held press stays ignored; recovery rearms after release.
            let release = press + Duration::from_secs(1);
            assert_eq!(hotkey.process(InputEvent::Flags(NO_FLAGS), release), None);
            recover_after_neutral_window(&mut hotkey, release);
            let next = release + Duration::from_secs(1);
            assert_eq!(hotkey.process(option, next), Some(HotkeyAction::Start));
        }
    }

    #[test]
    fn stale_press_requires_a_neutral_keyboard_after_the_tracked_keys() {
        let now = capture_time();
        // A key pressed alone and then Option is a chord even if the key
        // reads up by the time the press is processed.
        let mut hotkey = test_hotkey(false, now);
        let tab = InputEvent::Key {
            code: 48,
            down: true,
            flags: NO_FLAGS,
        };
        assert_eq!(hotkey.process(InputEvent::Flags(NO_FLAGS), now), None);
        assert_eq!(hotkey.process(tab, now + Duration::from_millis(10)), None);
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK),
                now + Duration::from_millis(40)
            ),
            None
        );

        // Shift went down and up again while Option-Command was assembled.
        let mut hotkey = DictationHotkey::with_binding(false, now, true, option_command_binding());
        let released = command_tab(&mut hotkey, now);
        for (offset, flags) in [
            (10, SHIFT_KEY_MASK),
            (20, SHIFT_KEY_MASK | OPTION_KEY_MASK),
            (30, OPTION_KEY_MASK),
            (40, OPTION_KEY_MASK | COMMAND_KEY_MASK),
        ] {
            assert_eq!(
                hotkey.process(
                    InputEvent::Flags(flags),
                    released + Duration::from_millis(offset)
                ),
                None
            );
        }
        // Without Shift, the same chord starts.
        let mut hotkey = DictationHotkey::with_binding(false, now, true, option_command_binding());
        let released = command_tab(&mut hotkey, now);
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK),
                released + Duration::from_millis(10)
            ),
            None
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK | COMMAND_KEY_MASK),
                released + Duration::from_millis(20)
            ),
            Some(HotkeyAction::Start)
        );
    }

    #[test]
    fn stale_press_finishes_a_lock_and_leaves_escape_unchanged() {
        let now = capture_time();
        let option = InputEvent::Flags(OPTION_KEY_MASK);
        let neutral = InputEvent::Flags(NO_FLAGS);
        let escape = |down| InputEvent::Key {
            code: ESCAPE_KEY_CODE,
            down,
            flags: NO_FLAGS,
        };

        // Command-Tab while locked: the next press finishes the lock at once.
        let mut hotkey = test_hotkey(false, now);
        hotkey.state = State::Locked;
        let released = command_tab(&mut hotkey, now);
        assert!(hotkey.is_locked());
        let press = released + Duration::from_millis(30);
        assert_eq!(hotkey.process(option, press), Some(HotkeyAction::Finish));
        assert!(!hotkey.is_recording());
        assert!(hotkey.pressed_keys.is_empty());
        // An older queued edge cannot restart it.
        assert_eq!(hotkey.process(option, released), None);
        assert_eq!(
            hotkey.process(neutral, press + Duration::from_millis(80)),
            None
        );
        assert_eq!(
            hotkey.process(option, press + Duration::from_secs(1)),
            Some(HotkeyAction::Start)
        );

        // Escape still cancels a lock that tracks a stale key.
        let mut hotkey = test_hotkey(false, now);
        hotkey.state = State::Locked;
        let released = command_tab(&mut hotkey, now);
        assert_eq!(
            hotkey.process(escape(true), released + Duration::from_millis(50)),
            Some(HotkeyAction::Cancel)
        );

        // After a resynchronized press, double-tap lock and Escape behave as
        // they do for any fresh press.
        let mut hotkey = test_hotkey(false, now);
        let released = command_tab(&mut hotkey, now);
        let first = released + Duration::from_millis(30);
        let ms = |offset| first + Duration::from_millis(offset);
        assert_eq!(hotkey.process(option, first), Some(HotkeyAction::Start));
        assert_eq!(hotkey.process(neutral, ms(80)), Some(HotkeyAction::Finish));
        assert_eq!(hotkey.process(option, ms(180)), Some(HotkeyAction::Start));
        assert_eq!(hotkey.process(neutral, ms(260)), None);
        assert!(hotkey.is_locked());
        assert_eq!(
            hotkey.process(escape(true), ms(1_000)),
            Some(HotkeyAction::Cancel)
        );
        assert_eq!(hotkey.process(escape(false), ms(1_050)), None);
        assert_eq!(hotkey.process(option, ms(2_000)), Some(HotkeyAction::Start));
    }

    #[test]
    fn tap_or_hold_finishes_after_command_tab_while_locked() {
        let now = capture_time();
        let option = InputEvent::Flags(OPTION_KEY_MASK);
        let neutral = InputEvent::Flags(NO_FLAGS);
        for physical_still_down in [false, true] {
            let mut hotkey = tap_mode(option_binding());
            assert_eq!(hotkey.process(option, now), Some(HotkeyAction::Start));
            assert_eq!(
                hotkey.process(neutral, now + Duration::from_millis(80)),
                None
            );
            assert!(hotkey.is_locked());
            if physical_still_down {
                // Tab really is still down: the press waits, as before.
                hotkey.physical = PhysicalKeyboard {
                    flags: || NO_FLAGS,
                    key_down: |code| code == 48,
                };
            }
            let released = command_tab(&mut hotkey, now + Duration::from_secs(1));
            assert!(hotkey.is_locked());
            let press = released + Duration::from_secs(1);
            let expected = (!physical_still_down).then_some(HotkeyAction::Finish);
            assert_eq!(hotkey.process(option, press), expected);
            assert_eq!(hotkey.is_recording(), physical_still_down);
            assert_eq!(
                hotkey.process(neutral, press + Duration::from_millis(80)),
                None
            );
            assert_eq!(hotkey.is_recording(), physical_still_down);
        }
    }

    #[test]
    fn typing_after_command_tab_does_not_block_the_next_press() {
        let now = capture_time();
        let key = |code, down, flags| InputEvent::Key { code, down, flags };
        for binding in [option_binding(), key_binding(96)] {
            let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
            let released = command_tab(&mut hotkey, now);
            if binding.key_code.is_some() {
                // Tracked keys block a key binding only from Dirty, as a
                // Command-Tab during the press leaves it.
                hotkey.suppress_until_release();
            }
            // "hI" and Return in the new app.
            for (offset, event) in [
                (20, key(4, true, NO_FLAGS)),
                (40, key(4, false, NO_FLAGS)),
                (60, InputEvent::Flags(SHIFT_KEY_MASK)),
                (70, key(34, true, SHIFT_KEY_MASK)),
                (90, key(34, false, SHIFT_KEY_MASK)),
                (100, InputEvent::Flags(NO_FLAGS)),
                (150, key(36, true, NO_FLAGS)),
                (170, key(36, false, NO_FLAGS)),
            ] {
                assert_eq!(
                    hotkey.process(event, released + Duration::from_millis(offset)),
                    None
                );
            }
            assert!(hotkey.pressed_keys.contains(&48));
            let (press, release) = match binding.key_code {
                None => (
                    InputEvent::Flags(OPTION_KEY_MASK),
                    InputEvent::Flags(NO_FLAGS),
                ),
                Some(code) => (key(code, true, NO_FLAGS), key(code, false, NO_FLAGS)),
            };
            let pressed = released + Duration::from_millis(200);
            assert_eq!(hotkey.process(press, pressed), Some(HotkeyAction::Start));
            assert_eq!(
                hotkey.process(release, pressed + Duration::from_secs(1)),
                Some(HotkeyAction::Finish)
            );
        }
    }

    #[test]
    fn a_delayed_release_cannot_untrack_a_resynchronized_key_press() {
        let now = capture_time();
        let f5 = |down| InputEvent::Key {
            code: 96,
            down,
            flags: NO_FLAGS,
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, key_binding(96));
        let released = command_tab(&mut hotkey, now);
        hotkey.suppress_until_release();
        let press = released + Duration::from_millis(30);
        assert_eq!(hotkey.process(f5(true), press), Some(HotkeyAction::Start));
        // An older release delivered late.
        assert_eq!(
            hotkey.process(
                f5(false),
                press.checked_sub(Duration::from_millis(10)).unwrap()
            ),
            None
        );
        assert!(hotkey.pressed_keys.contains(&96));
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(NO_FLAGS),
                press + Duration::from_millis(50)
            ),
            None
        );
        assert!(hotkey.is_recording());
        assert_eq!(
            hotkey.process(f5(false), press + Duration::from_secs(1)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn a_chord_at_the_resynchronized_press_still_discards_it() {
        let now = capture_time();
        for chord in [
            InputEvent::MouseDown,
            InputEvent::Key {
                code: 18,
                down: true,
                flags: OPTION_KEY_MASK,
            },
            InputEvent::Flags(OPTION_KEY_MASK | COMMAND_KEY_MASK),
        ] {
            let mut hotkey = test_hotkey(false, now);
            let released = command_tab(&mut hotkey, now);
            let press = released + Duration::from_millis(30);
            assert_eq!(
                hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), press),
                Some(HotkeyAction::Start)
            );
            assert_eq!(hotkey.process(chord, press), Some(HotkeyAction::Discard));
        }
    }

    #[test]
    fn fenced_and_pre_reset_modifier_edges_are_not_neutral_evidence() {
        let option = InputEvent::Flags(OPTION_KEY_MASK);
        let neutral = InputEvent::Flags(NO_FLAGS);

        // A modifier edge from before a recovery arrives after it and leaves
        // the sampled history alone.
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        command_tab(&mut hotkey, now);
        let repaired = recover_after_neutral_window(&mut hotkey, now + Duration::from_secs(1));
        let before = |ms| repaired.checked_sub(Duration::from_millis(ms)).unwrap();
        assert_eq!(hotkey.process(option, before(50)), None);
        assert_eq!(hotkey.modifier_history.flags, NO_FLAGS);
        assert_eq!(hotkey.modifier_history.since_neutral, NO_FLAGS);
        assert_eq!(hotkey.modifier_history.neutral_at, Some(repaired));

        // A neutral edge queued before the tap was disabled.
        let now = CaptureInstant::now();
        let mut hotkey = test_hotkey(false, now);
        command_tab(
            &mut hotkey,
            now.checked_sub(Duration::from_secs(1)).unwrap(),
        );
        assert_eq!(hotkey.process(InputEvent::TapDisabled, now), None);
        assert_eq!(
            hotkey.process(
                neutral,
                now.checked_sub(Duration::from_millis(500)).unwrap()
            ),
            None
        );
        let press = CaptureInstant::now() + Duration::from_secs(1);
        assert_eq!(hotkey.process(option, press), None);
        assert!(hotkey.pressed_keys.contains(&48));

        // Suspending forgets a modifier it may never see released.
        let mut hotkey = test_hotkey(false, now);
        hotkey.track_key_state(option, now);
        hotkey.suspend();
        assert_eq!(hotkey.modifier_history.flags, NO_FLAGS);
        assert_eq!(hotkey.modifier_history.neutral_at, None);
    }

    #[test]
    fn the_listener_resyncs_from_the_predictors_physical_reading() {
        let now = capture_time();
        let fn_down = InputEvent::Flags(FUNCTION_KEY_MASK);
        let released = PhysicalKeyboard {
            flags: || NO_FLAGS,
            key_down: |_| false,
        };
        // By the time the listener runs, Tab reads down again.
        let held_later = PhysicalKeyboard {
            flags: || NO_FLAGS,
            key_down: |code| code == 48,
        };
        let mut predictor = DictationHotkey::with_binding(false, now, true, function_binding());
        predictor.physical = released;
        let at = command_tab(&mut predictor, now) + Duration::from_millis(200);
        predictor.physical_read = None;
        assert_eq!(predictor.process(fn_down, at), Some(HotkeyAction::Start));
        let reading = predictor.take_physical_read();
        assert_eq!(reading.and_then(|sample| sample.key(48)), Some(false));

        let mut listener = DictationHotkey::with_binding(false, now, true, function_binding());
        listener.physical = held_later;
        command_tab(&mut listener, now);
        assert_eq!(
            listener.process_with_physical(fn_down, at, reading),
            Some(HotkeyAction::Start)
        );

        // Without the shared reading the listener would disagree.
        let mut alone = DictationHotkey::with_binding(false, now, true, function_binding());
        alone.physical = held_later;
        command_tab(&mut alone, now);
        assert_eq!(alone.process_with_physical(fn_down, at, None), None);
    }

    #[test]
    fn a_latched_key_without_key_repeats_stops_blocking_the_shortcut() {
        let now = capture_time();
        let fn_down = InputEvent::Flags(FUNCTION_KEY_MASK);
        let neutral = InputEvent::Flags(NO_FLAGS);
        // Both system key states keep reading Tab down after its release was
        // missed, and no key repeat ever arrives.
        let latched_tab = PhysicalKeyboard {
            flags: || NO_FLAGS,
            key_down: |code| code == 48,
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, function_binding());
        hotkey.physical = latched_tab;
        let released = command_tab(&mut hotkey, now);
        let soon = released + Duration::from_secs(1);
        assert_eq!(hotkey.process(fn_down, soon), None);
        assert_eq!(
            hotkey.process(neutral, soon + Duration::from_millis(100)),
            None
        );
        let later = released + TRACKED_KEY_REPEAT_TIMEOUT;
        assert_eq!(hotkey.process(fn_down, later), Some(HotkeyAction::Start));
        assert!(hotkey.pressed_keys.is_empty());
        assert_eq!(
            hotkey.process(neutral, later + Duration::from_secs(1)),
            Some(HotkeyAction::Finish)
        );

        // A Tab really held keeps repeating, so it still blocks the press.
        let mut hotkey = DictationHotkey::with_binding(false, now, true, function_binding());
        hotkey.physical = latched_tab;
        let released = command_tab(&mut hotkey, now);
        let repeat = InputEvent::Key {
            code: 48,
            down: true,
            flags: NO_FLAGS,
        };
        let repeated = released + Duration::from_secs(4);
        assert_eq!(hotkey.process(repeat, repeated), None);
        assert_eq!(
            hotkey.process(neutral, repeated + Duration::from_millis(100)),
            None
        );
        assert_eq!(
            hotkey.process(fn_down, released + TRACKED_KEY_REPEAT_TIMEOUT),
            None
        );
        assert!(hotkey.pressed_keys.contains(&48));
    }

    #[test]
    fn function_recovery_preserves_unknown_and_flags_only_fn_holds() {
        let now = capture_time();
        for observed in [false, true] {
            let mut hotkey = test_hotkey(false, now);
            if observed {
                hotkey.track_key_state(InputEvent::Flags(FUNCTION_KEY_MASK), now);
                // An older neutral modifier event cannot erase the Fn press.
                hotkey.track_key_state(InputEvent::Flags(0), CaptureInstant::ZERO);
            }
            hotkey.suppress_until_release();
            for offset in [0, 100, 1_000] {
                hotkey.recover_stale_keys_with(
                    || now + Duration::from_millis(offset),
                    || FUNCTION_KEY_MASK,
                    |_| false,
                );
                assert!(matches!(hotkey.state, State::Dirty));
            }
            // A missed Fn release must not turn the observation itself into a latch.
            let neutral = now + Duration::from_secs(2);
            hotkey.recover_stale_keys_with(|| neutral, || 0, |_| false);
            hotkey.recover_stale_keys_with(
                || neutral + STALE_KEY_NEUTRAL_DURATION,
                || 0,
                |_| false,
            );
            assert!(matches!(hotkey.state, State::Idle { .. }));
            hotkey.suppress_until_release();
            // A later explicit modifier release allows the navigation metadata
            // to be ignored without changing ordinary key-event Fn matching.
            let released = now + Duration::from_secs(3);
            hotkey.track_key_state(InputEvent::Flags(0), released);
            hotkey.recover_stale_keys_with(|| released, || FUNCTION_KEY_MASK, |_| false);
            hotkey.recover_stale_keys_with(
                || released + STALE_KEY_NEUTRAL_DURATION,
                || FUNCTION_KEY_MASK,
                |_| false,
            );
            assert!(matches!(hotkey.state, State::Idle { .. }));
        }
    }

    #[test]
    fn blind_input_periods_invalidate_function_modifier_evidence() {
        for reset in 0..3 {
            let mut hotkey = test_hotkey(false, CaptureInstant::ZERO);
            hotkey.track_key_state(InputEvent::Flags(0), CaptureInstant::ZERO);
            match reset {
                0 => {
                    hotkey.suspend();
                }
                1 => {
                    hotkey.process(InputEvent::TapDisabled, CaptureInstant::ZERO);
                }
                _ => {
                    hotkey.track_key_state(InputEvent::TapDisabled, CaptureInstant::ZERO);
                }
            }
            let invalidated = hotkey.function_modifier.0;
            hotkey.track_key_state(
                InputEvent::Flags(0),
                invalidated.checked_sub(Duration::from_nanos(1)).unwrap(),
            );
            hotkey.suppress_until_release();
            hotkey.recover_stale_keys_with(|| invalidated, || FUNCTION_KEY_MASK, |_| false);
            hotkey.recover_stale_keys_with(
                || invalidated + STALE_KEY_NEUTRAL_DURATION,
                || FUNCTION_KEY_MASK,
                |_| false,
            );
            assert!(matches!(hotkey.state, State::Dirty));
        }
    }

    #[test]
    fn function_key_chord_still_uses_function_flags_on_key_events() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            key_code: Some(49),
            ..function_binding()
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, false, binding);
        assert_eq!(
            hotkey.process(InputEvent::Flags(FUNCTION_KEY_MASK), now),
            None
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: 49,
                    down: true,
                    flags: FUNCTION_KEY_MASK
                },
                now
            ),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: 49,
                    down: false,
                    flags: FUNCTION_KEY_MASK
                },
                now + Duration::from_secs(1)
            ),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn blocked_modifier_recovery_requires_a_fully_neutral_keyboard() {
        let now = capture_time();
        for (flags, held_key) in [
            (OPTION_KEY_MASK, None),
            (0, Some(48)),
            (FUNCTION_KEY_MASK, Some(63)),
            (FUNCTION_KEY_MASK | (1 << 21), Some(63)),
        ] {
            let mut hotkey = test_hotkey(false, now);
            hotkey.track_key_state(InputEvent::Flags(0), now);
            hotkey.suppress_until_release();
            for offset in [0, 100, 1_000] {
                hotkey.recover_stale_keys_with(
                    || now + Duration::from_millis(offset),
                    || flags,
                    |code| held_key == Some(code),
                );
                assert!(matches!(hotkey.state, State::Dirty));
            }
            let neutral = now + Duration::from_secs(2);
            hotkey.recover_stale_keys_with(|| neutral, || 0, |_| false);
            hotkey.recover_stale_keys_with(|| neutral + Duration::from_millis(99), || 0, |_| false);
            assert!(matches!(hotkey.state, State::Dirty));
            hotkey.recover_stale_keys_with(
                || neutral + STALE_KEY_NEUTRAL_DURATION,
                || 0,
                |_| false,
            );
            assert!(matches!(hotkey.state, State::Idle { .. }));
        }
    }

    #[test]
    fn stale_key_recovery_does_not_reinterpret_delayed_chords() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        let key = |down| InputEvent::Key {
            code: 0,
            down,
            flags: OPTION_KEY_MASK,
        };
        hotkey.process(key(true), now);
        let first = now + Duration::from_secs(1);
        let repaired = first + STALE_KEY_NEUTRAL_DURATION;
        hotkey.recover_stale_keys_with(|| first, || 0, |_| false);
        hotkey.recover_stale_keys_with(|| repaired, || 0, |_| false);
        for (offset, event) in [
            (10, key(true)),
            (20, InputEvent::Flags(OPTION_KEY_MASK)),
            (30, key(false)),
            (40, InputEvent::Flags(0)),
        ] {
            assert_eq!(
                hotkey.process(event, now + Duration::from_millis(offset)),
                None
            );
        }
        assert!(!hotkey.is_recording());
        assert!(hotkey.pressed_keys.is_empty());
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK),
                repaired + Duration::from_millis(1)
            ),
            None
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(0), repaired + Duration::from_millis(2)),
            None
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK),
                repaired + Duration::from_millis(3)
            ),
            Some(HotkeyAction::Start)
        );
    }

    #[test]
    fn stale_key_recovery_retains_edges_inside_the_sample_window() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        hotkey.process(
            InputEvent::Key {
                code: 0,
                down: true,
                flags: 0,
            },
            now,
        );
        let repaired = now + STALE_KEY_NEUTRAL_DURATION;
        hotkey.recover_stale_keys_with(|| now, || 0, |_| false);
        hotkey.recover_stale_keys_with(|| repaired, || 0, |_| false);
        // This new key went down after its native query but before sampling ended.
        let key = |down| InputEvent::Key {
            code: 1,
            down,
            flags: 0,
        };
        assert_eq!(hotkey.process(key(true), repaired), None);
        assert!(hotkey.pressed_keys.contains(&1));
        let later = repaired + Duration::from_millis(1);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), later),
            None
        );
        assert_eq!(hotkey.process(InputEvent::Flags(0), later), None);
        assert!(matches!(hotkey.state, State::Dirty));
        assert_eq!(hotkey.process(key(false), later), None);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), later),
            Some(HotkeyAction::Start)
        );
    }

    #[test]
    fn stale_key_recovery_old_release_cannot_erase_a_fresh_press() {
        for binding in [
            option_binding(),
            RuntimeHotkey {
                modifiers: Default::default(),
                key_code: Some(97),
            },
        ] {
            let now = capture_time();
            let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
            let key = |down| InputEvent::Key {
                code: 97,
                down,
                flags: 0,
            };
            hotkey.process(
                InputEvent::Key {
                    code: 0,
                    down: true,
                    flags: 0,
                },
                now,
            );
            let fence = now + STALE_KEY_NEUTRAL_DURATION;
            hotkey.recover_stale_keys_with(|| now, || 0, |_| false);
            hotkey.recover_stale_keys_with(|| fence, || 0, |_| false);
            let fresh = fence + Duration::from_millis(1);
            hotkey.process(key(true), fresh);
            assert_eq!(hotkey.process(key(false), now), None);
            assert!(hotkey.pressed_keys.contains(&97));
            assert_eq!(hotkey.process(InputEvent::Flags(0), fresh), None);
            if binding.key_code.is_none() {
                assert_eq!(
                    hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), fresh),
                    None
                );
            } else {
                assert!(hotkey.is_recording());
                assert_eq!(
                    hotkey.process(key(false), fresh + Duration::from_secs(1)),
                    Some(HotkeyAction::Finish)
                );
            }
        }
    }

    #[test]
    fn stale_key_recovery_protects_programmatic_key_transitions() {
        for down in [false, true] {
            let now = capture_time();
            let key = |down| InputEvent::Key {
                code: 0,
                down,
                flags: 0,
            };
            let mut hotkey = test_hotkey(false, now);
            hotkey.process(key(true), now);
            let fence = now + STALE_KEY_NEUTRAL_DURATION;
            hotkey.recover_stale_keys_with(|| now, || 0, |_| false);
            hotkey.recover_stale_keys_with(|| fence, || 0, |_| false);
            hotkey.track_key_state(key(down), fence + Duration::from_millis(1));
            assert_eq!(hotkey.track_key_state(key(!down), now), None);
            assert_eq!(hotkey.pressed_keys.contains(&0), down);
        }
    }

    #[test]
    fn programmatic_ownership_disarms_pending_double_taps_without_losing_held_keys() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: Default::default(),
            key_code: Some(97),
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
        hotkey.set_double_tap_only(true);
        let key = |code, down| InputEvent::Key {
            code,
            down,
            flags: 0,
        };
        assert_eq!(hotkey.process(key(97, true), now), None);
        assert!(matches!(hotkey.state, State::FirstTapPressed));
        hotkey.disarm_pending_gesture();
        assert!(hotkey.pressed_keys.contains(&97));
        hotkey.track_key_state(key(97, false), now + Duration::from_millis(80));
        let later = now + Duration::from_secs(5);
        for (offset, event) in [
            (0, key(0, true)),
            (10, key(0, false)),
            (20, key(97, true)),
            (80, key(97, false)),
        ] {
            assert_eq!(
                hotkey.process(event, later + Duration::from_millis(offset)),
                None
            );
        }
        assert!(!hotkey.is_recording());
        assert_eq!(
            hotkey.process(key(97, true), later + Duration::from_millis(180)),
            None
        );
        assert_eq!(
            hotkey.process(key(97, false), later + Duration::from_millis(260)),
            Some(HotkeyAction::Start)
        );
        hotkey.disarm_pending_gesture();
        assert!(
            hotkey.is_recording(),
            "disarming pending gestures must not end a capture"
        );
    }

    #[test]
    fn programmatic_ownership_preserves_dirty_chord_suppression() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK | SHIFT_KEY_MASK),
                now + Duration::from_millis(50)
            ),
            Some(HotkeyAction::Discard)
        );
        hotkey.disarm_pending_gesture();
        let later = now + Duration::from_secs(1);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), later),
            None
        );
        assert_eq!(hotkey.process(InputEvent::Flags(0), later), None);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), later),
            Some(HotkeyAction::Start)
        );
    }

    #[test]
    fn stale_key_recovery_requires_complete_neutrality_and_no_intervening_input() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        hotkey.process(
            InputEvent::Key {
                code: 0,
                down: true,
                flags: 0,
            },
            now,
        );
        hotkey.recover_stale_keys_with(|| now, || 0, |_| false);
        let later = now + Duration::from_secs(1);
        // An untracked held key must prevent repair as well.
        hotkey.recover_stale_keys_with(|| later, || 0, |code| code == 1);
        assert!(hotkey.stale_keys_neutral_since.is_none());
        assert!(hotkey.pressed_keys.contains(&0));
        hotkey.recover_stale_keys_with(|| later, || 0, |_| false);
        hotkey.process(InputEvent::MouseDown, later);
        hotkey.recover_stale_keys_with(|| later + STALE_KEY_NEUTRAL_DURATION, || 0, |_| false);
        assert!(hotkey.pressed_keys.contains(&0));
        let mut flags = [0, OPTION_KEY_MASK].into_iter();
        hotkey.recover_stale_keys_with(
            || later + Duration::from_secs(1),
            || flags.next().unwrap(),
            |_| false,
        );
        assert!(hotkey.stale_keys_neutral_since.is_none());
        assert!(hotkey.pressed_keys.contains(&0));
    }

    #[test]
    fn stale_key_recovery_never_polls_holds_or_pending_gestures() {
        let now = capture_time();
        for state in [
            State::Recording {
                started_at: now,
                previous_release: None,
            },
            State::FirstTapPressed,
            State::AwaitingSecondTap { released_at: now },
            State::SecondTapPressed {
                first_released_at: now,
            },
        ] {
            let mut hotkey = test_hotkey(false, now);
            hotkey.state = state;
            hotkey.pressed_keys.insert(0);
            let was_recording = hotkey.is_recording();
            hotkey.recover_stale_keys_with(
                || panic!("clock must not be polled"),
                || panic!("flags must not be polled"),
                |_| panic!("keys must not be polled"),
            );
            assert_eq!(hotkey.is_recording(), was_recording);
            assert!(hotkey.pressed_keys.contains(&0));
        }
        // A lock with accurate tracking has nothing to repair.
        let mut hotkey = test_hotkey(false, now);
        hotkey.state = State::Locked;
        hotkey.recover_stale_keys_with(
            || panic!("clock must not be polled"),
            || panic!("flags must not be polled"),
            |_| panic!("keys must not be polled"),
        );
        assert!(hotkey.is_recording());
    }

    #[test]
    fn locked_dictation_finishes_after_a_missing_key_release() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        let option = InputEvent::Flags(OPTION_KEY_MASK);
        let neutral = InputEvent::Flags(NO_FLAGS);
        assert_eq!(hotkey.process(option, now), Some(HotkeyAction::Start));
        let released = now + Duration::from_millis(80);
        assert_eq!(
            hotkey.process(neutral, released),
            Some(HotkeyAction::Finish)
        );
        let second = now + Duration::from_millis(180);
        assert_eq!(hotkey.process(option, second), Some(HotkeyAction::Start));
        let locked = now + Duration::from_millis(260);
        assert_eq!(hotkey.process(neutral, locked), None);
        assert!(hotkey.is_recording());

        // A key pressed while locked whose release never reaches the reducer.
        let down = InputEvent::Key {
            code: 0,
            down: true,
            flags: 0,
        };
        assert_eq!(hotkey.process(down, now + Duration::from_secs(1)), None);
        let blocked = now + Duration::from_secs(2);
        assert_eq!(hotkey.process(option, blocked), None);
        assert_eq!(
            hotkey.process(neutral, blocked + Duration::from_millis(80)),
            None
        );
        assert!(hotkey.is_recording());

        // Repair leaves the capture locked and emits no action of its own.
        let first_sample = now + Duration::from_secs(3);
        hotkey.recover_stale_keys_with(|| first_sample, || 0, |_| false);
        let held = first_sample + Duration::from_millis(50);
        hotkey.recover_stale_keys_with(|| held, || 0, |code| code == 0);
        assert!(hotkey.pressed_keys.contains(&0));
        hotkey.recover_stale_keys_with(|| held, || 0, |_| false);
        let repaired = held + STALE_KEY_NEUTRAL_DURATION;
        hotkey.recover_stale_keys_with(|| repaired, || 0, |_| false);
        assert!(hotkey.pressed_keys.is_empty());
        assert!(hotkey.is_recording());

        let finish = repaired + Duration::from_millis(1);
        assert_eq!(hotkey.process(option, finish), Some(HotkeyAction::Finish));
        assert!(!hotkey.is_recording());
    }

    #[test]
    fn stale_key_recovery_does_not_scan_a_held_key_or_disturb_a_normal_double_tap() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: Default::default(),
            key_code: Some(96),
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
        hotkey.process(
            InputEvent::Key {
                code: 0,
                down: true,
                flags: 0,
            },
            now,
        );
        let mut queried = Vec::new();
        hotkey.recover_stale_keys_with(
            || now,
            || 0,
            |code| {
                queried.push(code);
                true
            },
        );
        assert_eq!(queried, vec![0]);
        hotkey.process(
            InputEvent::Key {
                code: 0,
                down: false,
                flags: 0,
            },
            now,
        );
        let key = |down| InputEvent::Key {
            code: 96,
            down,
            flags: 0,
        };
        assert_eq!(hotkey.process(key(true), now), Some(HotkeyAction::Start));
        assert_eq!(
            hotkey.process(key(false), now + Duration::from_millis(50)),
            Some(HotkeyAction::Finish)
        );
        hotkey.recover_stale_keys_with(
            || panic!("no stale key"),
            || panic!("no stale key"),
            |_| panic!("no stale key"),
        );
        assert_eq!(
            hotkey.process(key(true), now + Duration::from_millis(100)),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(key(false), now + Duration::from_millis(150)),
            None
        );
        assert!(hotkey.is_recording());
    }

    #[test]
    fn option_press_and_release_finishes() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(NO_FLAGS), now + Duration::from_secs(1)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn key_chord_double_tap_locks_until_the_chord_is_pressed_again() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
        let event = |down| InputEvent::Key {
            code: 49,
            down,
            flags: SHIFT_KEY_MASK,
        };

        assert_eq!(hotkey.process(event(true), now), Some(HotkeyAction::Start));
        assert_eq!(
            hotkey.process(event(false), now + Duration::from_millis(70)),
            Some(HotkeyAction::Finish)
        );
        assert_eq!(
            hotkey.process(event(true), now + Duration::from_millis(150)),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(event(false), now + Duration::from_millis(230)),
            None
        );
        assert!(hotkey.is_recording());
        assert_eq!(
            hotkey.process(event(true), now + Duration::from_secs(1)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn double_tap_only_waits_for_two_complete_key_chord_taps() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
        hotkey.set_double_tap_only(true);
        let event = |down| InputEvent::Key {
            code: 49,
            down,
            flags: SHIFT_KEY_MASK,
        };

        assert_eq!(hotkey.process(event(true), now), None);
        assert!(!hotkey.is_recording());
        assert_eq!(
            hotkey.process(event(false), now + Duration::from_millis(50)),
            None
        );
        assert_eq!(
            hotkey.process(event(true), now + Duration::from_millis(150)),
            None
        );
        assert_eq!(
            hotkey.process(event(false), now + Duration::from_millis(200)),
            Some(HotkeyAction::Start)
        );
        assert!(hotkey.is_recording());
        assert_eq!(
            hotkey.process(event(true), now + Duration::from_secs(1)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn double_tap_only_restarts_with_the_first_press_after_timeout() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        for delay in [
            DoubleTapSensitivity::Normal.window(),
            Duration::from_secs(1),
        ] {
            let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
            hotkey.set_double_tap_only(true);
            let event = |down| InputEvent::Key {
                code: 49,
                down,
                flags: SHIFT_KEY_MASK,
            };

            assert_eq!(hotkey.process(event(true), now), None);
            let released_at = now + Duration::from_millis(50);
            assert_eq!(hotkey.process(event(false), released_at), None);

            let first_press = released_at + delay;
            assert_eq!(hotkey.process(event(true), first_press), None);
            assert_eq!(
                hotkey.process(event(false), first_press + Duration::from_millis(50)),
                None
            );
            assert!(!hotkey.is_recording());
            assert_eq!(
                hotkey.process(event(true), first_press + Duration::from_millis(150)),
                None
            );
            assert_eq!(
                hotkey.process(event(false), first_press + Duration::from_millis(200)),
                Some(HotkeyAction::Start)
            );
            assert!(hotkey.is_recording());
        }
    }

    #[test]
    fn each_sensitivity_uses_its_own_second_release_boundary() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let event = |down| InputEvent::Key {
            code: 49,
            down,
            flags: SHIFT_KEY_MASK,
        };
        for sensitivity in DoubleTapSensitivity::ALL {
            for double_tap_only in [false, true] {
                for inside in [false, true] {
                    let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
                    hotkey.set_double_tap_sensitivity(sensitivity);
                    hotkey.set_double_tap_only(double_tap_only);
                    hotkey.process(event(true), now);
                    let first_release = now + Duration::from_millis(50);
                    hotkey.process(event(false), first_release);
                    hotkey.process(
                        event(true),
                        first_release + (sensitivity.window() - Duration::from_millis(50)),
                    );
                    let second_release = first_release
                        + (sensitivity.window() - Duration::from_millis(u64::from(inside)));
                    let action = hotkey.process(event(false), second_release);
                    assert_eq!(
                        hotkey.is_recording(),
                        inside,
                        "{sensitivity:?}, double_tap_only={double_tap_only}"
                    );
                    assert_eq!(
                        action,
                        match (double_tap_only, inside) {
                            (true, true) => Some(HotkeyAction::Start),
                            (false, false) => Some(HotkeyAction::Finish),
                            _ => None,
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn changing_sensitivity_discards_every_pending_double_tap_only_gesture() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let event = |down| InputEvent::Key {
            code: 49,
            down,
            flags: SHIFT_KEY_MASK,
        };
        for observed in 1..=3 {
            let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
            hotkey.set_double_tap_only(true);
            for (down, ms) in [(true, 0), (false, 50), (true, 150)]
                .into_iter()
                .take(observed)
            {
                assert_eq!(
                    hotkey.process(event(down), now + Duration::from_millis(ms)),
                    None
                );
            }
            hotkey.set_double_tap_sensitivity(DoubleTapSensitivity::Tolerant);
            assert_eq!(
                hotkey.process(event(false), now + Duration::from_millis(200)),
                None
            );
            assert!(!hotkey.is_recording());
            for (down, ms) in [(true, 1_000), (false, 1_050), (true, 1_300)] {
                assert_eq!(
                    hotkey.process(event(down), now + Duration::from_millis(ms)),
                    None
                );
            }
            assert_eq!(
                hotkey.process(event(false), now + Duration::from_millis(1_450)),
                Some(HotkeyAction::Start)
            );
        }
    }

    #[test]
    fn sensitivity_changes_forget_previous_taps_but_preserve_active_capture() {
        let now = capture_time();
        for change_during_hold in [false, true] {
            let mut hotkey = test_hotkey(false, now);
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now);
            hotkey.process(InputEvent::Flags(0), now + Duration::from_millis(50));
            if !change_during_hold {
                hotkey.set_double_tap_sensitivity(DoubleTapSensitivity::Tolerant);
            }
            assert_eq!(
                hotkey.process(
                    InputEvent::Flags(OPTION_KEY_MASK),
                    now + Duration::from_millis(100)
                ),
                Some(HotkeyAction::Start)
            );
            if change_during_hold {
                hotkey.set_double_tap_sensitivity(DoubleTapSensitivity::Tolerant);
            }
            assert!(hotkey.is_recording());
            assert_eq!(
                hotkey.process(InputEvent::Flags(0), now + Duration::from_millis(200)),
                Some(HotkeyAction::Finish)
            );
            assert!(!hotkey.is_recording());
        }

        let mut locked = test_hotkey(false, now);
        for (flags, ms) in [
            (OPTION_KEY_MASK, 0),
            (0, 50),
            (OPTION_KEY_MASK, 100),
            (0, 150),
        ] {
            locked.process(InputEvent::Flags(flags), now + Duration::from_millis(ms));
        }
        assert!(locked.is_recording());
        locked.set_double_tap_sensitivity(DoubleTapSensitivity::Short);
        assert!(locked.is_recording());
        assert_eq!(
            locked.process(
                InputEvent::Flags(OPTION_KEY_MASK),
                now + Duration::from_millis(800)
            ),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn reapplying_the_same_sensitivity_does_not_interrupt_double_tap() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now);
        hotkey.process(InputEvent::Flags(0), now + Duration::from_millis(50));
        hotkey.set_double_tap_sensitivity(DoubleTapSensitivity::Normal);
        hotkey.process(
            InputEvent::Flags(OPTION_KEY_MASK),
            now + Duration::from_millis(100),
        );
        hotkey.set_double_tap_sensitivity(DoubleTapSensitivity::Normal);
        assert_eq!(
            hotkey.process(InputEvent::Flags(0), now + Duration::from_millis(200)),
            None
        );
        assert!(hotkey.is_recording());
    }

    #[test]
    fn double_tap_only_timeout_and_unrelated_chord_never_start_capture() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
        hotkey.set_double_tap_only(true);
        let trigger = |down| InputEvent::Key {
            code: 49,
            down,
            flags: SHIFT_KEY_MASK,
        };

        hotkey.process(trigger(true), now);
        hotkey.process(trigger(false), now + Duration::from_millis(50));
        assert_eq!(
            hotkey.process(trigger(true), now + Duration::from_millis(400)),
            None
        );
        assert!(!hotkey.is_recording());

        hotkey.process(trigger(true), now + Duration::from_millis(500));
        hotkey.process(trigger(false), now + Duration::from_millis(550));
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: 11,
                    down: true,
                    flags: 0,
                },
                now + Duration::from_millis(600),
            ),
            None
        );
        assert!(!hotkey.is_recording());

        let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
        hotkey.set_double_tap_only(true);
        hotkey.process(trigger(true), now);
        hotkey.process(trigger(false), now + Duration::from_millis(50));
        hotkey.process(trigger(true), now + Duration::from_millis(150));
        assert_eq!(
            hotkey.process(trigger(false), now + Duration::from_millis(400)),
            None
        );
        assert!(!hotkey.is_recording());
    }

    #[test]
    fn modifier_chord_requires_the_exact_binding_to_start() {
        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(CONTROL_KEY_MASK | SHIFT_KEY_MASK),
            key_code: None,
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);

        assert_eq!(
            hotkey.process(InputEvent::Flags(CONTROL_KEY_MASK), now),
            None
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(CONTROL_KEY_MASK | SHIFT_KEY_MASK),
                now + Duration::from_millis(50),
            ),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(SHIFT_KEY_MASK),
                now + Duration::from_secs(1),
            ),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn remapped_control_does_not_start_or_hold_right_control_dictation() {
        use crate::app_settings::{HotkeyModifiers, ModifierSide, RIGHT_CONTROL_MASK};

        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: HotkeyModifiers {
                control: Some(ModifierSide::Right),
                ..Default::default()
            },
            key_code: None,
        };
        let mut hotkey = DictationHotkey::with_binding(false, now, false, binding);
        // Remapped Caps Lock may carry the general Control flag without a side.
        assert_eq!(
            hotkey.process(InputEvent::Flags(CONTROL_KEY_MASK), now),
            None
        );
        assert!(!hotkey.is_recording());
        assert_eq!(hotkey.process(InputEvent::Flags(0), now), None);
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(CONTROL_KEY_MASK | RIGHT_CONTROL_MASK),
                now
            ),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(CONTROL_KEY_MASK),
                now + Duration::from_secs(1)
            ),
            Some(HotkeyAction::Finish)
        );

        let mut either = DictationHotkey::with_binding(
            false,
            now,
            false,
            RuntimeHotkey {
                modifiers: HotkeyModifiers {
                    control: Some(ModifierSide::Either),
                    ..Default::default()
                },
                key_code: None,
            },
        );
        assert_eq!(
            either.process(InputEvent::Flags(CONTROL_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            either.process(InputEvent::Flags(0), now + Duration::from_secs(1)),
            Some(HotkeyAction::Finish)
        );
    }

    #[test]
    fn tap_failure_cancels_recording() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(InputEvent::TapDisabled, CaptureInstant::ZERO),
            Some(HotkeyAction::Cancel)
        );
        assert!(!hotkey.is_recording());
    }

    #[test]
    fn suppressed_chords_do_not_activate_a_remaining_option_modifier() {
        let now = capture_time();
        let chord = OPTION_KEY_MASK | COMMAND_KEY_MASK;
        let mut hotkey = test_hotkey(false, now);
        hotkey.suppress_until_release();
        assert_eq!(hotkey.process(InputEvent::Flags(chord), now), None);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            None
        );
        assert_eq!(hotkey.process(InputEvent::Flags(0), now), None);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
    }

    #[test]
    fn waiting_for_release_does_not_block_explicit_paste() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        hotkey.suppress_until_release();
        let binding = HotkeyBinding::paste_last_default();
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: binding.key.unwrap().code,
                    down: true,
                    flags: OPTION_KEY_MASK | SHIFT_KEY_MASK,
                },
                now
            ),
            Some(HotkeyAction::PasteLast)
        );
    }

    #[test]
    fn option_double_tap_locks_until_option_is_pressed_again() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);

        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(InputEvent::Flags(NO_FLAGS), now + Duration::from_millis(80)),
            Some(HotkeyAction::Finish)
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK),
                now + Duration::from_millis(180)
            ),
            Some(HotkeyAction::Start)
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(NO_FLAGS),
                now + Duration::from_millis(260)
            ),
            None
        );
        assert!(hotkey.is_recording());
        assert_eq!(
            hotkey.process(InputEvent::MouseDown, now + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK),
                now + Duration::from_secs(2)
            ),
            Some(HotkeyAction::Finish)
        );
        assert!(!hotkey.is_recording());
    }

    #[test]
    fn second_tap_finishes_as_press_and_hold_when_double_tap_cannot_lock() {
        let now = capture_time();
        // Double-tap lock disabled, or enabled with the second release outside its window.
        for (double_tap_enabled, second_release_ms) in [(false, 260), (true, 450)] {
            let mut hotkey =
                DictationHotkey::with_binding(false, now, double_tap_enabled, option_binding());

            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now);
            hotkey.process(InputEvent::Flags(NO_FLAGS), now + Duration::from_millis(80));
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK),
                now + Duration::from_millis(180),
            );
            assert_eq!(
                hotkey.process(
                    InputEvent::Flags(NO_FLAGS),
                    now + Duration::from_millis(second_release_ms)
                ),
                Some(HotkeyAction::Finish),
                "double_tap_enabled={double_tap_enabled}"
            );
            assert!(!hotkey.is_recording());
        }
    }

    #[test]
    fn live_double_tap_only_change_preserves_capture_until_release_or_escape() {
        use crate::dictation::{DictationCapture, Finish};

        let now = capture_time();
        let binding = RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(SHIFT_KEY_MASK),
            key_code: Some(49),
        };
        for cancel in [false, true] {
            let mut hotkey = DictationHotkey::with_binding(false, now, true, binding);
            let mut capture = DictationCapture::new(16_000);
            let key = |code, down| InputEvent::Key {
                code,
                down,
                flags: SHIFT_KEY_MASK,
            };
            assert_eq!(
                hotkey.process(key(49, true), now),
                Some(HotkeyAction::Start)
            );
            capture.start_at(now);
            capture.ingest(&[0.5; 8_000], now + Duration::from_millis(500));

            hotkey.set_double_tap_only(true);
            hotkey.set_double_tap_only(true);
            assert!(hotkey.is_recording());
            assert!(capture.is_recording());

            let ended_at = now + Duration::from_millis(600);
            capture.ingest(&[0.5; 1_600], ended_at);
            let event = if cancel {
                key(ESCAPE_KEY_CODE, true)
            } else {
                key(49, false)
            };
            let action = hotkey.process(event, ended_at);
            if cancel {
                assert_eq!(action, Some(HotkeyAction::Cancel));
                capture.cancel();
                hotkey.process(key(ESCAPE_KEY_CODE, false), ended_at);
                hotkey.process(key(49, false), ended_at);
            } else {
                assert_eq!(action, Some(HotkeyAction::Finish));
                let Finish::Transcribe(clip) = capture.finish(ended_at) else {
                    panic!("the active hold must finish after changing double-tap-only");
                };
                assert_eq!(clip.duration_ms(), 600);
            }
            assert!(!hotkey.is_recording());
            assert!(!capture.is_recording());

            hotkey.process(InputEvent::Flags(0), ended_at);
            assert_eq!(
                hotkey.process(key(49, true), now + Duration::from_secs(1)),
                None,
                "the next gesture must use double-tap-only"
            );
            assert!(!hotkey.is_recording());
        }
    }

    #[test]
    fn live_double_tap_disable_prevents_the_second_release_from_locking() {
        use crate::dictation::{DictationCapture, Finish};

        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        let mut capture = DictationCapture::new(16_000);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now),
            Some(HotkeyAction::Start)
        );
        capture.start_at(now);
        let first_release = now + Duration::from_millis(80);
        capture.ingest(&[0.5; 1_280], first_release);
        assert_eq!(
            hotkey.process(InputEvent::Flags(0), first_release),
            Some(HotkeyAction::Finish)
        );
        assert!(matches!(capture.finish(first_release), Finish::Discard));

        let second_press = now + Duration::from_millis(180);
        capture.ingest(&[0.5; 1_600], second_press);
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), second_press),
            Some(HotkeyAction::Start)
        );
        capture.start_at(second_press);
        hotkey.set_double_tap_enabled(false);
        hotkey.set_double_tap_only(false);
        assert!(hotkey.is_recording());
        assert!(capture.is_recording());

        let second_release = now + Duration::from_millis(260);
        capture.ingest(&[0.5; 1_280], second_release);
        assert_eq!(
            hotkey.process(InputEvent::Flags(0), second_release),
            Some(HotkeyAction::Finish)
        );
        assert!(matches!(capture.finish(second_release), Finish::Discard));
        assert!(!hotkey.is_recording());
        assert!(!capture.is_recording());
    }

    #[test]
    fn early_chord_discards_until_everything_is_released() {
        let now = capture_time();
        let mut hotkey = test_hotkey(false, now);
        hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), now);
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: 0,
                    down: true,
                    flags: OPTION_KEY_MASK,
                },
                now + Duration::from_millis(100),
            ),
            Some(HotkeyAction::Discard)
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(NO_FLAGS),
                now + Duration::from_millis(150)
            ),
            None
        );
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: 0,
                    down: false,
                    flags: NO_FLAGS,
                },
                now + Duration::from_millis(200),
            ),
            None
        );
        assert!(!hotkey.is_recording());
    }

    #[test]
    fn escape_cancels_active_capture() {
        let now = capture_time();
        let mut hotkey = test_hotkey(true, now);
        assert_eq!(
            hotkey.process(
                InputEvent::Key {
                    code: ESCAPE_KEY_CODE,
                    down: true,
                    flags: OPTION_KEY_MASK,
                },
                now,
            ),
            Some(HotkeyAction::Cancel)
        );
    }

    #[test]
    fn extra_modifier_after_threshold_is_ignored() {
        let now = capture_time();
        let mut hotkey = test_hotkey(true, now);
        assert_eq!(
            hotkey.process(
                InputEvent::Flags(OPTION_KEY_MASK | SHIFT_KEY_MASK),
                now + Duration::from_millis(500),
            ),
            None
        );
        assert!(hotkey.is_recording());
    }

    #[test]
    fn paste_last_can_be_disabled_or_bound_to_a_side_specific_shortcut() {
        let key_code = 0;
        let input = InputEvent::Key {
            code: key_code,
            down: true,
            flags: OPTION_KEY_MASK | crate::app_settings::RIGHT_OPTION_MASK,
        };
        let disabled = RuntimeHotkeys {
            paste_last: None,
            ..RuntimeHotkeys::default()
        };
        assert_eq!(paste_action(input, disabled), None);

        let configured = RuntimeHotkeys {
            paste_last: Some(RuntimeHotkey {
                modifiers: crate::app_settings::HotkeyModifiers {
                    option: Some(crate::app_settings::ModifierSide::Right),
                    ..Default::default()
                },
                key_code: Some(key_code),
            }),
            ..RuntimeHotkeys::default()
        };
        assert_eq!(
            paste_action(input, configured),
            Some(HotkeyAction::PasteLast)
        );
        assert_eq!(
            paste_action(
                InputEvent::Key {
                    code: key_code,
                    down: true,
                    flags: OPTION_KEY_MASK | crate::app_settings::LEFT_OPTION_MASK,
                },
                configured,
            ),
            None
        );
    }

    #[test]
    fn input_activity_revision_invalidates_continuation() {
        let activity = InputActivity::default();
        let revision = activity.revision();

        activity.invalidate();

        assert_ne!(activity.revision(), revision);
    }

    #[test]
    fn cancelling_dropped_back_sequence_never_wedges_pending_input_events() {
        let pending = PendingInputEvents::default();
        let t0 = CaptureInstant::from_nanos(1_000);
        let t1 = CaptureInstant::from_nanos(2_000);
        let t2 = CaptureInstant::from_nanos(3_000);
        pending.push(1, t0);
        pending.push(2, t1);
        pending.push(3, t2);
        // Sequence 3 was dropped when the bounded queue was full.
        pending.cancel(3);
        assert_eq!(pending.oldest(), Some(t0));
        pending.acknowledge(1);
        assert_eq!(pending.oldest(), Some(t1));
        pending.acknowledge(2);
        assert_eq!(pending.oldest(), None);
    }
}
