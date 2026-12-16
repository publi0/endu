//! Zero-root in-process X11 / XWayland services built on `x11rb`:
//! - Clipboard ownership and reading (works on Xorg and GNOME 40 XWayland
//!   without `xclip` or `wl-clipboard`, and without Wayland focus flashes).
//! - Active window PID lookup (`_NET_ACTIVE_WINDOW` / `_NET_WM_PID`, no `xprop`).
//! - Key injection (`Ctrl+V`, `Return`) via XTEST (no `xdotool` or `/dev/uinput`).
//! - Global raw keyboard/mouse monitoring via XInput2 (`XI_RawKeyPress` /
//!   `XI_RawKeyRelease` / `XI_RawButton*`, no `/dev/input` or `input` group).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask,
    KEY_PRESS_EVENT, KEY_RELEASE_EVENT, PropMode, SelectionNotifyEvent, Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

use super::key_events::{self, KeyState, TranslatedEvent};
use super::util::IPC_TIMEOUT;
use crate::audio::CaptureInstant;
use crate::suppression::InputEvent;
use crate::suppression::hook::InputHook;

const XK_SHIFT_L: u32 = 0xffe1;
const XK_SHIFT_R: u32 = 0xffe2;
const XK_CONTROL_L: u32 = 0xffe3;
const XK_CONTROL_R: u32 = 0xffe4;
const XK_ALT_L: u32 = 0xffe9;
const XK_ALT_R: u32 = 0xffea;
const XK_SUPER_L: u32 = 0xffeb;
const XK_SUPER_R: u32 = 0xffec;
const XK_ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const XK_V: u32 = 0x0076;
const XK_RETURN: u32 = 0xff0d;
/// Standard Linux evdev + 8 X11 keycode fallbacks when mapping lookup fails.
const FALLBACK_KEYCODE_SHIFT_L: u8 = 50;
const FALLBACK_KEYCODE_CTRL_L: u8 = 37;
const FALLBACK_KEYCODE_V: u8 = 55;
const FALLBACK_KEYCODE_RETURN: u8 = 36;
/// Spacing between synthetic XTEST key press/release transitions so Xorg and
/// target clients process modifiers and keys cleanly without stuck state.
const XTEST_KEY_STEP_DELAY: Duration = Duration::from_millis(12);
const XTEST_RELEASE_SETTLE_DELAY: Duration = Duration::from_millis(4);
const XTEST_UNSTICK_RETRY_DELAY: Duration = Duration::from_millis(10);
const XTEST_UNSTICK_RETRIES: usize = 3;
/// Modifier keysyms checked in Xorg's live `QueryKeymap` before injecting.
const MODIFIER_KEYSYMS: [u32; 9] = [
    XK_SHIFT_L,
    XK_SHIFT_R,
    XK_CONTROL_L,
    XK_CONTROL_R,
    XK_ALT_L,
    XK_ALT_R,
    XK_SUPER_L,
    XK_SUPER_R,
    XK_ISO_LEVEL3_SHIFT,
];
/// Cap clipboard reads at 2 MiB (512 Ki 32-bit words).
const MAX_CLIPBOARD_WORDS: u32 = 512 * 1024;
/// XInput2 `XIAllDevices` and `XIAllMasterDevices`.
const XI_ALL_DEVICES: u16 = 0;
const XI_ALL_MASTER_DEVICES: u16 = 1;

pub fn has_display() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

/// Completes any pending freedesktop Startup Notification (`DESKTOP_STARTUP_ID`)
/// so GNOME Shell / Mutter immediately clears the busy loading cursor instead
/// of keeping it spinning for 15–60 seconds when launched from Activities or a
/// launcher (including when a second instance forwards `"show"` and exits).
pub fn complete_startup_notification() {
    let Ok(startup_id) = std::env::var("DESKTOP_STARTUP_ID") else {
        return;
    };
    let chunks = super::parsers::format_startup_notify_remove_chunks(&startup_id);
    if chunks.is_empty() || !has_display() {
        return;
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return;
    };
    let root = screen.root;
    let (Some(begin_atom), Some(info_atom)) = (
        intern_atom(&conn, b"_NET_STARTUP_INFO_BEGIN"),
        intern_atom(&conn, b"_NET_STARTUP_INFO"),
    ) else {
        return;
    };
    let Ok(window) = conn.generate_id() else {
        return;
    };
    if conn
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            -100,
            -100,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .is_err()
    {
        return;
    }
    for (index, chunk) in chunks.into_iter().enumerate() {
        let msg_type = if index == 0 { begin_atom } else { info_atom };
        let event = ClientMessageEvent::new(8, window, msg_type, chunk);
        let _ = conn.send_event(false, root, EventMask::PROPERTY_CHANGE, event);
    }
    let _ = conn.destroy_window(window);
    let _ = conn.sync();
}

// ---------------------------------------------------------------------------
// Foreground window PID (`_NET_ACTIVE_WINDOW` -> `_NET_WM_PID`)
// ---------------------------------------------------------------------------

pub fn active_window_pid() -> Option<i32> {
    if !has_display() {
        return None;
    }
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    let active_atom = intern_atom(&conn, b"_NET_ACTIVE_WINDOW")?;
    let pid_atom = intern_atom(&conn, b"_NET_WM_PID")?;

    let active_reply = conn
        .get_property(false, root, active_atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let window = active_reply.value32()?.next()?;
    if window == 0 {
        return None;
    }

    let pid_reply = conn
        .get_property(false, window, pid_atom, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let pid = pid_reply.value32()?.next()?;
    i32::try_from(pid).ok().filter(|&p| p > 0)
}

// ---------------------------------------------------------------------------
// Key injection via XTEST (zero-root on Xorg)
// ---------------------------------------------------------------------------

struct XTestSession {
    conn: RustConnection,
}

impl XTestSession {
    fn open() -> Option<Self> {
        if !has_display() {
            return None;
        }
        let (conn, _) = RustConnection::connect(None).ok()?;
        conn.xtest_get_version(2, 2).ok()?.reply().ok()?;
        Some(Self { conn })
    }
}

/// Persistent XTEST connection guarded by a mutex so X11 sockets are never
/// torn down immediately after a synthetic `KeyRelease` (which can race with
/// Xorg request processing and leave `Ctrl` or `v` logically stuck down).
static XTEST: Mutex<Option<XTestSession>> = Mutex::new(None);

fn with_xtest<T>(f: impl FnOnce(&RustConnection) -> Option<T>) -> Option<T> {
    let mut guard = XTEST.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = XTestSession::open();
    }
    let session = guard.as_ref()?;
    match f(&session.conn) {
        Some(value) => Some(value),
        None => {
            *guard = None;
            None
        }
    }
}

/// Returns `true` if Xorg's live `QueryKeymap` currently reports any modifier
/// key (`Shift`, `Ctrl`, `Alt`, `Super`, `AltGr`) as pressed.
pub fn any_modifier_pressed() -> bool {
    if !has_display() {
        return false;
    }
    with_xtest(|conn| {
        let reply = conn.query_keymap().ok()?.reply().ok()?;
        let modifiers = resolve_modifier_keycodes(conn);
        Some(
            modifiers
                .into_iter()
                .any(|kc| super::parsers::x11_keymap_contains(&reply.keys, kc)),
        )
    })
    .unwrap_or(false)
}

pub fn send_paste(with_shift: bool) -> bool {
    if !has_display() {
        return false;
    }
    with_xtest(|conn| {
        let ctrl = find_keycode(conn, XK_CONTROL_L).unwrap_or(FALLBACK_KEYCODE_CTRL_L);
        let shift = find_keycode(conn, XK_SHIFT_L).unwrap_or(FALLBACK_KEYCODE_SHIFT_L);
        let v = find_keycode(conn, XK_V).unwrap_or(FALLBACK_KEYCODE_V);

        if !fake_key_sync(conn, KEY_PRESS_EVENT, ctrl) {
            return None;
        }
        thread::sleep(XTEST_KEY_STEP_DELAY);
        let shift_down = if with_shift {
            let ok = fake_key_sync(conn, KEY_PRESS_EVENT, shift);
            if ok {
                thread::sleep(XTEST_KEY_STEP_DELAY);
            }
            ok
        } else {
            false
        };
        let v_down = (!with_shift || shift_down) && fake_key_sync(conn, KEY_PRESS_EVENT, v);
        if v_down {
            thread::sleep(XTEST_KEY_STEP_DELAY);
        }
        // Always release every pressed key with explicit server sync and spacing
        // so neither `v`, `Shift`, nor `Ctrl` can remain stuck in Xorg's state.
        let v_up = !v_down || fake_key_sync(conn, KEY_RELEASE_EVENT, v);
        thread::sleep(XTEST_KEY_STEP_DELAY);
        let shift_up = if shift_down {
            let ok = fake_key_sync(conn, KEY_RELEASE_EVENT, shift);
            thread::sleep(XTEST_KEY_STEP_DELAY);
            ok
        } else {
            true
        };
        let ctrl_up = fake_key_sync(conn, KEY_RELEASE_EVENT, ctrl);
        thread::sleep(XTEST_RELEASE_SETTLE_DELAY);
        let verified = if with_shift {
            ensure_keys_released(conn, &[v, shift, ctrl])
        } else {
            ensure_keys_released(conn, &[v, ctrl])
        };
        if !v_up || !shift_up || !ctrl_up || verified.is_none() {
            return None;
        }
        Some(v_down)
    })
    .unwrap_or(false)
}

pub fn send_return() -> bool {
    if !has_display() {
        return false;
    }
    with_xtest(|conn| {
        let ret = find_keycode(conn, XK_RETURN).unwrap_or(FALLBACK_KEYCODE_RETURN);
        if !fake_key_sync(conn, KEY_PRESS_EVENT, ret) {
            return None;
        }
        thread::sleep(XTEST_KEY_STEP_DELAY);
        let up = fake_key_sync(conn, KEY_RELEASE_EVENT, ret);
        thread::sleep(XTEST_RELEASE_SETTLE_DELAY);
        let verified = ensure_keys_released(conn, &[ret]);
        if !up || verified.is_none() {
            return None;
        }
        Some(true)
    })
    .unwrap_or(false)
}

fn fake_key_sync(conn: &RustConnection, kind: u8, keycode: u8) -> bool {
    conn.xtest_fake_input(kind, keycode, CURRENT_TIME, NONE, 0, 0, 0)
        .is_ok()
        && conn.sync().is_ok()
}

/// Queries Xorg's live keymap after synthetic injection and explicitly releases
/// any injected keycode that still appears pressed. Returns `None` only if the
/// X11 connection itself failed.
fn ensure_keys_released(conn: &RustConnection, keycodes: &[u8]) -> Option<bool> {
    for attempt in 0..=XTEST_UNSTICK_RETRIES {
        let reply = conn.query_keymap().ok()?.reply().ok()?;
        let stuck: Vec<u8> = keycodes
            .iter()
            .copied()
            .filter(|&kc| super::parsers::x11_keymap_contains(&reply.keys, kc))
            .collect();
        if stuck.is_empty() {
            return Some(true);
        }
        if attempt == XTEST_UNSTICK_RETRIES {
            tracing::warn!(
                ?stuck,
                "X11 keycode remained pressed after XTEST release retries"
            );
            return Some(false);
        }
        for kc in stuck {
            if !fake_key_sync(conn, KEY_RELEASE_EVENT, kc) {
                return None;
            }
        }
        thread::sleep(XTEST_UNSTICK_RETRY_DELAY);
    }
    Some(false)
}

fn resolve_modifier_keycodes(conn: &RustConnection) -> Vec<u8> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let max = setup.max_keycode;
    let Some(count) = max.checked_sub(min).and_then(|d| d.checked_add(1)) else {
        return Vec::new();
    };
    let Ok(cookie) = conn.get_keyboard_mapping(min, count) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    let per = usize::from(reply.keysyms_per_keycode);
    let mut codes = Vec::with_capacity(MODIFIER_KEYSYMS.len());
    for keysym in MODIFIER_KEYSYMS {
        if let Some(kc) = super::parsers::find_keycode_in_keysyms(min, per, &reply.keysyms, keysym)
            && !codes.contains(&kc)
        {
            codes.push(kc);
        }
    }
    codes
}

fn find_keycode(conn: &RustConnection, target_keysym: u32) -> Option<u8> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let max = setup.max_keycode;
    let count = max.checked_sub(min)?.checked_add(1)?;
    let reply = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
    let per = usize::from(reply.keysyms_per_keycode);
    super::parsers::find_keycode_in_keysyms(min, per, &reply.keysyms, target_keysym)
}

// ---------------------------------------------------------------------------
// In-process X11 / XWayland clipboard (serves CLIPBOARD selection on a
// blocking `poll(2)` thread — zero polling, zero external tools, zero flash)
// ---------------------------------------------------------------------------

enum ClipboardCommand {
    Read(SyncSender<Option<String>>),
    Write(String, SyncSender<bool>),
    Clear(SyncSender<bool>),
}

struct ClipboardHandle {
    sender: Mutex<SyncSender<ClipboardCommand>>,
    wake_fd: OwnedFd,
}

impl ClipboardHandle {
    fn wake(&self) {
        let one: u64 = 1;
        // SAFETY: Writes an 8-byte increment to a valid eventfd.
        unsafe {
            let _ = libc::write(
                self.wake_fd.as_raw_fd(),
                (&raw const one).cast(),
                size_of::<u64>(),
            );
        }
    }
}

static CLIPBOARD: LazyLock<Mutex<Option<Arc<ClipboardHandle>>>> =
    LazyLock::new(|| Mutex::new(None));

fn clipboard_handle() -> Option<Arc<ClipboardHandle>> {
    if !has_display() {
        return None;
    }
    let mut guard = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = guard.as_ref() {
        return Some(Arc::clone(handle));
    }
    let handle = Arc::new(start_clipboard_worker()?);
    *guard = Some(Arc::clone(&handle));
    Some(handle)
}

fn invalidate_clipboard_handle(stale: &Arc<ClipboardHandle>) {
    let mut guard = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if guard
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, stale))
    {
        *guard = None;
    }
}

pub fn read_clipboard() -> Option<String> {
    let handle = clipboard_handle()?;
    let (tx, rx) = sync_channel(1);
    match handle
        .sender
        .lock()
        .ok()?
        .try_send(ClipboardCommand::Read(tx))
    {
        Ok(()) => {}
        Err(TrySendError::Disconnected(_)) => {
            invalidate_clipboard_handle(&handle);
            return None;
        }
        Err(TrySendError::Full(_)) => return None,
    }
    handle.wake();
    match rx.recv_timeout(IPC_TIMEOUT) {
        Ok(value) => value,
        Err(RecvTimeoutError::Disconnected) => {
            invalidate_clipboard_handle(&handle);
            None
        }
        Err(RecvTimeoutError::Timeout) => None,
    }
}

pub fn write_clipboard(text: &str) -> bool {
    let Some(handle) = clipboard_handle() else {
        return false;
    };
    let (tx, rx) = sync_channel(1);
    let send_res = handle
        .sender
        .lock()
        .ok()
        .map(|s| s.try_send(ClipboardCommand::Write(text.to_owned(), tx)));
    match send_res {
        Some(Ok(())) => {}
        Some(Err(TrySendError::Disconnected(_))) => {
            invalidate_clipboard_handle(&handle);
            return false;
        }
        _ => return false,
    }
    handle.wake();
    match rx.recv_timeout(IPC_TIMEOUT) {
        Ok(ok) => ok,
        Err(RecvTimeoutError::Disconnected) => {
            invalidate_clipboard_handle(&handle);
            false
        }
        Err(RecvTimeoutError::Timeout) => false,
    }
}

pub fn clear_clipboard() -> bool {
    let Some(handle) = clipboard_handle() else {
        return false;
    };
    let (tx, rx) = sync_channel(1);
    let send_res = handle
        .sender
        .lock()
        .ok()
        .map(|s| s.try_send(ClipboardCommand::Clear(tx)));
    match send_res {
        Some(Ok(())) => {}
        Some(Err(TrySendError::Disconnected(_))) => {
            invalidate_clipboard_handle(&handle);
            return false;
        }
        _ => return false,
    }
    handle.wake();
    match rx.recv_timeout(IPC_TIMEOUT) {
        Ok(ok) => ok,
        Err(RecvTimeoutError::Disconnected) => {
            invalidate_clipboard_handle(&handle);
            false
        }
        Err(RecvTimeoutError::Timeout) => false,
    }
}

struct ClipboardAtoms {
    clipboard: Atom,
    targets: Atom,
    utf8_string: Atom,
    text_plain_utf8: Atom,
    text: Atom,
    string: Atom,
    property: Atom,
    incr: Atom,
}

fn start_clipboard_worker() -> Option<ClipboardHandle> {
    // SAFETY: Creates a non-blocking close-on-exec eventfd.
    let wake_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if wake_raw < 0 {
        return None;
    }
    // SAFETY: `wake_raw` is a valid fresh file descriptor.
    let wake_fd = unsafe { OwnedFd::from_raw_fd(wake_raw) };
    let worker_wake = wake_fd.try_clone().ok()?;

    let (cmd_tx, cmd_rx) = sync_channel::<ClipboardCommand>(16);
    let (ready_tx, ready_rx) = sync_channel::<bool>(1);

    let spawned = thread::Builder::new()
        .name("endu-x11-clipboard".into())
        .spawn(move || run_clipboard_loop(cmd_rx, worker_wake, ready_tx));
    if spawned.is_err() {
        return None;
    }
    let handle = ClipboardHandle {
        sender: Mutex::new(cmd_tx),
        wake_fd,
    };
    if ready_rx.recv_timeout(IPC_TIMEOUT).ok() != Some(true) {
        // Drop `cmd_tx` and wake `wake_fd` so `run_clipboard_loop` exits
        // immediately instead of leaking an idle worker thread.
        handle.wake();
        return None;
    }
    Some(handle)
}

fn run_clipboard_loop(
    cmd_rx: Receiver<ClipboardCommand>,
    wake_fd: OwnedFd,
    ready_tx: SyncSender<bool>,
) {
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        let _ = ready_tx.send(false);
        return;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        let _ = ready_tx.send(false);
        return;
    };
    let root = screen.root;
    let Ok(window) = conn.generate_id() else {
        let _ = ready_tx.send(false);
        return;
    };
    if conn
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .is_err()
        || conn.flush().is_err()
    {
        let _ = ready_tx.send(false);
        return;
    }
    let Some(atoms) = resolve_clipboard_atoms(&conn) else {
        let _ = ready_tx.send(false);
        return;
    };
    let _ = ready_tx.send(true);

    let mut owned_text: Option<String> = None;
    let x11_fd = conn.stream().as_raw_fd();
    let wake_raw = wake_fd.as_raw_fd();

    'outer: loop {
        loop {
            match conn.poll_for_event() {
                Ok(Some(event)) => {
                    handle_selection_event(&conn, window, &atoms, &mut owned_text, event)
                }
                Ok(None) => break,
                Err(_) => break 'outer,
            }
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ClipboardCommand::Read(reply) => {
                    let text = if let Some(owned) = &owned_text {
                        Some(owned.clone())
                    } else {
                        read_selection_text(&conn, window, &atoms, &mut owned_text)
                    };
                    let _ = reply.send(text);
                }
                ClipboardCommand::Write(text, reply) => {
                    owned_text = Some(text);
                    let ok = conn
                        .set_selection_owner(window, atoms.clipboard, CURRENT_TIME)
                        .is_ok()
                        && conn.flush().is_ok()
                        && conn
                            .get_selection_owner(atoms.clipboard)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .is_some_and(|r| r.owner == window);
                    if !ok {
                        owned_text = None;
                    }
                    let _ = reply.send(ok);
                }
                ClipboardCommand::Clear(reply) => {
                    owned_text = None;
                    let ok = conn
                        .set_selection_owner(NONE, atoms.clipboard, CURRENT_TIME)
                        .is_ok()
                        && conn.flush().is_ok();
                    let _ = reply.send(ok);
                }
            }
        }
        // Drain any X11 events buffered in userspace while commands waited for
        // replies (e.g. Mutter's immediate TARGETS request after SetSelectionOwner)
        // before blocking in `poll(2)`.
        loop {
            match conn.poll_for_event() {
                Ok(Some(event)) => {
                    handle_selection_event(&conn, window, &atoms, &mut owned_text, event)
                }
                Ok(None) => break,
                Err(_) => break 'outer,
            }
        }

        let mut pollfds = [
            libc::pollfd {
                fd: x11_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_raw,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: Valid pollfd array; blocks with zero CPU usage until X11 or command arrives.
        let ready = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if (pollfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            break;
        }
        if (pollfds[1].revents & libc::POLLIN) != 0 {
            drain_eventfd(wake_raw);
        }
    }
}

fn resolve_clipboard_atoms(conn: &RustConnection) -> Option<ClipboardAtoms> {
    Some(ClipboardAtoms {
        clipboard: intern_atom(conn, b"CLIPBOARD")?,
        targets: intern_atom(conn, b"TARGETS")?,
        utf8_string: intern_atom(conn, b"UTF8_STRING")?,
        text_plain_utf8: intern_atom(conn, b"text/plain;charset=utf-8")?,
        text: intern_atom(conn, b"TEXT")?,
        string: Atom::from(AtomEnum::STRING),
        property: intern_atom(conn, b"ENDU_CLIPBOARD_DATA")?,
        incr: intern_atom(conn, b"INCR")?,
    })
}

fn handle_selection_event(
    conn: &RustConnection,
    _window: Window,
    atoms: &ClipboardAtoms,
    owned_text: &mut Option<String>,
    event: Event,
) {
    match event {
        Event::SelectionClear(clear) if clear.selection == atoms.clipboard => {
            *owned_text = None;
        }
        Event::SelectionRequest(req) => {
            let mut property = NONE;
            if req.selection == atoms.clipboard
                && let Some(text) = owned_text.as_deref()
            {
                let dest = if req.property == NONE {
                    req.target
                } else {
                    req.property
                };
                if req.target == atoms.targets {
                    let supported = [
                        atoms.targets,
                        atoms.utf8_string,
                        atoms.text_plain_utf8,
                        atoms.text,
                        atoms.string,
                    ];
                    if conn
                        .change_property32(
                            PropMode::REPLACE,
                            req.requestor,
                            dest,
                            AtomEnum::ATOM,
                            &supported,
                        )
                        .is_ok()
                    {
                        property = dest;
                    }
                } else if (req.target == atoms.utf8_string
                    || req.target == atoms.text_plain_utf8
                    || req.target == atoms.text
                    || req.target == atoms.string)
                    && conn
                        .change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            dest,
                            req.target,
                            text.as_bytes(),
                        )
                        .is_ok()
                {
                    property = dest;
                }
            }
            let notify = SelectionNotifyEvent {
                response_type: xproto::SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req.time,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property,
            };
            let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
            let _ = conn.flush();
        }
        _ => {}
    }
}

fn read_selection_text(
    conn: &RustConnection,
    window: Window,
    atoms: &ClipboardAtoms,
    owned_text: &mut Option<String>,
) -> Option<String> {
    // Distinguish a genuinely empty clipboard (owner == NONE) from a non-text
    // or unreadable owner so `restore()` never wipes images or files.
    let owner = conn
        .get_selection_owner(atoms.clipboard)
        .ok()?
        .reply()
        .ok()?
        .owner;
    if owner == NONE {
        return Some(String::new());
    }
    for target in [atoms.utf8_string, atoms.string] {
        let _ = conn.delete_property(window, atoms.property);
        if conn
            .convert_selection(
                window,
                atoms.clipboard,
                target,
                atoms.property,
                CURRENT_TIME,
            )
            .is_err()
            || conn.flush().is_err()
        {
            return None;
        }
        let deadline = Instant::now() + IPC_TIMEOUT;
        let x11_fd = conn.stream().as_raw_fd();
        'wait: loop {
            while let Ok(Some(event)) = conn.poll_for_event() {
                match event {
                    Event::SelectionNotify(notify)
                        if notify.selection == atoms.clipboard && notify.target == target =>
                    {
                        if notify.property == NONE {
                            break 'wait;
                        }
                        let prop = conn
                            .get_property(
                                true,
                                window,
                                notify.property,
                                AtomEnum::ANY,
                                0,
                                MAX_CLIPBOARD_WORDS,
                            )
                            .ok()?
                            .reply()
                            .ok()?;
                        if prop.bytes_after > 0 {
                            return None;
                        }
                        if prop.type_ == atoms.incr {
                            return read_incr_property(
                                conn,
                                window,
                                notify.property,
                                atoms,
                                owned_text,
                                deadline,
                            );
                        }
                        return String::from_utf8(prop.value).ok();
                    }
                    other => handle_selection_event(conn, window, atoms, owned_text, other),
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let timeout_ms = i32::try_from(remaining.as_millis()).unwrap_or(50).min(50);
            let mut pfd = libc::pollfd {
                fd: x11_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: Valid single pollfd bounded by remaining deadline.
            let ready = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
            if ready < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                return None;
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return None;
            }
        }
    }
    None
}

fn read_incr_property(
    conn: &RustConnection,
    window: Window,
    property: Atom,
    atoms: &ClipboardAtoms,
    owned_text: &mut Option<String>,
    deadline: Instant,
) -> Option<String> {
    let mut data = Vec::new();
    let x11_fd = conn.stream().as_raw_fd();
    let max_bytes = (MAX_CLIPBOARD_WORDS as usize) * 4;
    loop {
        while let Ok(Some(event)) = conn.poll_for_event() {
            match event {
                Event::PropertyNotify(prop_ev)
                    if prop_ev.window == window
                        && prop_ev.atom == property
                        && prop_ev.state == xproto::Property::NEW_VALUE =>
                {
                    let chunk = conn
                        .get_property(
                            true,
                            window,
                            property,
                            AtomEnum::ANY,
                            0,
                            MAX_CLIPBOARD_WORDS,
                        )
                        .ok()?
                        .reply()
                        .ok()?;
                    if chunk.bytes_after > 0 {
                        return None;
                    }
                    if chunk.value.is_empty() {
                        return String::from_utf8(data).ok();
                    }
                    if data.len().saturating_add(chunk.value.len()) > max_bytes {
                        return None;
                    }
                    data.extend_from_slice(&chunk.value);
                }
                other => handle_selection_event(conn, window, atoms, owned_text, other),
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let timeout_ms = i32::try_from(remaining.as_millis()).unwrap_or(50).min(50);
        let mut pfd = libc::pollfd {
            fd: x11_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: Valid single pollfd bounded by remaining deadline.
        let ready = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
        if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            return None;
        }
    }
}

// ---------------------------------------------------------------------------
// Global raw input monitor via XInput2 (zero-root on Xorg)
// ---------------------------------------------------------------------------

pub struct XInput2Monitor {
    conn: RustConnection,
    state: KeyState,
    /// XInput2 device IDs belonging to XTEST virtual devices, ignored so
    /// Endu's own synthetic Ctrl+V and Return never feed back as user input.
    xtest_devices: Vec<u16>,
}

impl XInput2Monitor {
    pub fn open() -> Option<Self> {
        if !has_display() {
            return None;
        }
        let (conn, screen_num) = RustConnection::connect(None).ok()?;
        let root = conn.setup().roots.get(screen_num)?.root;
        // Request XI 2.2 (require >= 2.1) so raw events are still delivered
        // while another client holds a keyboard grab (Alt-Tab, menus, etc.).
        let version = conn.xinput_xi_query_version(2, 2).ok()?.reply().ok()?;
        if version.major_version < 2 || (version.major_version == 2 && version.minor_version < 1) {
            return None;
        }
        // Per the XInput2 protocol (`ProcXISelectEvents`), `XI_HierarchyChanged`
        // may ONLY be selected on `XIAllDevices` (0); selecting it on
        // `XIAllMasterDevices` (1) fails with `BadValue` on Xorg.
        let masks = [
            xinput::EventMask {
                deviceid: XI_ALL_MASTER_DEVICES,
                mask: vec![
                    XIEventMask::RAW_KEY_PRESS
                        | XIEventMask::RAW_KEY_RELEASE
                        | XIEventMask::RAW_BUTTON_PRESS,
                ],
            },
            xinput::EventMask {
                deviceid: XI_ALL_DEVICES,
                mask: vec![XIEventMask::HIERARCHY],
            },
        ];
        conn.xinput_xi_select_events(root, &masks)
            .ok()?
            .check()
            .ok()?;
        let xtest_devices = query_xtest_devices(&conn);
        Some(Self {
            conn,
            state: KeyState::default(),
            xtest_devices,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.conn.stream().as_raw_fd()
    }

    /// Drains pending XInput2 raw events and feeds them to `hook`.
    /// Returns `false` if the X11 connection was closed.
    pub fn drain(&mut self, hook: &InputHook) -> bool {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(event)) => self.handle_event(hook, event),
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }

    fn handle_event(&mut self, hook: &InputHook, event: Event) {
        let now = CaptureInstant::now();
        match event {
            Event::XinputRawKeyPress(ev) => {
                if self.xtest_devices.contains(&ev.sourceid) {
                    return;
                }
                if let Some(code) = x11_keycode_to_evdev(ev.detail)
                    && let Some(TranslatedEvent::Input {
                        event: input,
                        repeat,
                    }) = key_events::translate(&mut self.state, key_events::EV_KEY, code, 1)
                {
                    super::input_state::update(self.state.flags(), &self.state.keys);
                    let _ = hook.observe(input, now, repeat);
                }
            }
            Event::XinputRawKeyRelease(ev) => {
                if self.xtest_devices.contains(&ev.sourceid) {
                    return;
                }
                if let Some(code) = x11_keycode_to_evdev(ev.detail)
                    && let Some(TranslatedEvent::Input {
                        event: input,
                        repeat,
                    }) = key_events::translate(&mut self.state, key_events::EV_KEY, code, 0)
                {
                    super::input_state::update(self.state.flags(), &self.state.keys);
                    let _ = hook.observe(input, now, repeat);
                }
            }
            Event::XinputRawButtonPress(ev) => {
                if self.xtest_devices.contains(&ev.sourceid) {
                    return;
                }
                match ev.detail {
                    4..=7 => {
                        let _ = hook.activity.mark_interaction(InputEvent::MouseDown);
                    }
                    1 | 2 | 3 | 8 | 9 => {
                        let _ = hook.observe(InputEvent::MouseDown, now, false);
                    }
                    _ => {}
                }
            }
            Event::XinputHierarchy(_) => {
                self.xtest_devices = query_xtest_devices(&self.conn);
                if !self.state.modifiers.is_empty() || !self.state.keys.is_empty() {
                    self.state.clear();
                    super::input_state::clear();
                    hook.interrupted();
                }
            }
            _ => {}
        }
    }
}

fn query_xtest_devices(conn: &RustConnection) -> Vec<u16> {
    let Ok(cookie) = conn.xinput_xi_query_device(XI_ALL_DEVICES) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    reply
        .infos
        .into_iter()
        .filter(|info| {
            std::str::from_utf8(&info.name)
                .is_ok_and(|name| name.to_ascii_lowercase().contains("xtest"))
        })
        .map(|info| info.deviceid)
        .collect()
}

fn x11_keycode_to_evdev(detail: u32) -> Option<u16> {
    let evdev = detail.checked_sub(8)?;
    u16::try_from(evdev).ok()
}

fn intern_atom(conn: &RustConnection, name: &[u8]) -> Option<Atom> {
    conn.intern_atom(false, name)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
        .filter(|&a| a != NONE)
}

fn drain_eventfd(fd: RawFd) {
    let mut counter: u64 = 0;
    // SAFETY: Reads an 8-byte counter from a valid non-blocking eventfd.
    unsafe {
        let _ = libc::read(fd, (&raw mut counter).cast(), size_of::<u64>());
    }
}
