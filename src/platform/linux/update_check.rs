//! Detects an updated `endu` binary on disk and supports relaunching into it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const INSTALLED_NAME: &str = "endu";

pub fn bundle_path() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let name = exe.file_name()?.to_str()?;
        (name == INSTALLED_NAME).then_some(exe)
    })
    .clone()
}

pub fn pending_update() -> Option<String> {
    None
}

pub fn relaunch_and_quit(executable: &Path) -> bool {
    let pid = std::process::id();
    let script = "while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; exec \"$2\"";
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
