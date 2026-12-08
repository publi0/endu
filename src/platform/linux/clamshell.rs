//! Laptop lid detection on Linux via `/proc/acpi/button/lid/*/state` and
//! blocking `acpi_listen` notifications (zero polling when idle).

use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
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

/// Subscribes once per process to ACPI lid events when `acpi_listen` is
/// available. Blocks on stdout; never polls.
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
            let Ok(mut child) = Command::new("acpi_listen")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };
            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                return;
            };
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if !line.to_ascii_lowercase().contains("button/lid") {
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
