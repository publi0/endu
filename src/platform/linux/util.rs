//! Small Linux helpers shared across platform modules: Wayland detection and
//! bounded subprocess execution so a hung desktop daemon never stalls a worker.

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Standard bound for desktop IPC commands (`xprop`, `wpctl`, `pactl`,
/// `playerctl`, `gdbus`, `wl-paste`, `xclip`, etc.).
pub const IPC_TIMEOUT: Duration = Duration::from_millis(1500);

pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Runs `program` with `args` and optional `stdin_bytes`, killing the child if
/// it does not exit within `timeout`.
pub fn run_output(
    program: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Option<Output> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = command.spawn().ok()?;
    if let Some(bytes) = stdin_bytes {
        if let Some(mut stdin) = child.stdin.take()
            && stdin.write_all(bytes).is_err()
        {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::debug!(program, "Linux helper command timed out");
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Runs `program` with `args`, returning whether it exited with status 0
/// within `timeout`.
pub fn run_success(
    program: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> bool {
    run_output(program, args, stdin_bytes, timeout).is_some_and(|out| out.status.success())
}
