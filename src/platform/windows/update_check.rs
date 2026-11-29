//! Detects a newer `Endu.exe` installed over the running one and relaunches
//! into it, as the macOS side does for the bundle Homebrew replaces.
//!
//! `scripts/install-windows.ps1` renames the running executable aside
//! (Windows allows that, not overwriting it) and puts the new one in its
//! place. Comparing the on-disk file version with the compiled version lets
//! the window offer "Restart to update". A detached helper waits for this
//! process to exit, removes the renamed executable and starts the new one,
//! so it never meets the old instance's lock.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::core::{PCWSTR, w};

use super::util::wide;

/// The installed executable's name; development builds are `voice-control.exe`.
const INSTALLED_NAME: &str = "Endu.exe";
/// Where the installer moves the executable it replaced.
const REPLACED_SUFFIX: &str = ".old";

/// The installed executable when running from an install, or `None` for
/// development builds (cargo run, tests). Read once: after the installer
/// renames the running file, the path names the new one.
pub fn bundle_path() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| installed_from(&std::env::current_exe().ok()?))
        .clone()
}

fn installed_from(executable: &Path) -> Option<PathBuf> {
    executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(INSTALLED_NAME))
        .then(|| executable.to_path_buf())
}

/// The on-disk executable's version, if it is newer than the running one.
pub fn pending_update() -> Option<String> {
    let version = file_version(&bundle_path()?)?;
    crate::semver::newer(&version, env!("CARGO_PKG_VERSION")).then_some(version)
}

/// `major.minor.patch` from the executable's version resource.
fn file_version(path: &Path) -> Option<String> {
    let name = wide(&path.to_string_lossy());
    // SAFETY: The buffer is sized by the first call and outlives the
    // pointer VerQueryValueW returns into it.
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(name.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(name.as_ptr()), None, size, data.as_mut_ptr().cast()).ok()?;
        let mut info = std::ptr::null_mut();
        let mut length = 0u32;
        if !VerQueryValueW(data.as_ptr().cast(), w!("\\"), &mut info, &mut length).as_bool()
            || info.is_null()
            || (length as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let info = std::ptr::read_unaligned(info.cast::<VS_FIXEDFILEINFO>());
        Some(format!(
            "{}.{}.{}",
            info.dwProductVersionMS >> 16,
            info.dwProductVersionMS & 0xFFFF,
            info.dwProductVersionLS >> 16
        ))
    }
}

/// Seconds the helper waits for this process to exit before starting anyway.
const RELAUNCH_WAIT_SECONDS: u32 = 30;

fn powershell_path() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|root| root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

/// A hidden, detached PowerShell that waits for `pid` to exit, removes the
/// replaced executable and starts `executable`. Values travel in the
/// environment, never interpolated into the script.
fn relaunch_command(pid: u32, executable: &Path) -> std::process::Command {
    // Do not combine DETACHED_PROCESS with CREATE_NO_WINDOW: Microsoft
    // documents them as mutually exclusive (DETACHED_PROCESS ignores
    // CREATE_NO_WINDOW).
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = format!(
        "Wait-Process -Id ([int]$env:ENDU_RELAUNCH_PID) -Timeout {RELAUNCH_WAIT_SECONDS} -ErrorAction SilentlyContinue; \
         $old = $env:ENDU_RELAUNCH_EXE + '{REPLACED_SUFFIX}'; \
         for ($i = 0; $i -lt 10 -and (Test-Path -LiteralPath $old); $i++) {{ \
           Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue; \
           if (Test-Path -LiteralPath $old) {{ Start-Sleep -Milliseconds 150 }} \
         }}; \
         Start-Process -FilePath $env:ENDU_RELAUNCH_EXE"
    );
    let mut command = std::process::Command::new(powershell_path());
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .env("ENDU_RELAUNCH_PID", pid.to_string())
        .env("ENDU_RELAUNCH_EXE", executable)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // Quitting Endu must not take the helper with it.
        .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    command
}

/// Starts the installed executable once this process has exited, then
/// quits. Returns `false` when the helper could not start.
pub fn relaunch_and_quit(executable: &Path) -> bool {
    match relaunch_command(std::process::id(), executable).spawn() {
        Ok(child) => {
            tracing::info!(helper = child.id(), "relaunch scheduled after exit");
            crate::desktop::request_quit();
            true
        }
        Err(error) => {
            tracing::error!(%error, "could not schedule the relaunch");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_installed_executable_counts() {
        let installed = Path::new(r"C:\Users\me\AppData\Local\Programs\Endu\Endu.exe");
        assert_eq!(installed_from(installed).as_deref(), Some(installed));
        assert!(installed_from(Path::new(r"C:\Programs\Endu\endu.EXE")).is_some());
        assert_eq!(
            installed_from(Path::new(r"C:\src\endu\target\debug\voice-control.exe")),
            None
        );
        assert!(bundle_path().is_none(), "tests are not an install");
        assert!(pending_update().is_none());
    }
}
