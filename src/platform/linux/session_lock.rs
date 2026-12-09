//! Workstation lock tracking via `systemd-logind`: initial `LockedHint`
//! read for this session plus blocking `gdbus monitor` change notifications
//! (same pattern as the lid watcher). While locked, the shared input hook
//! treats global evdev/XInput events as gated so a walk-up press at a
//! locked workstation cannot start microphone capture.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

use super::parsers::parse_locked_hint;
use super::util::{IPC_TIMEOUT, run_output};
use crate::suppression::hook::InputControls;

const LOGIN1: &str = "org.freedesktop.login1";
const SESSION_INTERFACE: &str = "org.freedesktop.login1.Session";

fn session_object_path() -> Option<String> {
    let pid = std::process::id().to_string();
    let output = run_output(
        "gdbus",
        &[
            "call",
            "--system",
            "--dest",
            LOGIN1,
            "--object-path",
            "/org/freedesktop/login1",
            "--method",
            "org.freedesktop.login1.Manager.GetSessionByPID",
            &pid,
        ],
        None,
        IPC_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    super::parsers::parse_object_path(&String::from_utf8_lossy(&output.stdout))
}

fn query_locked(session_path: &str) -> Option<bool> {
    let output = run_output(
        "gdbus",
        &[
            "call",
            "--system",
            "--dest",
            LOGIN1,
            "--object-path",
            session_path,
            "--method",
            "org.freedesktop.DBus.Properties.Get",
            SESSION_INTERFACE,
            "LockedHint",
        ],
        None,
        IPC_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    parse_locked_hint(&String::from_utf8_lossy(&output.stdout))
}

fn spawn_lock_monitor(session_path: &str) -> Option<Child> {
    let mut gdbus = Command::new("gdbus");
    gdbus
        .args([
            "monitor",
            "--system",
            "--dest",
            LOGIN1,
            "--object-path",
            session_path,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGTERM)` is async-signal-safe and
    // ensures the monitor exits if Endu dies unexpectedly.
    unsafe {
        gdbus.pre_exec(|| {
            let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    gdbus.spawn().ok()
}

/// Tracks this logind session's lock state on a blocking watcher thread
/// for the lifetime of the input monitor. Best-effort: when logind or
/// `gdbus` is unavailable the gate simply never engages.
pub fn watch(controls: InputControls) {
    let _ = std::thread::Builder::new()
        .name("endu-session-lock".into())
        .spawn(move || {
            let Some(session_path) = session_object_path() else {
                return;
            };
            if let Some(locked) = query_locked(&session_path) {
                controls.set_session_locked(locked);
            }
            let Some(mut child) = spawn_lock_monitor(&session_path) else {
                return;
            };
            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                return;
            };
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.contains("LockedHint")
                    && let Some(locked) = query_locked(&session_path)
                {
                    controls.set_session_locked(locked);
                }
            }
            let _ = child.wait();
            // Monitor gone (logind restart/session end): fail open to the
            // pre-gate behavior rather than locking dictation out forever.
            controls.set_session_locked(false);
        });
}
