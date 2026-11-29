//! Process-wide application services on Windows.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW, SPI_GETCLIENTAREAANIMATION,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{BOOL, HSTRING};

use super::util;

/// Where Endu keeps the small window-state preferences macOS stores in
/// user defaults. Settings and data stay in their files.
const PREFERENCES_KEY: &str = r"Software\Endu\Preferences";

/// Rust names the thread that runs `main` "main"; GPUI runs its event loop
/// there.
pub fn on_main_thread() -> bool {
    std::thread::current().name() == Some("main")
}

/// Windows' "Animation effects" switch, off meaning reduce motion.
pub fn reduce_motion() -> bool {
    let mut enabled = BOOL::from(true);
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    read.is_ok() && !enabled.as_bool()
}

pub fn preference(key: &str) -> Option<String> {
    util::user_string(PREFERENCES_KEY, key)
}

pub fn set_preference(key: &str, value: &str) {
    if let Err(error) = util::set_user_string(PREFERENCES_KEY, key, value) {
        tracing::warn!(key, ?error, "could not save a preference");
    }
}

/// Windows has no Dock; the taskbar shows Endu while its window is open.
pub fn set_dock_icon_visible(_visible: bool) {}

/// The transcription worker gets ahead of background work, as macOS's
/// user-initiated quality of service does.
pub fn prioritize_current_thread() {
    // SAFETY: Changes only the calling thread's priority.
    if let Err(error) =
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
    {
        tracing::debug!(%error, "could not raise the worker's thread priority");
    }
}

/// Windows apps hide by closing their windows, which the window already does.
pub fn hide_application() {}

pub fn show_about_panel() {
    static OPEN: AtomicBool = AtomicBool::new(false);
    if OPEN.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("endu-about".into())
        .spawn(|| {
            let text = format!(
                "Endu {}\n\nDictation through your speech providers.",
                env!("CARGO_PKG_VERSION")
            );
            // SAFETY: Valid strings; runs on a dedicated thread so the GPUI
            // main loop stays responsive while the dialog is open.
            unsafe {
                MessageBoxW(
                    Some(HWND::default()),
                    &HSTRING::from(text),
                    &HSTRING::from("About Endu"),
                    MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
                );
            }
            OPEN.store(false, Ordering::Release);
        });
}

/// A GUI-subsystem program has no console; when started from a terminal,
/// write `--help` and command output there.
pub fn attach_parent_console() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: Fails harmlessly when there is no parent console or one is
    // already attached.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

/// The system's error sound; Windows plays alerts at the system volume.
pub fn play_alert(_sound: &str, volume: f32) {
    use windows::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows::Win32::UI::WindowsAndMessaging::MB_ICONHAND;
    if volume > 0.0 {
        // SAFETY: Queues the sound asynchronously.
        let _ = unsafe { MessageBeep(MB_ICONHAND) };
    }
}

/// Windows has no Dock; its taskbar shows open windows only.
pub const HAS_DOCK: bool = false;
