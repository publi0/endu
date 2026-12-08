//! Laptop lid detection on Linux via `/proc/acpi/button/lid/*/state` and
//! blocking `systemd-logind` D-Bus `PropertiesChanged` notifications via
//! `gdbus monitor` (works out of the box on RHEL 9 Workstation without
//! `acpid`; falls back to `acpi_listen`).

use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use super::parsers::parse_lid_closed;
use crate::clamshell::notify_change;

static CLOSED: AtomicBool = AtomicBool::new(false);

fn query_lid_closed() -> Option<bool> {
    let entries = fs::read_dir("/proc/acpi/button/lid").ok()?;
    for entry in entries.flatten() {
        let state_path = entry.path().join("state");
        if let Ok(content) = fs::read_to_string(state_path)
            && let Some(closed) = parse_lid_closed(&content)
        {
            return Some(closed);
        }
    }
    None
}

/// Whether a laptop lid is currently closed.
pub fn closed() -> bool {
    if let Some(state) = query_lid_closed() {
        CLOSED.store(state, Ordering::Release);
        return state;
    }
    CLOSED.load(Ordering::Acquire)
}

fn spawn_lid_monitor() -> Option<(Child, &'static str)> {
    if let Ok(child) = Command::new("gdbus")
        .args([
            "monitor",
            "--system",
            "--dest",
            "org.freedesktop.login1",
            "--object-path",
            "/org/freedesktop/login1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        return Some((child, "LidClosed"));
    }
    let child = Command::new("acpi_listen")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    Some((child, "button/lid"))
}

/// Subscribes once per process to `systemd-logind` (or `acpi_listen`) lid
/// events. Blocks on stdout; never polls.
pub fn watch() {
    static WATCHING: OnceLock<()> = OnceLock::new();
    if WATCHING.set(()).is_err() {
        return;
    }
    if let Some(state) = query_lid_closed() {
        CLOSED.store(state, Ordering::Release);
    }
    let _ = std::thread::Builder::new()
        .name("endu-lid-watch".into())
        .spawn(|| {
            let Some((mut child, needle)) = spawn_lid_monitor() else {
                return;
            };
            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                return;
            };
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if !line
                    .to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase())
                {
                    continue;
                }
                if let Some(state) = query_lid_closed()
                    && CLOSED.swap(state, Ordering::AcqRel) != state
                {
                    notify_change();
                }
            }
            let _ = child.wait();
        });
}
