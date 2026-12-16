//! Detects an updated `endu` binary on disk and supports relaunching into it.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use super::parsers::{parse_cli_version_output, strip_deleted_suffix};
use super::util::{IPC_TIMEOUT, run_output};

const INSTALLED_NAME: &str = "endu";
static LAUNCHED_AUTOSTART: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_launched_autostart(autostart: bool) {
    LAUNCHED_AUTOSTART.store(autostart, Ordering::Release);
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct BinaryStamp {
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
}

fn stat_stamp(path: &Path) -> Option<BinaryStamp> {
    let meta = fs::metadata(path).ok()?;
    Some(BinaryStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    })
}

struct LaunchBinary {
    path: PathBuf,
    initial_stamp: Option<BinaryStamp>,
}

fn launch_binary() -> Option<&'static LaunchBinary> {
    static INFO: OnceLock<Option<LaunchBinary>> = OnceLock::new();
    INFO.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let raw = exe.to_string_lossy();
        let cleaned = strip_deleted_suffix(&raw);
        let was_deleted = cleaned.len() != raw.len();
        let path = PathBuf::from(cleaned);
        let name = path.file_name()?.to_str()?;
        if name != INSTALLED_NAME {
            return None;
        }
        let initial_stamp = (!was_deleted).then(|| stat_stamp(&path)).flatten();
        Some(LaunchBinary {
            path,
            initial_stamp,
        })
    })
    .as_ref()
}

pub fn bundle_path() -> Option<PathBuf> {
    launch_binary().map(|info| info.path.clone())
}

static LAST_CHECK: Mutex<Option<(BinaryStamp, Option<String>)>> = Mutex::new(None);

/// Detects when `install-linux.sh` has replaced `~/.local/bin/endu` with a
/// newer version while this process is running. Uses a single `stat(2)` when
/// unchanged and probes `--version` only after the binary inode/mtime changes.
pub fn pending_update() -> Option<String> {
    let info = launch_binary()?;
    let stamp = stat_stamp(&info.path)?;
    if info.initial_stamp == Some(stamp) {
        return None;
    }
    if let Ok(guard) = LAST_CHECK.lock()
        && let Some((cached_stamp, cached_version)) = guard.as_ref()
        && *cached_stamp == stamp
    {
        return cached_version.clone();
    }
    let path_str = info.path.to_str()?;
    // Only cache a negative result when `--version` actually exited cleanly and
    // parsed a valid version; transient timeouts/errors retry on the next tick.
    let parsed_version = run_output(path_str, &["--version"], None, IPC_TIMEOUT)
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| parse_cli_version_output(&text))?;
    let detected =
        crate::semver::newer(&parsed_version, env!("CARGO_PKG_VERSION")).then_some(parsed_version);
    if let Ok(mut guard) = LAST_CHECK.lock() {
        *guard = Some((stamp, detected.clone()));
    }
    detected
}

pub fn relaunch_and_quit(executable: &Path) -> bool {
    let pid = std::process::id();
    let autostart = LAUNCHED_AUTOSTART.load(Ordering::Acquire);
    // Bounded 30s wait (300 * 0.1s), matching macOS, so a hung/zombie process
    // never leaves the relaunch helper spinning forever.
    let script = if autostart {
        "i=0; while kill -0 \"$1\" 2>/dev/null && [ \"$i\" -lt 300 ]; do sleep 0.1; i=$((i + 1)); done; exec \"$2\" --autostart"
    } else {
        "i=0; while kill -0 \"$1\" 2>/dev/null && [ \"$i\" -lt 300 ]; do sleep 0.1; i=$((i + 1)); done; exec \"$2\""
    };
    match Command::new("sh")
        .args(["-c", script, "endu-relaunch", &pid.to_string()])
        .arg(executable)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(_) => {
            crate::desktop::request_quit();
            true
        }
        Err(error) => {
            tracing::error!(%error, "could not schedule Linux relaunch");
            false
        }
    }
}
