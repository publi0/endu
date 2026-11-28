use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use block2::RcBlock;
use color_eyre::eyre::{Result, eyre};
use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidWakeNotification,
    NSWorkspaceScreensDidWakeNotification, NSWorkspaceSessionDidBecomeActiveNotification,
};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSString,
};

#[cfg(test)]
use crate::app_settings::HotkeyBinding;
use crate::app_settings::{DictationMode, HOTKEY_MODIFIERS_MASK, RuntimeHotkey, RuntimeHotkeys};
use crate::audio::CaptureInstant;
use crate::dictation::MINIMUM_HOLD_DURATION;
use crate::doorbell::Doorbell;
use crate::interaction_settings::DoubleTapSensitivity;

const ESCAPE_KEY_CODE: u16 = 53;
const RETURN_KEY_CODE: u16 = 36;
const KEYPAD_ENTER_KEY_CODE: u16 = 76;
/// The key code the Globe (Fn) key reports in its own key events.
const GLOBE_KEY_CODE: u16 = 179;

const EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const EVENT_KEY_DOWN: u32 = 10;
const EVENT_KEY_UP: u32 = 11;
const EVENT_FLAGS_CHANGED: u32 = 12;
const EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const EVENT_SCROLL_WHEEL: u32 = 22;
const EVENT_GESTURE_STARTED: u32 = 29;
const EVENT_GESTURE_ENDED: u32 = 30;
const EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = u32::MAX - 1;
const EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = u32::MAX;
const KEYBOARD_EVENT_AUTOREPEAT: u32 = 8;
const KEYBOARD_EVENT_KEYCODE: u32 = 9;
const EVENT_SOURCE_USER_DATA: u32 = 42;

// Assistive keyboards inject downstream of HID; observe them alongside hardware input.
const ANNOTATED_SESSION_EVENT_TAP: u32 = 2;
const HEAD_INSERT_EVENT_TAP: u32 = 0;
const DEFAULT_EVENT_TAP: u32 = 0;
const LISTEN_ONLY_EVENT_TAP: u32 = 1;
const HID_SYSTEM_STATE: u32 = 1;
const COMBINED_SESSION_STATE: u32 = 0;
const STALE_KEY_NEUTRAL_DURATION: Duration = Duration::from_millis(100);
/// A held key repeats well within this (macOS's slowest key-repeat setting is
/// under 2 s), so a tracked key with no key event for this long is not held,
/// even when both system key states still read it down.
const TRACKED_KEY_REPEAT_TIMEOUT: Duration = Duration::from_secs(5);

type EventRef = *mut c_void;
type EventTapCallback = unsafe extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: EventRef,
    user_info: *mut c_void,
) -> EventRef;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceFlagsState(state_id: u32) -> u64;
    fn CGEventSourceKeyState(state_id: u32, key: u16) -> bool;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: EventTapCallback,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventTapIsEnabled(tap: *mut c_void) -> bool;
    fn CGEventGetFlags(event: EventRef) -> u64;
    fn CGEventGetTimestamp(event: EventRef) -> u64;
    fn CGEventGetIntegerValueField(event: EventRef, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRemoveSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopRun();
    fn CFRunLoopStop(run_loop: *mut c_void);
    fn CFRunLoopWakeUp(run_loop: *mut c_void);
    fn CFRunLoopSourceCreate(
        allocator: *const c_void,
        order: isize,
        context: *mut RunLoopSourceContext,
    ) -> *mut c_void;
    fn CFRunLoopSourceSignal(source: *mut c_void);
    fn CFRunLoopSourceInvalidate(source: *mut c_void);
    fn CFMachPortIsValid(port: *mut c_void) -> u8;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRelease(value: *const c_void);
    static kCFRunLoopCommonModes: *const c_void;
}

/// `CFRunLoopSourceContext`, version 0.
#[repr(C)]
struct RunLoopSourceContext {
    version: isize,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> u8>,
    hash: Option<unsafe extern "C" fn(*const c_void) -> usize>,
    schedule: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void)>,
    cancel: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void)>,
    perform: Option<unsafe extern "C" fn(*mut c_void)>,
}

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

pub fn physical_modifier_flags() -> u64 {
    // SAFETY: HID state is a process-independent CoreGraphics query.
    unsafe { CGEventSourceFlagsState(HID_SYSTEM_STATE) }
}

#[derive(Clone, Copy, Debug)]
pub struct ObservedInputEvent {
    sequence: u64,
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

    fn push(&self, sequence: u64, at: CaptureInstant) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back((sequence, at));
    }

    fn acknowledge(&self, sequence: u64) {
        let mut pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if pending.front().is_some_and(|(next, _)| *next == sequence) {
            pending.pop_front();
        }
    }

    /// Removes an entry whose event was never delivered to the listener
    /// (e.g. bounded channel full or disconnected), preventing a permanently
    /// wedged front entry.
    fn cancel(&self, sequence: u64) {
        let mut pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if pending.back().is_some_and(|(last, _)| *last == sequence) {
            pending.pop_back();
        } else if let Some(index) = pending.iter().position(|(seq, _)| *seq == sequence) {
            pending.remove(index);
        }
    }
}

/// Bounds the event-tap-to-listener queue so a stalled listener cannot grow
/// memory without limit.
const INPUT_QUEUE_CAPACITY: usize = 256;

/// Coordinates clean, deadlock-free shutdown of the event-tap thread's
/// `CFRunLoop` via a sticky version-0 `CFRunLoopSource`, guarded by a mutex
/// cleared before the run loop and source are released.
#[derive(Default)]
struct RunLoopStop {
    state: Mutex<RunLoopStopState>,
}

#[derive(Default)]
struct RunLoopStopState {
    stopped: bool,
    target: Option<(usize, usize)>,
}

impl RunLoopStop {
    fn register(&self, source: *mut c_void, run_loop: *mut c_void) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopped {
            return false;
        }
        state.target = Some((source as usize, run_loop as usize));
        true
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        if let Some((source, run_loop)) = state.target {
            // SAFETY: The source and run loop stay alive until `clear()` runs
            // under this same mutex before thread exit.
            unsafe {
                CFRunLoopSourceSignal(source as *mut c_void);
                CFRunLoopWakeUp(run_loop as *mut c_void);
            }
        }
    }

    fn clear(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).target = None;
    }
}

unsafe extern "C" fn stop_run_loop(_info: *mut c_void) {
    // SAFETY: Runs on the event-tap thread's own run loop.
    unsafe { CFRunLoopStop(CFRunLoopGetCurrent()) };
}

pub struct InputMonitor {
    pub events: Receiver<ObservedInputEvent>,
    pub activity: InputActivity,
    pending: PendingInputEvents,
    escape_cancels: Arc<AtomicBool>,
    suspended: Arc<AtomicBool>,
    submit_guard_state: Arc<AtomicU64>,
    stop: Arc<RunLoopStop>,
    worker: Option<JoinHandle<()>>,
}

pub struct PendingInputAcknowledgement<'a> {
    pending: &'a PendingInputEvents,
    sequence: u64,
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

    fn mark_interaction(&self, input: InputEvent) -> u64 {
        if matches!(
            input,
            InputEvent::Key { down: true, .. } | InputEvent::MouseDown | InputEvent::Flags(_)
        ) {
            self.0.interaction.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            self.interaction_revision()
        }
    }

    fn observe(&self, input: InputEvent, suppressed: bool) {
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

impl InputMonitor {
    /// Starts the event tap. `wake` rings after every queued event so an
    /// idle listener can block instead of polling.
    pub fn start(wake: Arc<Doorbell>) -> Result<Self> {
        let (sender, events) = mpsc::sync_channel::<ObservedInputEvent>(INPUT_QUEUE_CAPACITY);
        let sender = InputSender {
            events: sender,
            wake,
        };
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let activity = InputActivity::default();
        let tap_activity = activity.clone();
        let stop = Arc::new(RunLoopStop::default());
        let tap_stop = stop.clone();
        let escape_cancels = Arc::new(AtomicBool::new(false));
        let tap_escape_cancels = escape_cancels.clone();
        let suspended = Arc::new(AtomicBool::new(false));
        let tap_suspended = suspended.clone();
        let submit_guard_state = Arc::new(AtomicU64::new(0));
        let tap_submit_guard_state = submit_guard_state.clone();
        let paste_key_code = crate::platform::keyboard::key_code_for('v').unwrap_or(9);
        let pending = PendingInputEvents::default();
        let tap_pending = pending.clone();
        tracing::info!(
            paste_key_code,
            "resolved paste key for active keyboard layout"
        );
        let worker = thread::spawn(move || {
            run_event_tap(
                sender,
                tap_activity,
                tap_escape_cancels,
                tap_suspended,
                tap_submit_guard_state,
                tap_pending,
                tap_stop,
                ready_sender,
            )
        });
        match ready_receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                stop.stop();
                let _ = worker.join();
                return Err(error);
            }
            Err(_) => {
                stop.stop();
                return Err(eyre!("timed out starting the keyboard event tap"));
            }
        }
        Ok(Self {
            events,
            activity,
            pending,
            escape_cancels,
            suspended,
            submit_guard_state,
            stop,
            worker: Some(worker),
        })
    }

    pub fn set_escape_cancels(&self, enabled: bool) {
        self.escape_cancels.store(enabled, Ordering::Release);
    }

    pub fn set_suspended(&self, suspended: bool) {
        self.suspended.store(suspended, Ordering::Release);
    }

    pub fn reset_submit_guard(&self, locked: bool) {
        let _ = self
            .submit_guard_state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                Some((state & !1).wrapping_add(2) | u64::from(locked))
            });
    }

    pub fn submit_epoch(&self) -> u64 {
        self.submit_guard_state.load(Ordering::Acquire) & !1
    }

    pub fn pending_events(&self) -> PendingInputEvents {
        self.pending.clone()
    }

    pub fn acknowledge_after(&self, event: ObservedInputEvent) -> PendingInputAcknowledgement<'_> {
        PendingInputAcknowledgement {
            pending: &self.pending,
            sequence: event.sequence,
        }
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct InputSender {
    events: SyncSender<ObservedInputEvent>,
    wake: Arc<Doorbell>,
}

impl InputSender {
    fn try_send(
        &self,
        event: ObservedInputEvent,
    ) -> Result<(), mpsc::TrySendError<ObservedInputEvent>> {
        self.events.try_send(event)?;
        self.wake.ring();
        Ok(())
    }
}

struct EventTapContext {
    sender: InputSender,
    activity: InputActivity,
    escape_cancels: Arc<AtomicBool>,
    suspended: Arc<AtomicBool>,
    submit_guard_state: Arc<AtomicU64>,
    key_tap: AtomicPtr<c_void>,
    observation_tap: AtomicPtr<c_void>,
    health_source: AtomicPtr<c_void>,
    // Boot-clock nanoseconds of the last input-driven tap check request.
    last_health_request: AtomicU64,
    shortcut_suppression: Mutex<ShortcutSuppression>,
    pending: PendingInputEvents,
    next_sequence: AtomicU64,
}

#[allow(clippy::too_many_arguments)]
fn run_event_tap(
    sender: InputSender,
    activity: InputActivity,
    escape_cancels: Arc<AtomicBool>,
    suspended: Arc<AtomicBool>,
    submit_guard_state: Arc<AtomicU64>,
    pending: PendingInputEvents,
    stop: Arc<RunLoopStop>,
    ready: SyncSender<Result<()>>,
) {
    // Declared before every tap, source and observer so it outlives them all.
    let mut context = Box::new(EventTapContext {
        sender,
        activity,
        escape_cancels,
        suspended,
        submit_guard_state,
        key_tap: AtomicPtr::new(ptr::null_mut()),
        observation_tap: AtomicPtr::new(ptr::null_mut()),
        health_source: AtomicPtr::new(ptr::null_mut()),
        last_health_request: AtomicU64::new(0),
        shortcut_suppression: Mutex::new(ShortcutSuppression::default()),
        pending,
        next_sequence: AtomicU64::new(0),
    });
    let context_ptr = &raw mut *context;
    // SAFETY: This is the dedicated event-tap thread's current run loop.
    let current_run_loop = unsafe { CFRunLoopGetCurrent() };
    let mut stop_context = RunLoopSourceContext {
        version: 0,
        info: ptr::null_mut(),
        retain: None,
        release: None,
        copy_description: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(stop_run_loop),
    };
    // SAFETY: CoreFoundation copies `stop_context`; released before exit.
    let stop_source = unsafe { CFRunLoopSourceCreate(ptr::null(), 0, &raw mut stop_context) };
    if stop_source.is_null() {
        let _ = ready.send(Err(eyre!("could not create input stop source")));
        return;
    }
    // SAFETY: `stop_source` is a valid version-0 source for this run loop.
    unsafe { CFRunLoopAddSource(current_run_loop, stop_source, kCFRunLoopCommonModes) };
    struct StopSourceGuard {
        source: *mut c_void,
        stop: Arc<RunLoopStop>,
    }
    impl Drop for StopSourceGuard {
        fn drop(&mut self) {
            self.stop.clear();
            // SAFETY: `source` was created above and owned by this guard.
            unsafe {
                CFRunLoopSourceInvalidate(self.source);
                CFRelease(self.source.cast_const());
            }
        }
    }
    let _stop_guard = StopSourceGuard {
        source: stop_source,
        stop: stop.clone(),
    };
    let mut taps = Box::new(TapSet::new(NativeTaps {
        context: context_ptr,
        run_loop: current_run_loop,
    }));
    for kind in TapKind::ALL {
        if let Err(message) = taps.attach(kind) {
            let message = match kind {
                TapKind::Key => {
                    "could not create keyboard event tap; grant Input Monitoring and Accessibility permissions"
                }
                TapKind::Observation => message,
            };
            let _ = ready.send(Err(eyre!(message)));
            return;
        }
    }
    // SAFETY: `taps` outlives the source, which is declared after it and
    // invalidated on drop; both live on this run loop's thread.
    let Some(health) = (unsafe { HealthSource::start(&raw mut *taps, current_run_loop) }) else {
        let _ = ready.send(Err(eyre!("could not create input run-loop sources")));
        return;
    };
    // SAFETY: Callbacks share the context through `context_ptr`; atomics only.
    let shared = unsafe { &*context_ptr };
    shared.health_source.store(health.source, Ordering::Release);
    let _observers = TapHealthObservers::register(health.request.clone());
    if !stop.register(stop_source, current_run_loop) {
        let _ = ready.send(Err(eyre!("keyboard event tap stopped before startup")));
        return;
    }
    let _ = ready.send(Ok(()));
    // SAFETY: This dedicated thread exists solely to dispatch the event tap.
    // A signal sent to `stop_source` before `CFRunLoopRun` is sticky and runs
    // on the first turn, eliminating startup/drop shutdown races.
    unsafe { CFRunLoopRun() };
    shared
        .health_source
        .store(ptr::null_mut(), Ordering::Release);
    // Drop order: observers, then health source, then taps, then stop guard,
    // then the context they all point to.
}

/// Which of the two session taps a [`TapSet`] slot holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TapKind {
    Key,
    Observation,
}

impl TapKind {
    const ALL: [Self; 2] = [Self::Key, Self::Observation];

    fn as_str(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Observation => "observation",
        }
    }

    fn slot(self, context: &EventTapContext) -> &AtomicPtr<c_void> {
        match self {
            Self::Key => &context.key_tap,
            Self::Observation => &context.observation_tap,
        }
    }
}

/// Creates and inspects taps for a [`TapSet`]; native in the app, fake in
/// tests, so the repair rules run without macOS disabling a real tap.
trait TapBackend {
    type Tap;
    fn create(&mut self, kind: TapKind) -> Result<Self::Tap, &'static str>;
    fn is_valid(&self, tap: &Self::Tap) -> bool;
    fn is_enabled(&self, tap: &Self::Tap) -> bool;
    fn enable(&self, tap: &Self::Tap);
}

struct ManagedTap<T> {
    kind: TapKind,
    attached: Option<T>,
    /// Creation failed and was logged; log again only once it recovers.
    failing: bool,
}

/// The key and observation taps on the event-tap thread.
struct TapSet<B: TapBackend> {
    backend: B,
    taps: [ManagedTap<B::Tap>; 2],
}

impl<B: TapBackend> TapSet<B> {
    fn new(backend: B) -> Self {
        Self {
            backend,
            taps: TapKind::ALL.map(|kind| ManagedTap {
                kind,
                attached: None,
                failing: false,
            }),
        }
    }

    fn attach(&mut self, kind: TapKind) -> Result<(), &'static str> {
        let tap = self.backend.create(kind)?;
        self.taps[kind as usize].attached = Some(tap);
        Ok(())
    }

    /// Re-enables a tap macOS disabled without notice and recreates an
    /// invalidated or missing one. Returns whether input may have been missed,
    /// so the shortcut history must be treated as interrupted.
    fn check(&mut self) -> bool {
        let mut interrupted = false;
        for index in 0..self.taps.len() {
            let tap = &self.taps[index];
            let kind = tap.kind.as_str();
            let recreate = match &tap.attached {
                None => true,
                Some(attached) if !self.backend.is_valid(attached) => {
                    tracing::warn!(tap = kind, "event tap was invalidated; recreating it");
                    true
                }
                Some(attached) if !self.backend.is_enabled(attached) => {
                    self.backend.enable(attached);
                    let enabled = self.backend.is_enabled(attached);
                    tracing::warn!(
                        tap = kind,
                        reenabled = enabled,
                        "event tap was disabled without notice; re-enabled it"
                    );
                    interrupted = true;
                    !enabled
                }
                Some(_) => false,
            };
            if !recreate {
                continue;
            }
            let tap = &mut self.taps[index];
            // Release the dead tap before creating its replacement.
            let was_attached = tap.attached.take().is_some();
            interrupted |= was_attached;
            match self.backend.create(tap.kind) {
                Ok(created) => {
                    if was_attached || tap.failing {
                        tracing::warn!(tap = kind, "recreated event tap");
                    }
                    tap.attached = Some(created);
                    tap.failing = false;
                }
                Err(message) => {
                    if !tap.failing {
                        tracing::error!(
                            tap = kind,
                            error = message,
                            "could not recreate event tap"
                        );
                    }
                    tap.failing = true;
                }
            }
        }
        interrupted
    }
}

struct NativeTaps {
    context: *mut EventTapContext,
    run_loop: *mut c_void,
}

impl TapBackend for NativeTaps {
    type Tap = AttachedTap;

    fn create(&mut self, kind: TapKind) -> Result<AttachedTap, &'static str> {
        // SAFETY: `run_event_tap` keeps the context and run loop alive for
        // as long as the tap set, which owns every attached tap.
        unsafe { AttachedTap::create(kind, self.context, self.run_loop) }
    }

    fn is_valid(&self, tap: &AttachedTap) -> bool {
        // SAFETY: `tap.tap` is a live CFMachPort owned by `AttachedTap`.
        unsafe { CFMachPortIsValid(tap.tap) != 0 }
    }

    fn is_enabled(&self, tap: &AttachedTap) -> bool {
        // SAFETY: as above.
        unsafe { CGEventTapIsEnabled(tap.tap) }
    }

    fn enable(&self, tap: &AttachedTap) {
        // SAFETY: as above.
        unsafe { CGEventTapEnable(tap.tap, true) };
    }
}

/// One event tap and its run-loop source on the event-tap thread.
struct AttachedTap {
    tap: *mut c_void,
    source: *mut c_void,
    run_loop: *mut c_void,
    slot: *const AtomicPtr<c_void>,
}

impl AttachedTap {
    /// # Safety
    /// `context` and `run_loop` must outlive the returned tap, and this must
    /// run on `run_loop`'s thread.
    unsafe fn create(
        kind: TapKind,
        context: *mut EventTapContext,
        run_loop: *mut c_void,
    ) -> Result<Self, &'static str> {
        let (options, mask) = match kind {
            TapKind::Key => (
                DEFAULT_EVENT_TAP,
                [EVENT_KEY_DOWN, EVENT_KEY_UP]
                    .into_iter()
                    .fold(0, |mask, event| mask | 1_u64 << event),
            ),
            // A modifying tap disrupts Finder's Option-driven alternate menu
            // items even when it returns flagsChanged events unchanged. Observe
            // modifiers and mouse clicks with a passive tap.
            TapKind::Observation => (
                LISTEN_ONLY_EVENT_TAP,
                [
                    EVENT_LEFT_MOUSE_DOWN,
                    EVENT_RIGHT_MOUSE_DOWN,
                    EVENT_FLAGS_CHANGED,
                    EVENT_OTHER_MOUSE_DOWN,
                    // Scroll wheels and trackpad gestures can move the pointer or
                    // change the focused field before Endu submits Return, so they
                    // advance the interaction revision like any other user input.
                    EVENT_SCROLL_WHEEL,
                    EVENT_GESTURE_STARTED,
                    EVENT_GESTURE_ENDED,
                ]
                .into_iter()
                .fold(0, |mask, event| mask | 1_u64 << event),
            ),
        };
        // SAFETY: The callback context outlives the tap (see above).
        let tap = unsafe {
            CGEventTapCreate(
                ANNOTATED_SESSION_EVENT_TAP,
                HEAD_INSERT_EVENT_TAP,
                options,
                mask,
                event_callback,
                context.cast(),
            )
        };
        if tap.is_null() {
            return Err(match kind {
                TapKind::Key => "could not create keyboard event tap",
                TapKind::Observation => "could not create input observation event tap",
            });
        }
        // SAFETY: `tap` is a valid CFMachPort returned above.
        let source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), tap, 0) };
        if source.is_null() {
            // SAFETY: The tap was never enabled or attached.
            unsafe {
                CFMachPortInvalidate(tap);
                CFRelease(tap.cast_const());
            }
            return Err("could not create input run-loop sources");
        }
        // SAFETY: The caller keeps `context` alive; the slot lives in it.
        let slot = kind.slot(unsafe { &*context });
        slot.store(tap, Ordering::Release);
        // SAFETY: Both values belong to this thread's run loop.
        unsafe {
            CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
        }
        Ok(Self {
            tap,
            source,
            run_loop,
            slot,
        })
    }
}

impl Drop for AttachedTap {
    fn drop(&mut self) {
        // SAFETY: The slot lives in the context, which outlives every tap.
        let slot = unsafe { &*self.slot };
        let _ = slot.compare_exchange(
            self.tap,
            ptr::null_mut(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        // SAFETY: Disable and detach the tap before releasing it, so no
        // callback can run once it is gone.
        unsafe {
            CGEventTapEnable(self.tap, false);
            CFRunLoopRemoveSource(self.run_loop, self.source, kCFRunLoopCommonModes);
            CFMachPortInvalidate(self.tap);
            CFRelease(self.source.cast_const());
            CFRelease(self.tap.cast_const());
        }
    }
}

/// Input arriving through either tap asks for a tap check at most this
/// often, so a tap macOS disabled silently while the other kept running
/// recovers on the user's next click, modifier or key, without a timer.
const TAP_CHECK_SPACING: Duration = Duration::from_secs(10);

fn tap_check_due(last_request_nanos: u64, at: CaptureInstant) -> bool {
    at.as_nanos()
        .checked_sub(last_request_nanos)
        .is_some_and(|elapsed| elapsed >= TAP_CHECK_SPACING.as_nanos() as u64)
}

/// Asks the event-tap thread to run [`TapSet::check`]; safe from any thread.
///
/// macOS can disable or invalidate a tap without delivering a disable event
/// (sleep, secure input, an Accessibility change). Upstream Hex checks every
/// 5 s; Endu's idle loops block instead of polling, so the check runs only
/// when something happens that can follow such a loss: wake from sleep, the
/// screens waking, the session becoming active or the screen unlocking, an
/// application activating, an Accessibility trust change, a disable event,
/// and input through either tap (rate-limited by `TAP_CHECK_SPACING`). If
/// every tap died and none of those follows, the next application switch,
/// which a user who finds the shortcut dead almost always makes, repairs it.
struct TapHealthRequest {
    // The source and its run loop, cleared before the source is released.
    target: Mutex<Option<(usize, usize)>>,
}

impl TapHealthRequest {
    fn signal(&self) {
        let target = self
            .target
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((source, run_loop)) = *target {
            // SAFETY: The source stays valid while it is stored here, and
            // both calls are documented as safe from any thread.
            unsafe {
                CFRunLoopSourceSignal(source as *mut c_void);
                CFRunLoopWakeUp(run_loop as *mut c_void);
            }
        }
    }

    fn clear(&self) {
        *self
            .target
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

/// The run-loop source whose perform callback checks the taps.
struct HealthSource {
    source: *mut c_void,
    request: Arc<TapHealthRequest>,
}

impl HealthSource {
    /// # Safety
    /// `taps` must outlive the returned source, and `run_loop` must be the
    /// current thread's run loop.
    unsafe fn start(taps: *mut TapSet<NativeTaps>, run_loop: *mut c_void) -> Option<Self> {
        let mut context = RunLoopSourceContext {
            version: 0,
            info: taps.cast(),
            retain: None,
            release: None,
            copy_description: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: Some(check_tap_health),
        };
        // SAFETY: CoreFoundation copies the context; `info` outlives the source.
        let source = unsafe { CFRunLoopSourceCreate(ptr::null(), 0, &raw mut context) };
        if source.is_null() {
            return None;
        }
        // SAFETY: `source` is a valid version-0 source for this run loop.
        unsafe { CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes) };
        Some(Self {
            source,
            request: Arc::new(TapHealthRequest {
                target: Mutex::new(Some((source as usize, run_loop as usize))),
            }),
        })
    }
}

impl Drop for HealthSource {
    fn drop(&mut self) {
        self.request.clear();
        // SAFETY: The source was created by `HealthSource::start` and is owned here.
        unsafe {
            CFRunLoopSourceInvalidate(self.source);
            CFRelease(self.source.cast_const());
        }
    }
}

unsafe extern "C" fn check_tap_health(info: *mut c_void) {
    // SAFETY: `info` is the tap set that outlives this source, used only on
    // the event-tap thread, so no other reference is live during the call.
    let taps = unsafe { &mut *info.cast::<TapSet<NativeTaps>>() };
    if taps.check() {
        // SAFETY: The context outlives the tap set.
        let context = unsafe { &*taps.backend.context };
        context.activity.invalidate();
        send_input(context, InputEvent::TapDisabled, CaptureInstant::now());
    }
}

/// Signals the tap thread's health source; safe from the tap callback.
fn request_tap_check(context: &EventTapContext) {
    let source = context.health_source.load(Ordering::Acquire);
    if !source.is_null() {
        // SAFETY: The source is cleared before it is released, and the
        // callback runs on the thread that owns it.
        unsafe { CFRunLoopSourceSignal(source) };
    }
}

/// System notifications after which a tap may have been lost silently.
struct TapHealthObservers {
    observers: Vec<(Retained<NSNotificationCenter>, ObserverToken)>,
}

type ObserverToken = Retained<ProtocolObject<dyn NSObjectProtocol>>;

impl TapHealthObservers {
    fn register(request: Arc<TapHealthRequest>) -> Self {
        autoreleasepool(|_| {
            let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
            let distributed: Retained<NSNotificationCenter> =
                Retained::into_super(NSDistributedNotificationCenter::defaultCenter());
            let mut observers = Vec::new();
            // SAFETY: AppKit's notification names are immutable statics.
            let workspace_names = unsafe {
                [
                    NSWorkspaceDidWakeNotification,
                    NSWorkspaceScreensDidWakeNotification,
                    NSWorkspaceSessionDidBecomeActiveNotification,
                    NSWorkspaceDidActivateApplicationNotification,
                ]
            };
            let distributed_names = [
                NSString::from_str("com.apple.screenIsUnlocked"),
                NSString::from_str("com.apple.accessibility.api"),
            ];
            let names = workspace_names
                .into_iter()
                .map(|name| (&workspace, name.retain()))
                .chain(
                    distributed_names
                        .into_iter()
                        .map(|name| (&distributed, name)),
                );
            for (center, name) in names {
                let request = request.clone();
                // Notifications can arrive on any thread; only signal here.
                let callback = RcBlock::new(move |_: NonNull<NSNotification>| request.signal());
                // SAFETY: The block only signals a thread-safe run-loop source.
                let token = unsafe {
                    center.addObserverForName_object_queue_usingBlock(
                        Some(&name),
                        None,
                        None,
                        &callback,
                    )
                };
                observers.push((center.clone(), token));
            }
            Self { observers }
        })
    }
}

impl Drop for TapHealthObservers {
    fn drop(&mut self) {
        for (center, token) in &self.observers {
            // SAFETY: Each token came from this center's addObserver call.
            unsafe { center.removeObserver((**token).as_ref()) };
        }
    }
}

unsafe extern "C" fn event_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: EventRef,
    user_info: *mut c_void,
) -> EventRef {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` points to the context allocated by `run_event_tap`.
    let context = unsafe { &*(user_info.cast::<EventTapContext>()) };
    if matches!(
        event_type,
        EVENT_TAP_DISABLED_BY_TIMEOUT | EVENT_TAP_DISABLED_BY_USER_INPUT
    ) {
        for kind in TapKind::ALL {
            let tap = kind.slot(context).load(Ordering::Acquire);
            if !tap.is_null() {
                // SAFETY: `tap` is a CFMachPort returned by `CGEventTapCreate`.
                unsafe { CGEventTapEnable(tap, true) };
            }
        }
        tracing::warn!(
            reason = if event_type == EVENT_TAP_DISABLED_BY_TIMEOUT {
                "timeout"
            } else {
                "user input"
            },
            "macOS disabled the event tap; re-enabled it"
        );
        // Confirm the re-enable took, and recreate a tap it could not revive.
        request_tap_check(context);
        context.activity.invalidate();
        send_input(context, InputEvent::TapDisabled, CaptureInstant::now());
        return event;
    }
    if event.is_null() {
        return event;
    }
    // SAFETY: CoreGraphics supplied a valid event to this callback.
    if unsafe { CGEventGetIntegerValueField(event, EVENT_SOURCE_USER_DATA) }
        == crate::platform::keyboard::SYNTHETIC_EVENT_MARKER
    {
        return event;
    }
    if matches!(
        event_type,
        EVENT_SCROLL_WHEEL | EVENT_GESTURE_STARTED | EVENT_GESTURE_ENDED
    ) {
        // Scroll and trackpad gestures only invalidate Enter-to-submit; never
        // forward them as MouseDown (which would wake the idle listener at
        // 60-120 Hz and discard captures started during scroll inertia).
        context.activity.mark_interaction(InputEvent::MouseDown);
        return event;
    }
    let input = match event_type {
        EVENT_FLAGS_CHANGED => {
            // SAFETY: CoreGraphics supplied a valid event to this callback.
            InputEvent::Flags(unsafe { CGEventGetFlags(event) })
        }
        EVENT_KEY_DOWN | EVENT_KEY_UP => InputEvent::Key {
            // SAFETY: CoreGraphics supplied a valid keyboard event.
            code: unsafe { CGEventGetIntegerValueField(event, KEYBOARD_EVENT_KEYCODE) as u16 },
            down: event_type == EVENT_KEY_DOWN,
            // SAFETY: CoreGraphics supplied a valid event.
            flags: unsafe { CGEventGetFlags(event) },
        },
        EVENT_LEFT_MOUSE_DOWN | EVENT_RIGHT_MOUSE_DOWN | EVENT_OTHER_MOUSE_DOWN => {
            InputEvent::MouseDown
        }
        _ => return event,
    };
    // Both taps are annotated-session taps: their timestamps are nanoseconds.
    // Physical HID events used raw Mach ticks on the tested Apple Silicon system.
    // SAFETY: CoreGraphics supplied a valid event to this callback.
    let capture_at = CaptureInstant::from_nanos(unsafe { CGEventGetTimestamp(event) });
    let last_request = context.last_health_request.load(Ordering::Relaxed);
    if tap_check_due(last_request, capture_at)
        && context
            .last_health_request
            .compare_exchange(
                last_request,
                capture_at.as_nanos(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_ok()
    {
        request_tap_check(context);
    }
    // Holding Enter is still one explicit request; its autorepeat must not
    // invalidate the request while also being suppressed as part of that press.
    let autorepeat = event_type == EVENT_KEY_DOWN
        && unsafe { CGEventGetIntegerValueField(event, KEYBOARD_EVENT_AUTOREPEAT) } != 0;
    let interaction_revision = if autorepeat {
        context.activity.interaction_revision()
    } else {
        context.activity.mark_interaction(input)
    };
    if crate::app_settings::hotkey_capture_active() {
        context.activity.observe(input, false);
        context
            .shortcut_suppression
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .reset();
        return event;
    }
    if context.suspended.load(Ordering::Acquire) {
        context
            .shortcut_suppression
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .reset();
        let _ =
            send_input_with_submit(context, input, capture_at, None, interaction_revision, None);
        context.activity.observe(input, false);
        return event;
    }
    let mut suppression = context
        .shortcut_suppression
        .lock()
        .unwrap_or_else(|error| error.into_inner());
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
        context.submit_guard_state.load(Ordering::Acquire),
    );
    let physical = suppression.take_physical_read();
    let delivered = send_input_with_submit(
        context,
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
        context.escape_cancels.load(Ordering::Acquire),
        submit_epoch.is_some(),
    );
    let own_globe = matches!(input, InputEvent::Key { code, .. }
        if is_own_globe_key(code, hotkeys.dictation));
    context.activity.observe(input, suppress || own_globe);
    if suppress { ptr::null_mut() } else { event }
}

fn send_input(context: &EventTapContext, event: InputEvent, capture_at: CaptureInstant) -> bool {
    send_input_with_submit(
        context,
        event,
        capture_at,
        None,
        context.activity.interaction_revision(),
        None,
    )
}

fn send_input_with_submit(
    context: &EventTapContext,
    event: InputEvent,
    capture_at: CaptureInstant,
    submit_epoch: Option<u64>,
    interaction_revision: u64,
    physical: Option<PhysicalSample>,
) -> bool {
    let sequence = context.next_sequence.fetch_add(1, Ordering::Relaxed);
    context.pending.push(sequence, capture_at);
    match context.sender.try_send(ObservedInputEvent {
        sequence,
        event,
        capture_at,
        submit_epoch,
        interaction_revision,
        physical,
    }) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(_)) => {
            context.pending.cancel(sequence);
            false
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            context.pending.cancel(sequence);
            // SAFETY: The callback runs on the event-tap thread's run loop.
            unsafe { CFRunLoopStop(CFRunLoopGetCurrent()) };
            false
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
            let mut gesture =
                DictationHotkey::with_binding(false, at, mode == DictationMode::DoubleTap, binding);
            gesture.set_mode(mode);
            if guard_state & 1 != 0 {
                gesture.state = State::Locked;
            }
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
        guard.gesture.physical_read = None;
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
enum State {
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
            // SAFETY: Read-only query of a documented event-source state.
            flags: || unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) },
            key_down: input_is_held,
        }
    };
}

pub struct DictationHotkey {
    state: State,
    pressed_keys: HashSet<u16>,
    double_tap_enabled: bool,
    tap_to_toggle: bool,
    double_tap_only: bool,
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

    fn with_binding(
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
            || unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) },
            input_is_held,
        )
    }

    fn recover_stale_keys_with(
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
    fn take_physical_read(&mut self) -> Option<PhysicalSample> {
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
fn is_own_globe_key(code: u16, binding: RuntimeHotkey) -> bool {
    code == GLOBE_KEY_CODE && binding.modifiers.function && binding.key_code != Some(code)
}

/// Whether a key the shortcut machine tracks still reads as held. Combined-
/// session state can keep a key down for good after a system shortcut
/// swallows its release (Tab after Command-Tab, Q after Command-Q), which
/// blocked every shortcut press until Endu restarted, so HID state, the
/// physical keyboard, must agree.
fn input_is_held(code: u16) -> bool {
    // SAFETY: Read-only queries of documented event-source states.
    reads_held(code, |state, code| unsafe {
        CGEventSourceKeyState(state, code)
    })
}

fn reads_held(code: u16, down: impl Fn(u32, u16) -> bool) -> bool {
    down(COMBINED_SESSION_STATE, code) && down(HID_SYSTEM_STATE, code)
}

fn trigger_is_physically_down(binding: RuntimeHotkey) -> bool {
    // HID state reflects the physical keyboard. Combined-session state can
    // remain latched after synthetic events or application switching.
    // SAFETY: These are pure system queries with a documented state id.
    unsafe {
        !binding.is_empty()
            && binding.exact_modifiers(CGEventSourceFlagsState(HID_SYSTEM_STATE))
            && binding
                .key_code
                .is_none_or(|code| CGEventSourceKeyState(HID_SYSTEM_STATE, code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_settings::{
        COMMAND_KEY_MASK, CONTROL_KEY_MASK, FUNCTION_KEY_MASK, OPTION_KEY_MASK, SHIFT_KEY_MASK,
    };
    use std::cell::RefCell;
    use std::rc::Rc;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreate(source: *mut c_void) -> EventRef;
        fn CGEventSetTimestamp(event: EventRef, timestamp: u64);
        fn CGEventSetType(event: EventRef, event_type: u32);
        fn CGEventSetFlags(event: EventRef, flags: u64);
        fn CGEventSetIntegerValueField(event: EventRef, field: u32, value: i64);
    }

    fn tap_mode(binding: RuntimeHotkey) -> DictationHotkey {
        let mut hotkey = DictationHotkey::with_binding(false, CaptureInstant::ZERO, false, binding);
        hotkey.set_mode(DictationMode::TapOrHold);
        hotkey
    }

    fn at_ms(ms: u64) -> CaptureInstant {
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
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), at_ms(0));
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
        hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), at_ms(0));
        hotkey.set_mode(DictationMode::Hold);
        assert_eq!(hotkey.process(InputEvent::Flags(0), at_ms(80)), None);
        assert!(hotkey.is_locked());
        assert_eq!(
            hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), at_ms(400)),
            Some(HotkeyAction::Finish)
        );
        hotkey.process(InputEvent::Flags(0), at_ms(450));
        hotkey.set_mode(DictationMode::Hold);
        hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), at_ms(500));
        assert_eq!(
            hotkey.process(InputEvent::Flags(0), at_ms(550)),
            Some(HotkeyAction::Finish)
        );
    }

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
        assert_eq!(event(InputEvent::Flags(OPTION_KEY_MASK), 0), (None, false));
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
            InputEvent::Flags(OPTION_KEY_MASK),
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

    // Drive the real callback without installing a tap or posting global input.
    fn callback_input(timestamps_and_events: &[(u64, InputEvent)]) -> Vec<ObservedInputEvent> {
        let (sender, receiver) = mpsc::sync_channel(INPUT_QUEUE_CAPACITY);
        let mut context = EventTapContext {
            sender: InputSender {
                events: sender,
                wake: Arc::default(),
            },
            activity: InputActivity::default(),
            escape_cancels: Arc::new(AtomicBool::new(false)),
            suspended: Arc::new(AtomicBool::new(false)),
            submit_guard_state: Arc::new(AtomicU64::new(0)),
            key_tap: AtomicPtr::new(ptr::null_mut()),
            observation_tap: AtomicPtr::new(ptr::null_mut()),
            // No source: the callback's tap-check request is a no-op here.
            health_source: AtomicPtr::new(ptr::null_mut()),
            last_health_request: AtomicU64::new(0),
            shortcut_suppression: Mutex::new(ShortcutSuppression::default()),
            pending: PendingInputEvents::default(),
            next_sequence: AtomicU64::new(0),
        };
        for &(timestamp, input) in timestamps_and_events {
            // SAFETY: This locally owned event and context live through the callback.
            unsafe {
                let event = CGEventCreate(ptr::null_mut());
                assert!(!event.is_null());
                CGEventSetTimestamp(event, timestamp);
                let event_type = match input {
                    InputEvent::Flags(flags) => {
                        CGEventSetType(event, EVENT_FLAGS_CHANGED);
                        CGEventSetFlags(event, flags);
                        EVENT_FLAGS_CHANGED
                    }
                    InputEvent::Key { code, down, flags } => {
                        CGEventSetType(event, if down { EVENT_KEY_DOWN } else { EVENT_KEY_UP });
                        CGEventSetFlags(event, flags);
                        CGEventSetIntegerValueField(event, KEYBOARD_EVENT_KEYCODE, i64::from(code));
                        assert_eq!(
                            CGEventGetIntegerValueField(event, KEYBOARD_EVENT_KEYCODE),
                            i64::from(code)
                        );
                        if down { EVENT_KEY_DOWN } else { EVENT_KEY_UP }
                    }
                    _ => panic!("expected a keyboard event"),
                };
                let returned = event_callback(
                    ptr::null_mut(),
                    event_type,
                    event,
                    (&mut context as *mut EventTapContext).cast(),
                );
                CFRelease(event.cast_const());
                if matches!(input, InputEvent::Flags(_)) {
                    assert_eq!(returned, event, "modifier observation must remain passive");
                }
            }
        }
        receiver.try_iter().collect()
    }

    /// A tap macOS can disable, invalidate or refuse to create.
    #[derive(Default)]
    struct FakeTaps {
        created: Vec<TapKind>,
        refuse: bool,
        state: Rc<RefCell<HashMap<usize, (bool, bool)>>>,
        next: usize,
    }

    impl TapBackend for FakeTaps {
        type Tap = usize;

        fn create(&mut self, kind: TapKind) -> Result<usize, &'static str> {
            if self.refuse {
                return Err("refused");
            }
            self.created.push(kind);
            self.next += 1;
            self.state.borrow_mut().insert(self.next, (true, true));
            Ok(self.next)
        }

        fn is_valid(&self, tap: &usize) -> bool {
            self.state.borrow()[tap].0
        }

        fn is_enabled(&self, tap: &usize) -> bool {
            self.state.borrow()[tap].1
        }

        fn enable(&self, tap: &usize) {
            let mut state = self.state.borrow_mut();
            let entry = state.get_mut(tap).unwrap();
            // An invalidated port cannot be re-enabled.
            entry.1 = entry.0;
        }
    }

    fn fake_tap_set() -> TapSet<FakeTaps> {
        let mut taps = TapSet::new(FakeTaps::default());
        for kind in TapKind::ALL {
            taps.attach(kind).unwrap();
        }
        taps
    }

    fn set_tap(taps: &TapSet<FakeTaps>, kind: TapKind, valid: bool, enabled: bool) {
        let id = taps.taps[kind as usize].attached.unwrap();
        taps.backend.state.borrow_mut().insert(id, (valid, enabled));
    }

    #[test]
    fn healthy_taps_are_left_alone() {
        let mut taps = fake_tap_set();
        assert!(!taps.check());
        assert!(!taps.check());
        assert_eq!(taps.backend.created, TapKind::ALL);
    }

    #[test]
    fn a_tap_disabled_without_notice_is_reenabled_and_interrupts_tracking() {
        for kind in TapKind::ALL {
            let mut taps = fake_tap_set();
            let before = taps.taps[kind as usize].attached;
            set_tap(&taps, kind, true, false);
            assert!(taps.check());
            assert_eq!(taps.taps[kind as usize].attached, before);
            assert_eq!(taps.backend.created.len(), 2);
            assert!(!taps.check());
        }
    }

    #[test]
    fn an_invalidated_tap_is_recreated() {
        for (valid, enabled) in [(false, true), (false, false)] {
            let mut taps = fake_tap_set();
            set_tap(&taps, TapKind::Key, valid, enabled);
            assert!(taps.check());
            assert_eq!(
                taps.backend.created,
                [TapKind::Key, TapKind::Observation, TapKind::Key]
            );
            assert!(!taps.check());
        }
    }

    #[test]
    fn a_tap_that_cannot_be_recreated_is_retried_on_the_next_check() {
        let mut taps = fake_tap_set();
        set_tap(&taps, TapKind::Observation, false, false);
        taps.backend.refuse = true;
        // Accessibility was revoked: the dead tap is released, not kept.
        assert!(taps.check());
        assert!(taps.taps[TapKind::Observation as usize].attached.is_none());
        assert!(taps.taps[TapKind::Observation as usize].failing);
        // Still refused: nothing more was missed, so no second interruption.
        assert!(!taps.check());
        taps.backend.refuse = false;
        assert!(!taps.check());
        assert!(taps.taps[TapKind::Observation as usize].attached.is_some());
        assert!(!taps.taps[TapKind::Observation as usize].failing);
        assert_eq!(taps.backend.created.last(), Some(&TapKind::Observation));
    }

    #[test]
    fn input_asks_for_a_tap_check_only_after_the_spacing() {
        let at = |nanos| CaptureInstant::from_nanos(nanos);
        let spacing = TAP_CHECK_SPACING.as_nanos() as u64;
        assert!(tap_check_due(0, at(spacing)));
        assert!(!tap_check_due(spacing, at(spacing)));
        assert!(!tap_check_due(spacing, at(2 * spacing - 1)));
        assert!(tap_check_due(spacing, at(2 * spacing)));
        // A delayed older event never asks.
        assert!(!tap_check_due(2 * spacing, at(spacing)));
    }

    #[test]
    fn callback_timestamps_preserve_nanoseconds_and_short_tap_discard() {
        let start = 60_000_000_000;
        let edges = callback_input(&[
            (start, InputEvent::Flags(OPTION_KEY_MASK)),
            (start + 80_000_000, InputEvent::Flags(0)),
        ]);
        assert_eq!(edges.len(), 2);
        let mut capture = crate::dictation::DictationCapture::new(16_000);
        capture.start_at(edges[0].capture_at);
        assert!(matches!(
            capture.finish(edges[1].capture_at),
            crate::dictation::Finish::Discard
        ));
        assert_eq!(edges[0].capture_at.as_nanos(), start);
        assert_eq!(edges[1].capture_at.as_nanos(), start + 80_000_000);
    }

    #[test]
    fn callback_press_reaches_intentional_hold_on_the_audio_clock() {
        let now = capture_time();
        let press = callback_input(&[(now.as_nanos(), InputEvent::Flags(OPTION_KEY_MASK))])[0];
        // This capture has no recording environment, so threshold checks cannot mute audio.
        let mut capture = crate::dictation::DictationCapture::new(16_000);
        capture.start_at(press.capture_at);
        assert!(!capture.become_intentional(now + Duration::from_millis(299)));
        assert!(capture.become_intentional(now + Duration::from_millis(300)));
        assert!(!capture.become_intentional(now + Duration::from_millis(301)));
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

    #[test]
    fn callback_release_trims_delayed_audio_at_the_physical_boundary() {
        let start = 60_000_000_000;
        let edges = callback_input(&[
            (start, InputEvent::Flags(OPTION_KEY_MASK)),
            (start + 1_000_000_000, InputEvent::Flags(0)),
        ]);
        // Handle both edges late: the timeline already includes post-release audio.
        let mut capture = ingest_timeline(CaptureInstant::from_nanos(start));
        capture.start_at(edges[0].capture_at);
        let crate::dictation::Finish::Transcribe(clip) = capture.finish(edges[1].capture_at) else {
            panic!("one second hold must transcribe");
        };
        assert_eq!(clip.duration_ms(), 1_450);
        let samples = clip.into_transcription_samples();
        assert_eq!(&samples[..7_200], &[0.25; 7_200]);
        assert_eq!(&samples[7_200..], &[0.5; 16_000]);
    }

    #[test]
    fn callback_double_tap_locks_for_modifier_and_key_bindings() {
        let command = COMMAND_KEY_MASK | crate::app_settings::RIGHT_COMMAND_MASK;
        let right_command = RuntimeHotkey {
            modifiers: crate::app_settings::HotkeyModifiers {
                command: Some(crate::app_settings::ModifierSide::Right),
                ..Default::default()
            },
            key_code: None,
        };
        let key_chord = RuntimeHotkey {
            key_code: Some(49),
            ..right_command
        };
        for (binding, flags) in [
            (option_binding(), OPTION_KEY_MASK),
            (right_command, command),
            (function_binding(), FUNCTION_KEY_MASK),
            (key_chord, command),
        ] {
            let start = 60_000_000_000;
            let mut hotkey = DictationHotkey::with_binding(false, capture_time(), true, binding);
            let press = binding
                .key_code
                .map_or(InputEvent::Flags(flags), |code| InputEvent::Key {
                    code,
                    down: true,
                    flags,
                });
            let release = binding
                .key_code
                .map_or(InputEvent::Flags(0), |code| InputEvent::Key {
                    code,
                    down: false,
                    flags,
                });
            let edges = callback_input(&[
                (start, press),
                (start + 80_000_000, release),
                (start + 180_000_000, press),
                (start + 260_000_000, release),
                (start + 1_000_000_000, press),
                (start + 1_080_000_000, release),
            ]);
            let mut capture = ingest_timeline(CaptureInstant::from_nanos(start));
            let mut discarded = 0;
            let mut clips = Vec::new();
            let actions: Vec<_> = edges
                .into_iter()
                .map(|edge| {
                    let action = hotkey.process(edge.event, edge.capture_at);
                    match action {
                        Some(HotkeyAction::Start) => capture.start_at(edge.capture_at),
                        Some(HotkeyAction::Finish) => match capture.finish(edge.capture_at) {
                            crate::dictation::Finish::Discard => discarded += 1,
                            crate::dictation::Finish::Transcribe(clip) => clips.push(clip),
                        },
                        None => {}
                        _ => panic!("unexpected hotkey action"),
                    }
                    assert_eq!(hotkey.is_recording(), capture.is_recording());
                    action
                })
                .collect();
            assert_eq!(
                actions,
                vec![
                    Some(HotkeyAction::Start),
                    Some(HotkeyAction::Finish),
                    Some(HotkeyAction::Start),
                    None,
                    Some(HotkeyAction::Finish),
                    None,
                ]
            );
            assert!(!hotkey.is_recording());
            assert_eq!(discarded, 1);
            assert_eq!(clips.len(), 1);
            let clip = clips.pop().unwrap();
            assert_eq!(clip.duration_ms(), 1_270);
            let samples = clip.into_transcription_samples();
            assert_eq!(&samples[..4_320], &[0.25; 4_320]);
            assert_eq!(&samples[4_320..], &[0.5; 16_000]);
        }
    }

    #[test]
    fn callback_hold_and_double_tap_boundaries_are_milliseconds() {
        for duration_ms in [299, 300, 301] {
            let start = 60_000_000_000;
            let press = InputEvent::Flags(OPTION_KEY_MASK);
            let release = InputEvent::Flags(0);
            let edges =
                callback_input(&[(start, press), (start + duration_ms * 1_000_000, release)]);
            let mut capture = crate::dictation::DictationCapture::new(16_000);
            capture.start_at(edges[0].capture_at);
            assert_eq!(
                matches!(
                    capture.finish(edges[1].capture_at),
                    crate::dictation::Finish::Discard
                ),
                duration_ms < 300
            );
            let edges = callback_input(&[
                (start, press),
                (start + 80_000_000, release),
                (start + 180_000_000, press),
                (start + (80 + duration_ms) * 1_000_000, release),
            ]);
            let mut hotkey = test_hotkey(false, capture_time());
            for edge in edges {
                hotkey.process(edge.event, edge.capture_at);
            }
            assert_eq!(hotkey.is_recording(), duration_ms < 300);
        }
    }

    const NO_FLAGS: u64 = 0;

    fn capture_time() -> CaptureInstant {
        CaptureInstant::from_nanos(60_000_000_000)
    }

    // One second of 0.25 from `start`, one second of 0.5, then half a second of
    // 0.75 past the release at `start + 1s`, so clips expose their boundaries.
    fn ingest_timeline(start: CaptureInstant) -> crate::dictation::DictationCapture {
        let mut capture = crate::dictation::DictationCapture::new(16_000);
        capture.ingest(&vec![0.25; 16_000], start);
        capture.ingest(&vec![0.5; 16_000], start + Duration::from_secs(1));
        capture.ingest(&vec![0.75; 8_000], start + Duration::from_millis(1_500));
        capture
    }

    fn option_binding() -> RuntimeHotkey {
        RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(OPTION_KEY_MASK),
            key_code: None,
        }
    }

    fn function_binding() -> RuntimeHotkey {
        RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(FUNCTION_KEY_MASK),
            key_code: None,
        }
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

    fn test_hotkey(trigger_down: bool, now: CaptureInstant) -> DictationHotkey {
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
    fn delayed_neutral_callback_after_recovery_preserves_the_next_hold() {
        for double_tap_enabled in [false, true] {
            for (neutral_event, offset_ms) in [
                (InputEvent::Flags(0), 0),
                (InputEvent::Flags(0), 100),
                (
                    InputEvent::Key {
                        code: 48,
                        down: false,
                        flags: 0,
                    },
                    0,
                ),
                (
                    InputEvent::Key {
                        code: 48,
                        down: false,
                        flags: 0,
                    },
                    100,
                ),
            ] {
                let now = capture_time();
                let mut hotkey = test_hotkey(false, now);
                hotkey.set_double_tap_enabled(double_tap_enabled);
                let down = callback_input(&[(
                    now.as_nanos(),
                    InputEvent::Key {
                        code: 48,
                        down: true,
                        flags: COMMAND_KEY_MASK,
                    },
                )])[0];
                hotkey.process(down.event, down.capture_at);

                // Two native neutral samples repair the missing key-up, but an old
                // neutral release has not reached its tap callback yet.
                let first_sample = now + Duration::from_secs(1);
                let repaired = first_sample + STALE_KEY_NEUTRAL_DURATION;
                hotkey.recover_stale_keys_with(|| first_sample, || 0, |_| false);
                hotkey.recover_stale_keys_with(|| repaired, || 0, |_| false);
                let neutral_at = first_sample + Duration::from_millis(offset_ms);
                let neutral = callback_input(&[(neutral_at.as_nanos(), neutral_event)])[0];
                assert_eq!(hotkey.process(neutral.event, neutral.capture_at), None);

                for attempt in 0..3 {
                    let press = repaired + Duration::from_secs(1 + attempt * 2);
                    let release = press + Duration::from_secs(1);
                    let edges = callback_input(&[
                        (press.as_nanos(), InputEvent::Flags(OPTION_KEY_MASK)),
                        (release.as_nanos(), InputEvent::Flags(0)),
                    ]);
                    let mut capture = ingest_timeline(press);
                    assert_eq!(
                        hotkey.process(edges[0].event, edges[0].capture_at),
                        Some(HotkeyAction::Start),
                        "attempt {attempt}, double_tap_enabled={double_tap_enabled}"
                    );
                    capture.start_at(edges[0].capture_at);
                    assert_eq!(
                        hotkey.process(edges[1].event, edges[1].capture_at),
                        Some(HotkeyAction::Finish)
                    );
                    let crate::dictation::Finish::Transcribe(clip) =
                        capture.finish(edges[1].capture_at)
                    else {
                        panic!("the hold must produce a clip");
                    };
                    assert_eq!(clip.duration_ms(), 1_450);
                    let samples = clip.into_transcription_samples();
                    assert_eq!(&samples[..7_200], &[0.25; 7_200]);
                    assert_eq!(&samples[7_200..], &[0.5; 16_000]);
                    assert!(!hotkey.is_recording());
                }
            }
        }
    }

    #[test]
    fn a_key_latched_only_in_session_state_reads_as_released() {
        const TAB: u16 = 48;
        let state = |session: bool, hid: bool| {
            move |source: u32, _: u16| {
                if source == COMBINED_SESSION_STATE {
                    session
                } else {
                    hid
                }
            }
        };
        // Command-Tab swallowed Tab's release: the session still says down,
        // the physical keyboard says up.
        assert!(!reads_held(TAB, state(true, false)));
        assert!(reads_held(TAB, state(true, true)));
        assert!(!reads_held(TAB, state(false, true)));
        assert!(!reads_held(TAB, state(false, false)));
    }

    fn key_binding(code: u16) -> RuntimeHotkey {
        RuntimeHotkey {
            modifiers: crate::app_settings::HotkeyModifiers::default(),
            key_code: Some(code),
        }
    }

    fn option_command_binding() -> RuntimeHotkey {
        RuntimeHotkey {
            modifiers: crate::app_settings::modifiers_from_flags(
                OPTION_KEY_MASK | COMMAND_KEY_MASK,
            ),
            key_code: None,
        }
    }

    /// Samples a neutral keyboard twice, as the listener's idle turns do,
    /// and returns the repaired instant.
    fn recover_after_neutral_window(
        hotkey: &mut DictationHotkey,
        at: CaptureInstant,
    ) -> CaptureInstant {
        assert!(!hotkey.recover_stale_keys_with(|| at, || 0, |_| false));
        let repaired = at + STALE_KEY_NEUTRAL_DURATION;
        assert!(hotkey.recover_stale_keys_with(|| repaired, || 0, |_| false));
        repaired
    }

    /// Command-Tab: the app switcher swallows Tab's key-up, leaving Tab tracked.
    fn command_tab(hotkey: &mut DictationHotkey, at: CaptureInstant) -> CaptureInstant {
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
    fn neutral_keyboard_rearms_after_a_missing_modifier_release() {
        for double_tap_enabled in [false, true] {
            for finish_locked in [false, true] {
                if finish_locked && !double_tap_enabled {
                    continue;
                }
                let now = capture_time();
                let mut hotkey = test_hotkey(false, now);
                hotkey.set_double_tap_enabled(double_tap_enabled);
                let mut trace = vec![(0, OPTION_KEY_MASK, Some(HotkeyAction::Start))];
                if finish_locked {
                    trace.extend([
                        (80, 0, Some(HotkeyAction::Finish)),
                        (180, OPTION_KEY_MASK, Some(HotkeyAction::Start)),
                        (260, 0, None),
                        (1_000, OPTION_KEY_MASK, Some(HotkeyAction::Finish)),
                    ]);
                } else {
                    trace.extend([
                        (
                            50,
                            OPTION_KEY_MASK | SHIFT_KEY_MASK,
                            Some(HotkeyAction::Discard),
                        ),
                        (100, SHIFT_KEY_MASK, None),
                    ]);
                }
                let edges = callback_input(
                    &trace
                        .iter()
                        .map(|(ms, flags, _)| {
                            (
                                (now + Duration::from_millis(*ms)).as_nanos(),
                                InputEvent::Flags(*flags),
                            )
                        })
                        .collect::<Vec<_>>(),
                );
                for (edge, (_, _, expected)) in edges.into_iter().zip(trace) {
                    assert_eq!(hotkey.process(edge.event, edge.capture_at), expected);
                }
                assert!(matches!(hotkey.state, State::Dirty));
                assert!(hotkey.pressed_keys.is_empty());

                // The final modifier release never reached either callback. Native
                // neutrality must repair suppression without synthesizing a capture.
                let first = now + Duration::from_secs(2);
                hotkey.recover_stale_keys_with(|| first, || 0, |_| false);
                hotkey.recover_stale_keys_with(
                    || first + STALE_KEY_NEUTRAL_DURATION,
                    || 0,
                    |_| false,
                );
                assert!(!hotkey.is_recording());
                let press = now + Duration::from_secs(5);
                assert_eq!(
                    hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), press),
                    Some(HotkeyAction::Start),
                    "double_tap_enabled={double_tap_enabled}, finish_locked={finish_locked}"
                );
                assert_eq!(
                    hotkey.process(InputEvent::Flags(0), press + Duration::from_secs(1)),
                    Some(HotkeyAction::Finish)
                );
                assert!(!hotkey.is_recording());
            }
        }
    }

    #[test]
    fn arrow_function_metadata_does_not_block_the_next_option_hold() {
        // Observed after an arrow key-up with no physical keys held: numeric-pad,
        // secondary-Fn, and noncoalesced flags remain in native session state.
        let arrow_flags = 0x00a0_0100;
        for double_tap_enabled in [false, true] {
            let now = capture_time();
            let mut hotkey = test_hotkey(false, now);
            hotkey.set_double_tap_enabled(double_tap_enabled);
            let trace = [
                (0, InputEvent::Flags(OPTION_KEY_MASK)),
                (15, InputEvent::Flags(OPTION_KEY_MASK | SHIFT_KEY_MASK)),
                (
                    30,
                    InputEvent::Key {
                        code: 123,
                        down: true,
                        flags: arrow_flags | OPTION_KEY_MASK | SHIFT_KEY_MASK,
                    },
                ),
                (150, InputEvent::Flags(OPTION_KEY_MASK)),
                (155, InputEvent::Flags(0x100)),
                (
                    180,
                    InputEvent::Key {
                        code: 123,
                        down: false,
                        flags: arrow_flags,
                    },
                ),
            ];
            let edges = callback_input(
                &trace.map(|(ms, event)| ((now + Duration::from_millis(ms)).as_nanos(), event)),
            );
            let actions = edges
                .into_iter()
                .filter_map(|edge| hotkey.process(edge.event, edge.capture_at))
                .collect::<Vec<_>>();
            assert_eq!(actions, [HotkeyAction::Start, HotkeyAction::Discard]);
            assert!(matches!(hotkey.state, State::Dirty));
            assert!(hotkey.pressed_keys.is_empty());

            let first = now + Duration::from_secs(1);
            hotkey.recover_stale_keys_with(|| first, || arrow_flags, |_| false);
            hotkey.recover_stale_keys_with(
                || first + STALE_KEY_NEUTRAL_DURATION,
                || arrow_flags,
                |_| false,
            );
            assert!(!hotkey.is_recording());
            let press = now + Duration::from_secs(5);
            assert_eq!(
                hotkey.process(InputEvent::Flags(OPTION_KEY_MASK), press),
                Some(HotkeyAction::Start),
                "double_tap_enabled={double_tap_enabled}"
            );
            assert_eq!(
                hotkey.process(InputEvent::Flags(0x100), press + Duration::from_secs(1)),
                Some(HotkeyAction::Finish)
            );
        }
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
