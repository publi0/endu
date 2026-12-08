//! Windows output primitives: the clipboard (snapshot, write, restore) and
//! Ctrl+V, Return and typed text sent to the foreground process. The
//! orchestration lives in the portable `paste` module.
//!
//! Windows has no per-process input: `SendInput` reaches whatever holds the
//! keyboard focus, so each post first checks the destination is still in
//! front, and waits for Shift, Alt and Windows to be released, which would
//! otherwise turn Ctrl+V into another shortcut.

use std::cell::Cell;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, bail, eyre};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_BITMAP, CF_DSPBITMAP, CF_DSPENHMETAFILE, CF_DSPMETAFILEPICT, CF_DSPTEXT, CF_ENHMETAFILE,
    CF_METAFILEPICT, CF_OEMTEXT, CF_OWNERDISPLAY, CF_PALETTE, CF_TEXT, CF_UNICODETEXT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MapVirtualKeyExW, SendInput,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetForegroundWindow, GetWindowThreadProcessId, HWND_MESSAGE,
    WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

use super::keyboard::{self, SYNTHETIC_EVENT_MARKER};
use super::keymap::{VK_CONTROL, VK_LCONTROL, VK_LWIN, VK_MENU, VK_RETURN, VK_RWIN, VK_SHIFT};

/// Caps for the pre-paste clipboard snapshot. Other apps control the
/// clipboard, so neither its shape nor its size is trusted. Office apps
/// commonly place 30–60 formats on the clipboard.
const MAX_CLIPBOARD_FORMATS: usize = 128;
const MAX_FORMAT_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
const CAPTURE_DEADLINE: Duration = Duration::from_millis(400);
/// Another app may hold the clipboard open for a moment.
const OPEN_ATTEMPTS: u32 = 20;
const OPEN_RETRY: Duration = Duration::from_millis(10);
/// How long a post waits for the user to let go of Shift, Alt and Windows.
const MODIFIER_RELEASE_DEADLINE: Duration = Duration::from_secs(3);
const MODIFIER_RELEASE_POLL: Duration = Duration::from_millis(10);

/// Every preservable clipboard format, to put back after the paste.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClipboardSnapshot {
    formats: Vec<(u32, Vec<u8>)>,
}

/// Hidden message-only window that owns the clipboard while Endu writes to it.
/// `EmptyClipboard` after `OpenClipboard(NULL)` leaves the owner unset, which
/// can make `SetClipboardData` fail or confuse clipboard monitors.
struct ClipboardOwner(Cell<HWND>);

impl ClipboardOwner {
    fn window(&self) -> Option<HWND> {
        let existing = self.0.get();
        if !existing.is_invalid() {
            return Some(existing);
        }
        // SAFETY: Creates a hidden message-only window owned by this thread.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("EnduClipboard"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .ok()?;
        self.0.set(window);
        Some(window)
    }
}

impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        let window = self.0.get();
        if !window.is_invalid() {
            // SAFETY: Destroys the window created on this thread.
            let _ = unsafe { DestroyWindow(window) };
        }
    }
}

thread_local! {
    static CLIPBOARD_OWNER: ClipboardOwner = const { ClipboardOwner(Cell::new(HWND(std::ptr::null_mut()))) };
}

/// The open clipboard, closed on drop.
struct OpenedClipboard;

impl OpenedClipboard {
    fn open() -> Result<Self> {
        let owner = CLIPBOARD_OWNER.with(ClipboardOwner::window);
        for attempt in 0..OPEN_ATTEMPTS {
            // SAFETY: Opens the clipboard associated with our hidden owner window.
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Ok(Self);
            }
            if attempt + 1 < OPEN_ATTEMPTS {
                thread::sleep(OPEN_RETRY);
            }
        }
        Err(eyre!("another application is holding the clipboard"))
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        // SAFETY: This guard opened the clipboard.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Formats held as GDI objects or owner-drawn, which cannot be copied as
/// bytes; Windows regenerates the bitmap and palette from the DIB.
fn is_handle_format(format: u32) -> bool {
    let gdi = [
        CF_BITMAP,
        CF_PALETTE,
        CF_METAFILEPICT,
        CF_ENHMETAFILE,
        CF_OWNERDISPLAY,
        CF_DSPBITMAP,
        CF_DSPMETAFILEPICT,
        CF_DSPENHMETAFILE,
        CF_DSPTEXT,
    ];
    gdi.iter().any(|known| u32::from(known.0) == format)
        // Private and GDI-object ranges.
        || (0x0200..=0x03FF).contains(&format)
}

/// Windows synthesizes the 8-bit text formats from Unicode text.
fn is_synthesized_text(format: u32, has_unicode: bool) -> bool {
    has_unicode && (format == u32::from(CF_TEXT.0) || format == u32::from(CF_OEMTEXT.0))
}

fn try_reserve_snapshot_bytes(current: usize, length: usize) -> Option<usize> {
    if length > MAX_FORMAT_BYTES {
        return None;
    }
    let next = current.checked_add(length)?;
    (next <= MAX_SNAPSHOT_BYTES).then_some(next)
}

fn global_bytes(handle: HANDLE) -> Option<Vec<u8>> {
    let global = HGLOBAL(handle.0);
    // SAFETY: Clipboard data handles of byte formats are global memory.
    let size = unsafe { GlobalSize(global) };
    // SAFETY: As above; unlocked below.
    let pointer = unsafe { GlobalLock(global) };
    if pointer.is_null() {
        return (size == 0).then(Vec::new);
    }
    // SAFETY: The locked block holds `size` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), size) }.to_vec();
    // SAFETY: Balances the lock above.
    let _ = unsafe { GlobalUnlock(global) };
    Some(bytes)
}

/// Puts `bytes` on the open clipboard as `format`.
fn put(format: u32, bytes: &[u8]) -> Result<()> {
    // SAFETY: A fresh zeroed movable block; ownership passes to the clipboard
    // on success and is freed here on failure.
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1))?;
        let pointer = GlobalLock(global);
        if pointer.is_null() {
            let _ = GlobalFree(Some(global));
            bail!("could not prepare clipboard data");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(global);
        if let Err(error) = SetClipboardData(format, Some(HANDLE(global.0))) {
            let _ = GlobalFree(Some(global));
            return Err(eyre!("could not write clipboard data: {error}"));
        }
    }
    Ok(())
}

/// Registered formats that keep a transcript out of clipboard history, the
/// cloud clipboard and clipboard monitors: Endu takes it back after the
/// paste.
fn put_private_markers() {
    let exclude = w!("ExcludeClipboardContentFromMonitorProcessing");
    let history = w!("CanIncludeInClipboardHistory");
    let cloud = w!("CanUploadToCloudClipboard");
    // SAFETY: Registering a format name is idempotent.
    let [exclude, history, cloud] =
        [exclude, history, cloud].map(|name| unsafe { RegisterClipboardFormatW(name) });
    for (format, value) in [(history, 0u32), (cloud, 0u32)] {
        if format != 0 {
            let _ = put(format, &value.to_le_bytes());
        }
    }
    if exclude != 0 {
        let _ = put(exclude, &[0]);
    }
}

/// The system clipboard.
pub struct Clipboard;

impl Clipboard {
    pub fn system() -> Self {
        Self
    }

    /// Advances on every write by anyone.
    pub fn change_count(&self) -> isize {
        // SAFETY: A plain read of the clipboard's sequence number.
        unsafe { GetClipboardSequenceNumber() as isize }
    }

    pub fn capture(&self) -> Result<ClipboardSnapshot> {
        let started = Instant::now();
        let deadline = started + CAPTURE_DEADLINE;
        let _open = OpenedClipboard::open()?;
        // SAFETY: The clipboard is open.
        let has_unicode =
            unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)) }.is_ok();
        let mut formats = Vec::new();
        let mut total = 0usize;
        let mut format = 0;
        loop {
            // SAFETY: Enumerates the open clipboard.
            format = unsafe { EnumClipboardFormats(format) };
            if format == 0 {
                break;
            }
            if is_handle_format(format) || is_synthesized_text(format, has_unicode) {
                continue;
            }
            if formats.len() >= MAX_CLIPBOARD_FORMATS {
                tracing::warn!(
                    limit = MAX_CLIPBOARD_FORMATS,
                    "clipboard holds more formats than the preservation cap; keeping the first set"
                );
                break;
            }
            if Instant::now() >= deadline {
                bail!("clipboard snapshot exceeded its deadline");
            }
            // SAFETY: The clipboard is open; the handle stays owned by it.
            let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
                tracing::debug!(format, "skipping unavailable clipboard format");
                continue;
            };
            let Some(bytes) = global_bytes(handle) else {
                continue;
            };
            let Some(next) = try_reserve_snapshot_bytes(total, bytes.len()) else {
                tracing::warn!(
                    format,
                    bytes = bytes.len(),
                    "clipboard format exceeded the preservation cap"
                );
                continue;
            };
            total = next;
            formats.push((format, bytes));
        }
        let capture_ms = started.elapsed().as_millis();
        if capture_ms >= 100 {
            tracing::warn!(capture_ms, "clipboard snapshot was slow");
        }
        Ok(ClipboardSnapshot { formats })
    }

    pub fn write_text(&self, text: &str) -> Result<()> {
        let _open = OpenedClipboard::open()?;
        // SAFETY: The clipboard is open.
        unsafe { EmptyClipboard() }
            .map_err(|error| eyre!("could not clear the clipboard: {error}"))?;
        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: Reinterprets the UTF-16 buffer as its bytes.
        let bytes =
            unsafe { std::slice::from_raw_parts(units.as_ptr().cast::<u8>(), units.len() * 2) };
        put(u32::from(CF_UNICODETEXT.0), bytes)
            .map_err(|_| eyre!("could not write the transcript to the clipboard"))?;
        put_private_markers();
        Ok(())
    }

    pub fn restore(&self, snapshot: &ClipboardSnapshot) -> Result<()> {
        let _open = OpenedClipboard::open()?;
        // SAFETY: The clipboard is open.
        unsafe { EmptyClipboard() }
            .map_err(|error| eyre!("could not clear the clipboard: {error}"))?;
        for (format, bytes) in &snapshot.formats {
            if let Err(error) = put(*format, bytes) {
                tracing::debug!(format, %error, "skipping a clipboard format on restore");
            }
        }
        Ok(())
    }
}

fn key_held(vk: u16) -> bool {
    // SAFETY: Reads the asynchronous key state.
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

/// The foreground process, as `foreground::Application` identifies it.
fn foreground_pid() -> Option<i32> {
    super::foreground::Application::capture().ok()?.pid()
}

/// Waits for Shift, Alt and Windows to come up, and Ctrl unless
/// `control_ok` (the paste chord holds Ctrl anyway), then checks `pid` is
/// still in front.
fn ready_to_post(pid: i32, control_ok: bool) -> Result<()> {
    let started = Instant::now();
    while [VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .chain((!control_ok).then_some(VK_CONTROL))
        .any(key_held)
    {
        if started.elapsed() >= MODIFIER_RELEASE_DEADLINE {
            bail!("a modifier key stayed held, so the paste shortcut was not sent");
        }
        thread::sleep(MODIFIER_RELEASE_POLL);
    }
    if foreground_pid() != Some(pid) {
        bail!("the destination is no longer the foreground application");
    }
    Ok(())
}

/// The scan code of `vk` in the foreground window's layout. Chromium apps
/// derive `KeyboardEvent.code` from it (VS Code's terminal ignores a
/// Ctrl+V without one).
fn foreground_scan_code(vk: u16) -> u16 {
    // SAFETY: Plain queries; a null process-id pointer is allowed.
    unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        MapVirtualKeyExW(
            u32::from(vk),
            MAPVK_VK_TO_VSC,
            Some(GetKeyboardLayout(thread)),
        ) as u16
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

/// Ctrl plus `vk`, leaving a Ctrl the user holds untouched: releasing it
/// would leave Windows thinking it is up while it is held.
fn control_chord(vk: u16, control_held: bool, scan: impl Fn(u16) -> u16) -> Vec<INPUT> {
    let input = |vk, flags| key_input(vk, scan(vk), flags);
    let mut inputs = Vec::with_capacity(4);
    if !control_held {
        inputs.push(input(VK_LCONTROL, KEYBD_EVENT_FLAGS(0)));
    }
    inputs.push(input(vk, KEYBD_EVENT_FLAGS(0)));
    inputs.push(input(vk, KEYEVENTF_KEYUP));
    if !control_held {
        inputs.push(input(VK_LCONTROL, KEYEVENTF_KEYUP));
    }
    inputs
}

fn send(inputs: &[INPUT]) -> Result<()> {
    // SAFETY: A valid array of keyboard inputs.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) } as usize;
    if sent == inputs.len() {
        return Ok(());
    }
    // Release only keys this post pressed that have not already been released.
    let mut still_down: Vec<KEYBDINPUT> = Vec::new();
    for input in &inputs[..sent] {
        // SAFETY: Every input here is a keyboard input.
        let ki = unsafe { input.Anonymous.ki };
        if ki.dwFlags.0 & KEYEVENTF_KEYUP.0 == 0 {
            still_down.push(ki);
        } else if let Some(index) = still_down
            .iter()
            .rposition(|pressed| pressed.wVk == ki.wVk && pressed.wScan == ki.wScan)
        {
            still_down.remove(index);
        }
    }
    let releases: Vec<INPUT> = still_down
        .into_iter()
        .rev()
        .map(|mut release| {
            release.dwFlags |= KEYEVENTF_KEYUP;
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: release },
            }
        })
        .collect();
    if !releases.is_empty() {
        // SAFETY: As above.
        let _ = unsafe { SendInput(&releases, size_of::<INPUT>() as i32) };
    }
    Err(eyre!(
        "Windows rejected the synthetic keys; an elevated window or security software may block them"
    ))
}

/// Ctrl+V into the foreground process, which must still be `pid`.
pub fn can_inject() -> bool {
    true
}

pub fn post_paste(pid: i32) -> Result<()> {
    ready_to_post(pid, true)?;
    let v = keyboard::virtual_key_for('v').unwrap_or(u16::from(b'V'));
    send(&control_chord(
        v,
        key_held(VK_CONTROL),
        foreground_scan_code,
    ))
}

/// Return alone: a held Ctrl would make it Ctrl+Enter, "send" in many apps.
pub fn post_return(pid: i32) -> Result<()> {
    ready_to_post(pid, false)?;
    let scan = foreground_scan_code(VK_RETURN);
    send(&[
        key_input(VK_RETURN, scan, KEYBD_EVENT_FLAGS(0)),
        key_input(VK_RETURN, scan, KEYEVENTF_KEYUP),
    ])
}

/// Types `text` as Unicode key events; line breaks are Return presses.
pub fn type_text(text: &str, pid: i32) -> Result<()> {
    ready_to_post(pid, false)?;
    let return_scan = foreground_scan_code(VK_RETURN);
    let mut inputs = Vec::with_capacity(text.len() * 2);
    for line in text.split_inclusive('\n') {
        let (line, newline) = match line.strip_suffix('\n') {
            Some(line) => (line.strip_suffix('\r').unwrap_or(line), true),
            None => (line, false),
        };
        for unit in line.encode_utf16() {
            inputs.push(key_input(0, unit, KEYEVENTF_UNICODE));
            inputs.push(key_input(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
        }
        if newline {
            inputs.push(key_input(VK_RETURN, return_scan, KEYBD_EVENT_FLAGS(0)));
            inputs.push(key_input(VK_RETURN, return_scan, KEYEVENTF_KEYUP));
        }
    }
    send(&inputs)
}

/// Windows apps read the clipboard reliably; output is always pasted.
pub fn types_instead_of_pasting(_install: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(inputs: &[INPUT]) -> Vec<(u16, bool)> {
        inputs
            .iter()
            .map(|input| {
                // SAFETY: Every input here is a keyboard input.
                let key = unsafe { input.Anonymous.ki };
                (key.wVk.0, key.dwFlags.0 & KEYEVENTF_KEYUP.0 != 0)
            })
            .collect()
    }

    #[test]
    fn paste_chords_leave_a_held_control_alone() {
        let v = u16::from(b'V');
        assert_eq!(
            keys(&control_chord(v, false, |_| 0)),
            [
                (VK_LCONTROL, false),
                (v, false),
                (v, true),
                (VK_LCONTROL, true)
            ]
        );
        assert_eq!(
            keys(&control_chord(v, true, |_| 0)),
            [(v, false), (v, true)]
        );
    }

    #[test]
    fn handle_formats_and_synthesized_text_are_not_preserved() {
        assert!(is_handle_format(u32::from(CF_BITMAP.0)));
        assert!(is_handle_format(0x0250));
        assert!(!is_handle_format(u32::from(CF_UNICODETEXT.0)));
        assert!(!is_handle_format(0xC123));
        assert!(is_synthesized_text(u32::from(CF_TEXT.0), true));
        assert!(!is_synthesized_text(u32::from(CF_TEXT.0), false));
    }

    #[test]
    fn oversized_formats_do_not_poison_the_snapshot_budget() {
        assert_eq!(try_reserve_snapshot_bytes(0, MAX_FORMAT_BYTES + 1), None);
        assert_eq!(try_reserve_snapshot_bytes(0, 128), Some(128));
        assert_eq!(
            try_reserve_snapshot_bytes(MAX_SNAPSHOT_BYTES - 64, 64),
            Some(MAX_SNAPSHOT_BYTES)
        );
    }
}
