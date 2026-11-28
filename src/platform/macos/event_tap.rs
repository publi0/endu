//! The CoreGraphics event tap behind `InputMonitor`: a listen-and-suppress
//! tap on its own run loop, tap health checks, and Enter-to-submit
//! suppression predicted with the listener's own shortcut machine.

#[cfg(test)]
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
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

use crate::audio::CaptureInstant;
use crate::doorbell::Doorbell;
use crate::suppression::hook::{INPUT_QUEUE_CAPACITY, InputControls, InputHook, Verdict};
use crate::suppression::{
    InputActivity, InputEvent, ObservedInputEvent, PendingInputAcknowledgement, PendingInputEvents,
};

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

type EventRef = *mut c_void;
type EventTapCallback = unsafe extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: EventRef,
    user_info: *mut c_void,
) -> EventRef;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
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
    controls: InputControls,
    stop: Arc<RunLoopStop>,
    worker: Option<JoinHandle<()>>,
}

impl InputMonitor {
    /// Starts the event tap. `wake` rings after every queued event so an
    /// idle listener can block instead of polling.
    pub fn start(wake: Arc<Doorbell>) -> Result<Self> {
        let (sender, events) = mpsc::sync_channel::<ObservedInputEvent>(INPUT_QUEUE_CAPACITY);
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let activity = InputActivity::default();
        let stop = Arc::new(RunLoopStop::default());
        let tap_stop = stop.clone();
        let controls = InputControls::default();
        let paste_key_code = crate::platform::keyboard::key_code_for('v').unwrap_or(9);
        let pending = PendingInputEvents::default();
        tracing::info!(
            paste_key_code,
            "resolved paste key for active keyboard layout"
        );
        let hook = InputHook::new(
            sender,
            wake,
            activity.clone(),
            controls.clone(),
            pending.clone(),
        );
        let worker = thread::spawn(move || run_event_tap(hook, tap_stop, ready_sender));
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
            controls,
            stop,
            worker: Some(worker),
        })
    }

    pub fn set_escape_cancels(&self, enabled: bool) {
        self.controls.set_escape_cancels(enabled);
    }

    pub fn set_suspended(&self, suspended: bool) {
        self.controls.set_suspended(suspended);
    }

    pub fn reset_submit_guard(&self, locked: bool) {
        self.controls.reset_submit_guard(locked);
    }

    pub fn submit_epoch(&self) -> u64 {
        self.controls.submit_epoch()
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

struct EventTapContext {
    hook: InputHook,
    key_tap: AtomicPtr<c_void>,
    observation_tap: AtomicPtr<c_void>,
    health_source: AtomicPtr<c_void>,
    // Boot-clock nanoseconds of the last input-driven tap check request.
    last_health_request: AtomicU64,
}

fn run_event_tap(hook: InputHook, stop: Arc<RunLoopStop>, ready: SyncSender<Result<()>>) {
    // Declared before every tap, source and observer so it outlives them all.
    let mut context = Box::new(EventTapContext {
        hook,
        key_tap: AtomicPtr::new(ptr::null_mut()),
        observation_tap: AtomicPtr::new(ptr::null_mut()),
        health_source: AtomicPtr::new(ptr::null_mut()),
        last_health_request: AtomicU64::new(0),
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
        interrupted(context);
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
        interrupted(context);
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
        context
            .hook
            .activity
            .mark_interaction(InputEvent::MouseDown);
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
    let verdict = context.hook.observe(input, capture_at, autorepeat);
    stop_if_disconnected(context);
    match verdict {
        Verdict::Withhold => ptr::null_mut(),
        Verdict::Pass => event,
    }
}

/// Reports input the taps missed to the listener.
fn interrupted(context: &EventTapContext) {
    context.hook.interrupted();
    stop_if_disconnected(context);
}

fn stop_if_disconnected(context: &EventTapContext) {
    if context.hook.disconnected() {
        // SAFETY: Callbacks run on the event-tap thread's run loop.
        unsafe { CFRunLoopStop(CFRunLoopGetCurrent()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_settings::RuntimeHotkey;
    use crate::app_settings::{
        COMMAND_KEY_MASK, FUNCTION_KEY_MASK, OPTION_KEY_MASK, SHIFT_KEY_MASK,
    };
    use crate::suppression::DictationHotkey;
    use crate::suppression::tests::*;
    use crate::suppression::{HotkeyAction, STALE_KEY_NEUTRAL_DURATION, State};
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

    // Drive the real callback without installing a tap or posting global input.
    fn callback_input(timestamps_and_events: &[(u64, InputEvent)]) -> Vec<ObservedInputEvent> {
        let (sender, receiver) = mpsc::sync_channel(INPUT_QUEUE_CAPACITY);
        let mut context = EventTapContext {
            hook: InputHook::new(
                sender,
                Arc::default(),
                InputActivity::default(),
                InputControls::default(),
                PendingInputEvents::default(),
            ),
            key_tap: AtomicPtr::new(ptr::null_mut()),
            observation_tap: AtomicPtr::new(ptr::null_mut()),
            // No source: the callback's tap-check request is a no-op here.
            health_source: AtomicPtr::new(ptr::null_mut()),
            last_health_request: AtomicU64::new(0),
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
}
