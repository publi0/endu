//! Foreground application tracking on Linux (X11 via `xprop`/`xdotool`,
//! Wayland via compositor IPC when available, process identity from `/proc`).

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};

use color_eyre::eyre::{Result, bail};

use super::parsers::{parse_proc_stat_starttime, parse_xprop_pid, parse_xprop_window_id};
use super::util::{IPC_TIMEOUT, is_wayland, run_output};

/// A running application instance identified by its process ID and kernel
/// start time (guarding against PID reuse).
#[derive(Clone, Debug, PartialEq)]
pub struct Application {
    pid: i32,
    started: u64,
    path: Option<PathBuf>,
    name: Option<String>,
}

fn capture_x11_pid() -> Option<i32> {
    if let Some(pid) = super::x11::active_window_pid() {
        return Some(pid);
    }
    if let Some(output) = run_output(
        "xdotool",
        &["getactivewindow", "getwindowpid"],
        None,
        IPC_TIMEOUT,
    ) && output.status.success()
        && let Ok(text) = String::from_utf8(output.stdout)
        && let Ok(pid) = text.trim().parse::<i32>()
        && pid > 0
    {
        return Some(pid);
    }
    let root = run_output("xprop", &["-root", "_NET_ACTIVE_WINDOW"], None, IPC_TIMEOUT)?;
    if !root.status.success() {
        return None;
    }
    let window_id = parse_xprop_window_id(&String::from_utf8_lossy(&root.stdout))?;
    let pid_out = run_output(
        "xprop",
        &["-id", &window_id, "_NET_WM_PID"],
        None,
        IPC_TIMEOUT,
    )?;
    if !pid_out.status.success() {
        return None;
    }
    parse_xprop_pid(&String::from_utf8_lossy(&pid_out.stdout))
}

fn capture_wayland_pid() -> Option<i32> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        && let Some(output) = run_output("hyprctl", &["activewindow", "-j"], None, IPC_TIMEOUT)
        && output.status.success()
        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
        && let Some(pid) = value.get("pid").and_then(|v| v.as_i64())
        && pid > 0
    {
        return i32::try_from(pid).ok();
    }
    if std::env::var_os("SWAYSOCK").is_some()
        && let Some(output) = run_output("swaymsg", &["-t", "get_tree"], None, IPC_TIMEOUT)
        && output.status.success()
        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
        && let Some(pid) = find_focused_sway_pid(&value)
    {
        return Some(pid);
    }
    None
}

fn find_focused_sway_pid(node: &serde_json::Value) -> Option<i32> {
    if node.get("focused").and_then(|v| v.as_bool()) == Some(true)
        && let Some(pid) = node.get("pid").and_then(|v| v.as_i64())
        && pid > 0
    {
        return i32::try_from(pid).ok();
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(|v| v.as_array()) {
            for child in children {
                if let Some(pid) = find_focused_sway_pid(child) {
                    return Some(pid);
                }
            }
        }
    }
    None
}

fn read_proc_info(pid: i32) -> (u64, Option<PathBuf>, Option<String>) {
    let started = fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| parse_proc_stat_starttime(&stat))
        .unwrap_or(0);
    let path = fs::read_link(format!("/proc/{pid}/exe")).ok();
    let name = fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            path.as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
        });
    (started, path, name)
}

/// Sentinel PID used on Wayland compositors (such as GNOME/Mutter on RHEL 9)
/// that intentionally do not expose the active native Wayland client's PID.
pub(crate) const WAYLAND_UNIDENTIFIED_PID: i32 = 0;

impl Application {
    pub fn capture() -> Result<Self> {
        let pid = if is_wayland() {
            capture_wayland_pid().or_else(capture_x11_pid)
        } else {
            capture_x11_pid()
        };
        let Some(pid) = pid else {
            if is_wayland() {
                return Ok(Self {
                    pid: WAYLAND_UNIDENTIFIED_PID,
                    started: 0,
                    path: None,
                    name: None,
                });
            }
            bail!("could not determine the active Linux window");
        };
        let (started, path, name) = read_proc_info(pid);
        Ok(Self {
            pid,
            started,
            path,
            name,
        })
    }

    pub(crate) fn pid(&self) -> i32 {
        self.pid
    }

    pub fn current_process_id(&self) -> Option<i32> {
        // An unidentified Wayland destination can never be verified as the
        // same application: two unknowns are not a match. Returning None
        // defers output (and enables the copy fallback) instead of verifying
        // PID 0 and then hard-failing in the platform paste.
        if self.pid == WAYLAND_UNIDENTIFIED_PID {
            return None;
        }
        let current = Self::capture().ok()?;
        (current.pid == self.pid && current.started == self.started).then_some(self.pid)
    }

    pub fn bundle_path(&self) -> Option<PathBuf> {
        self.path.as_ref()?.parent().map(PathBuf::from)
    }

    pub fn name(&self) -> Option<String> {
        self.name.clone()
    }
}

/// Watches active window changes via blocking event streams (Sway
/// `swaymsg -t subscribe` on Wayland, or `xprop -root -spy` on X11; zero
/// polling).
pub struct ActivationObserver {
    child: Option<Child>,
    worker: Option<JoinHandle<()>>,
}

fn spawn_watcher() -> Option<(Child, &'static str)> {
    if is_wayland()
        && std::env::var_os("SWAYSOCK").is_some()
        && let Ok(child) = Command::new("swaymsg")
            .args(["-m", "-t", "subscribe", r#"["window"]"#])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
    {
        return Some((child, "\"change\":\"focus\""));
    }
    let child = Command::new("xprop")
        .args(["-root", "-spy", "_NET_ACTIVE_WINDOW"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    Some((child, "_NET_ACTIVE_WINDOW"))
}

impl ActivationObserver {
    pub fn start(callback: impl Fn() + Send + 'static) -> Self {
        let Some((mut child, needle)) = spawn_watcher() else {
            return Self {
                child: None,
                worker: None,
            };
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Self {
                child: None,
                worker: None,
            };
        };
        let worker = thread::Builder::new()
            .name("endu-linux-foreground".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.contains(needle) {
                        callback();
                    }
                }
            })
            .ok();
        Self {
            child: Some(child),
            worker,
        }
    }
}

impl Drop for ActivationObserver {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unidentified_wayland_destination_never_verifies_as_itself() {
        let target = Application {
            pid: WAYLAND_UNIDENTIFIED_PID,
            started: 0,
            path: None,
            name: None,
        };
        assert_eq!(target.current_process_id(), None);
    }
}
