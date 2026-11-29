//! The low-level keyboard and mouse hooks behind `InputMonitor`, on a
//! thread of their own. They translate Windows input into the shortcut
//! machine's events (`keymap`) and apply the shared hook's verdict
//! (`suppression::hook`).
//!
//! Two Windows specifics on top of macOS behaviour:
//! - Releasing Alt or Windows alone opens the menu bar or Start. When that
//!   release would follow a press only Endu saw (a modifier-only shortcut,
//!   or a chord whose key Endu withheld), the release is swallowed and
//!   replayed after an unassigned key, so the system sees a chord.
//! - Windows removes a hook that stalls past its timeout without telling
//!   it. Raw keyboard input, which no timeout removes, reaches the same
//!   thread after the hook for every key; a key the hooks did not see for a
//!   while means they were removed, and they are reinstalled. Nothing wakes
//!   the thread while no key is pressed.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use color_eyre::eyre::{Result, eyre};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_INPUTSINK, RegisterRawInputDevices};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, PM_NOREMOVE,
    PeekMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassW, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_QUIT,
    WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_XBUTTONDOWN, WNDCLASSW,
};
use windows::core::w;

use super::key_events::{
    Action, KeyState, NativeKey, forget_released, hook_delay, settle, translate,
};
use super::keyboard::SYNTHETIC_EVENT_MARKER;
use super::keymap::VK_MASK;
use crate::audio::CaptureInstant;
use crate::doorbell::Doorbell;
use crate::suppression::hook::{INPUT_QUEUE_CAPACITY, InputControls, InputHook};
use crate::suppression::{
    InputActivity, InputEvent, ObservedInputEvent, PendingInputAcknowledgement, PendingInputEvents,
};

/// A key this long after the hooks' last event means the hooks were removed.
/// Live hooks run before the key's raw input arrives, so they are never
/// behind; the margin covers the tick's resolution.
const HOOK_SILENCE: Duration = Duration::from_secs(1);

pub struct InputMonitor {
    pub events: Receiver<ObservedInputEvent>,
    pub activity: InputActivity,
    pending: PendingInputEvents,
    controls: InputControls,
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl InputMonitor {
    /// Starts the hooks. `wake` rings after every queued event so an idle
    /// listener can block instead of polling.
    pub fn start(wake: Arc<Doorbell>) -> Result<Self> {
        let (sender, events) = mpsc::sync_channel::<ObservedInputEvent>(INPUT_QUEUE_CAPACITY);
        let (ready_sender, ready) = mpsc::sync_channel(1);
        let activity = InputActivity::default();
        let controls = InputControls::default();
        let pending = PendingInputEvents::default();
        let hook = InputHook::new(
            sender,
            wake,
            activity.clone(),
            controls.clone(),
            pending.clone(),
        );
        let worker = thread::Builder::new()
            .name("endu-input-hook".into())
            .spawn(move || run_hooks(hook, ready_sender))?;
        let thread_id = match ready.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(thread_id)) => thread_id,
            Ok(Err(error)) => {
                let _ = worker.join();
                return Err(error);
            }
            Err(_) => return Err(eyre!("timed out starting the keyboard hook")),
        };
        Ok(Self {
            events,
            activity,
            pending,
            controls,
            thread_id,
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
        // SAFETY: Ends the hook thread's message loop.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct HookThread {
    hook: InputHook,
    keys: KeyState,
    keyboard: Option<HHOOK>,
    mouse: Option<HHOOK>,
    /// `GetTickCount` at the last event the keyboard hook saw.
    last_keyboard_event_tick: u32,
    /// The hooks were reinstalled (or failed to reinstall) and have seen
    /// nothing since. An elevated window in front keeps them silent;
    /// reinstalling again would only interrupt the listener every check.
    silenced: bool,
}

thread_local! {
    static HOOKS: RefCell<Option<HookThread>> = const { RefCell::new(None) };
}

fn install_hooks() -> Result<(HHOOK, HHOOK)> {
    // SAFETY: The executable's own module handle.
    let module = unsafe { GetModuleHandleW(None) }?;
    let instance = HINSTANCE(module.0);
    // SAFETY: Both procedures are 'static and run on this thread's queue.
    let keyboard =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(instance), 0) }
            .map_err(|error| eyre!("could not install the keyboard hook: {error}"))?;
    // SAFETY: As above.
    let mouse = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), Some(instance), 0) }
    {
        Ok(mouse) => mouse,
        Err(error) => {
            // SAFETY: Removes the hook installed just above.
            let _ = unsafe { UnhookWindowsHookEx(keyboard) };
            return Err(eyre!("could not install the mouse hook: {error}"));
        }
    };
    Ok((keyboard, mouse))
}

fn remove_hooks(thread: &mut HookThread) {
    for hook in [thread.keyboard.take(), thread.mouse.take()]
        .into_iter()
        .flatten()
    {
        // SAFETY: Each hook was installed by this thread.
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
}

fn tick() -> u32 {
    // SAFETY: Reads the millisecond tick count.
    unsafe { GetTickCount() }
}

fn run_hooks(hook: InputHook, ready: SyncSender<Result<u32>>) {
    let mut message = MSG::default();
    // Creates this thread's message queue before anyone posts to it.
    // SAFETY: A plain peek on the calling thread's queue.
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
    let (keyboard, mouse) = match install_hooks() {
        Ok(hooks) => hooks,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    HOOKS.with(|slot| {
        *slot.borrow_mut() = Some(HookThread {
            hook,
            keys: KeyState::default(),
            keyboard: Some(keyboard),
            mouse: Some(mouse),
            last_keyboard_event_tick: tick(),
            silenced: false,
        });
    });
    let watcher = watch_raw_keyboard();
    let paste_key_code = super::keyboard::key_code_for('v').unwrap_or(9);
    tracing::info!(
        paste_key_code,
        "resolved paste key for active keyboard layout"
    );
    // SAFETY: Reads this thread's id.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    // SAFETY: The message loop that delivers this thread's hooks and timer.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        if message.message == WM_INPUT {
            check_hooks(message.time);
        }
        // SAFETY: Dispatches messages for this thread; the default procedure
        // releases raw input.
        unsafe { DispatchMessageW(&message) };
    }
    if let Some(window) = watcher {
        // SAFETY: The window was created on this thread.
        let _ = unsafe { DestroyWindow(window) };
    }
    super::input_state::set_withheld(&[]);
    HOOKS.with(|slot| {
        if let Some(mut thread) = slot.borrow_mut().take() {
            remove_hooks(&mut thread);
        }
    });
}

/// A message-only window that receives every key as raw input, even while
/// another app has focus. `None` leaves the hooks unchecked.
fn watch_raw_keyboard() -> Option<HWND> {
    unsafe extern "system" fn procedure(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: Default handling, which also frees raw input.
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
    // SAFETY: The executable's module, a window class with a static
    // procedure, and a window owned by this thread.
    let window = unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: module.into(),
            lpszClassName: w!("EnduHookWatch"),
            ..Default::default()
        };
        RegisterClassW(&class);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EnduHookWatch"),
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(module.into()),
            None,
        )
        .ok()?
    };
    let keyboard = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x06,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: window,
    };
    // SAFETY: One device description for this thread's window.
    if let Err(error) =
        unsafe { RegisterRawInputDevices(&[keyboard], size_of::<RAWINPUTDEVICE>() as u32) }
    {
        tracing::warn!(%error, "could not watch raw keyboard input; hooks stay unchecked");
        // SAFETY: Created above on this thread.
        let _ = unsafe { DestroyWindow(window) };
        return None;
    }
    Some(window)
}

/// For a key Windows delivered at `key_tick`: reinstalls hooks Windows
/// removed after a timeout, then tells the listener input was missed.
fn check_hooks(key_tick: u32) {
    let reinstalled = HOOKS.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return None;
        };
        let thread = slot.as_mut()?;
        let silent_for = key_tick.wrapping_sub(thread.last_keyboard_event_tick);
        // A key older than the hooks' last event wraps to a huge value.
        if thread.silenced
            || silent_for < HOOK_SILENCE.as_millis() as u32
            || silent_for > u32::MAX / 2
        {
            return None;
        }
        remove_hooks(thread);
        match install_hooks() {
            Ok((keyboard, mouse)) => {
                thread.keyboard = Some(keyboard);
                thread.mouse = Some(mouse);
                thread.last_keyboard_event_tick = tick();
                thread.silenced = true;
                thread.keys = KeyState::default();
                super::input_state::set_withheld(&[]);
                tracing::warn!("Windows removed the input hooks; reinstalled them");
                Some(true)
            }
            Err(error) => {
                thread.last_keyboard_event_tick = tick();
                thread.silenced = true;
                super::input_state::set_withheld(&[]);
                tracing::error!(%error, "could not reinstall the input hooks");
                Some(false)
            }
        }
    });
    if reinstalled.is_some() {
        HOOKS.with(|slot| {
            if let Some(thread) = slot.borrow().as_ref() {
                thread.hook.interrupted();
            }
        });
    }
}

fn stop_if_disconnected(thread: &HookThread) {
    if thread.hook.disconnected() {
        // SAFETY: Ends this thread's message loop.
        unsafe { PostQuitMessage(0) };
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code != HC_ACTION as i32 {
        // SAFETY: Forwarding is always allowed.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: For HC_ACTION, `lparam` points to the event's KBDLLHOOKSTRUCT.
    let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    // Endu's own keys count as input Windows saw too (`check_hooks`).
    HOOKS.with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut()
            && let Some(thread) = slot.as_mut()
        {
            thread.last_keyboard_event_tick = tick();
            thread.silenced = false;
        }
    });
    if event.dwExtraInfo == SYNTHETIC_EVENT_MARKER {
        // SAFETY: As above.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let key = NativeKey {
        vk: event.vkCode as u16,
        scan: event.scanCode,
        extended: event.flags.0 & LLKHF_EXTENDED.0 != 0,
        down: matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN),
    };
    let now = CaptureInstant::now();
    let capture_at = now
        .checked_sub(hook_delay(tick(), event.time))
        .unwrap_or(now);
    let dictation_binding = crate::app_settings::runtime_hotkeys().dictation;
    let action = HOOKS.with(|slot| {
        // Never re-entered in practice; if it were, pass the key through.
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return Action::Pass;
        };
        let Some(thread) = slot.as_mut() else {
            return Action::Pass;
        };
        let normalized_vk = super::key_events::normalize_vk(key);
        if let Some(flags) =
            forget_released(&mut thread.keys, normalized_vk, super::input_state::vk_down)
        {
            tracing::info!("forgot modifiers released outside the hook");
            thread
                .hook
                .observe(InputEvent::Flags(flags), capture_at, false);
        }
        let Some((input, repeat)) = translate(&mut thread.keys, key) else {
            return Action::Pass;
        };
        let verdict = thread.hook.observe(input, capture_at, repeat);
        stop_if_disconnected(thread);
        let action = settle(&mut thread.keys, key, verdict, &dictation_binding);
        super::input_state::set_withheld(&thread.keys.withheld);
        action
    });
    match action {
        Action::Pass => {
            // SAFETY: Forwarding is always allowed.
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
        Action::Withhold => LRESULT(1),
        Action::Mask if replay_masked_release(key) => LRESULT(1),
        // Windows refused the injection (an elevated foreground window): let
        // the release through rather than leave the key held.
        Action::Mask => {
            // SAFETY: Forwarding is always allowed.
            unsafe { CallNextHookEx(None, code, wparam, lparam) }
        }
    }
}

fn key_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: SYNTHETIC_EVENT_MARKER,
            },
        },
    }
}

/// Taps the mask key, then replays the swallowed release.
fn replay_masked_release(release: NativeKey) -> bool {
    let extended = if release.extended {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    let inputs = [
        key_input(VK_MASK, 0, KEYBD_EVENT_FLAGS(0)),
        key_input(VK_MASK, 0, KEYEVENTF_KEYUP),
        key_input(release.vk, release.scan as u16, KEYEVENTF_KEYUP | extended),
    ];
    // SAFETY: A valid array of keyboard inputs.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    sent as usize == inputs.len()
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let message = wparam.0 as u32;
        // Skip high-frequency pointer moves before touching TLS.
        if matches!(
            message,
            WM_LBUTTONDOWN
                | WM_RBUTTONDOWN
                | WM_MBUTTONDOWN
                | WM_XBUTTONDOWN
                | WM_MOUSEWHEEL
                | WM_MOUSEHWHEEL
        ) {
            HOOKS.with(|slot| {
                let Ok(mut slot) = slot.try_borrow_mut() else {
                    return;
                };
                let Some(thread) = slot.as_mut() else {
                    return;
                };
                match message {
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                        thread
                            .hook
                            .observe(InputEvent::MouseDown, CaptureInstant::now(), false);
                        stop_if_disconnected(thread);
                    }
                    // Scrolling only invalidates Enter-to-submit; never a MouseDown,
                    // which would wake the listener at the wheel's rate.
                    WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                        thread.hook.activity.mark_interaction(InputEvent::MouseDown);
                    }
                    _ => {}
                }
            });
        }
    }
    // SAFETY: Forwarding is always allowed.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
