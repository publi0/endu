//! Process-wide application services on Linux.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::util::{IPC_TIMEOUT, run_output};

const PREFERENCES_FILE: &str = "ui-preferences.json";
const REDUCE_MOTION_CACHE_TTL: Duration = Duration::from_secs(10);
static REDUCE_MOTION_CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

/// Linux has no macOS Dock.
pub const HAS_DOCK: bool = false;

pub fn on_main_thread() -> bool {
    std::thread::current().name() == Some("main")
}

pub fn attach_parent_console() {}

pub fn complete_startup_notification() {
    super::x11::complete_startup_notification();
}

pub fn set_dock_icon_visible(_visible: bool) {}

pub fn hide_application() {}

pub fn show_about_panel() {}

/// Checks GNOME's `enable-animations` setting with a bounded timeout and short
/// cache; falls back to `false`.
pub fn reduce_motion() -> bool {
    if let Ok(guard) = REDUCE_MOTION_CACHE.lock()
        && let Some((captured_at, reduced)) = *guard
        && captured_at.elapsed() < REDUCE_MOTION_CACHE_TTL
    {
        return reduced;
    }
    let reduced = run_output(
        "gsettings",
        &["get", "org.gnome.desktop.interface", "enable-animations"],
        None,
        IPC_TIMEOUT,
    )
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .is_some_and(|value| value.trim() == "false");
    if let Ok(mut guard) = REDUCE_MOTION_CACHE.lock() {
        *guard = Some((Instant::now(), reduced));
    }
    reduced
}

fn preferences_path() -> Option<PathBuf> {
    Some(crate::app_paths::support_dir().ok()?.join(PREFERENCES_FILE))
}

static PREFERENCES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| {
    let loaded = preferences_path()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|raw| serde_json::from_str::<HashMap<String, String>>(&raw).ok())
        .unwrap_or_default();
    Mutex::new(loaded)
});

pub fn preference(key: &str) -> Option<String> {
    PREFERENCES.lock().ok()?.get(key).cloned()
}

pub fn set_preference(key: &str, value: &str) {
    let snapshot = {
        let Ok(mut map) = PREFERENCES.lock() else {
            return;
        };
        map.insert(key.to_owned(), value.to_owned());
        map.clone()
    };
    if cfg!(test) {
        return;
    }
    if let Some(path) = preferences_path()
        && let Ok(bytes) = serde_json::to_vec_pretty(&snapshot)
        && let Err(error) = crate::app_paths::write_private_file_atomic(&path, &bytes)
    {
        tracing::warn!(%error, "could not persist Linux UI preferences");
    }
}

/// Raises the transcription worker's scheduling priority slightly when allowed.
pub fn prioritize_current_thread() {
    // SAFETY: `setpriority(PRIO_PROCESS, 0, -5)` only adjusts the calling
    // thread's niceness and fails harmlessly with EACCES when unprivileged.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -5);
    }
}

/// Plays a short system alert sound asynchronously if `canberra-gtk-play` is
/// installed.
pub fn play_alert(_sound: &str, volume: f32) {
    if volume <= 0.0 || cfg!(test) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("endu-alert".into())
        .spawn(|| {
            let _ = Command::new("canberra-gtk-play")
                .args(["-i", "bell"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
}
