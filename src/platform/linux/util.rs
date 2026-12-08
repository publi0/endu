//! Small Linux helpers shared across platform modules: Wayland/GNOME
//! detection and bounded subprocess execution so a hung desktop daemon or a
//! forked clipboard holder never stalls a worker.

use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Standard bound for desktop IPC commands (`xprop`, `wpctl`, `pactl`,
/// `playerctl`, `gdbus`, `wl-paste`, `xclip`, etc.).
pub const IPC_TIMEOUT: Duration = Duration::from_millis(1500);

/// Cap on captured stdout from a helper command (prevents runaway allocations
/// if a clipboard holds a large binary image).
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

pub fn is_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .is_some_and(|desktop| desktop.to_ascii_uppercase().contains("GNOME"))
}

/// Runs `program` with `args` and optional `stdin_bytes`, with stdout and
/// stderr redirected to `/dev/null` so forked background holders (such as
/// `xclip -in` or `wl-copy`) never keep a pipe open and hang the caller.
pub fn run_status(
    program: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> bool {
    let mut command = Command::new(program);
    command
        .args(args)
        .env("LC_ALL", "C")
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return false,
    };
    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        let mut payload = bytes.to_vec();
        let _ = std::thread::Builder::new()
            .name("endu-ipc-stdin".into())
            .spawn(move || {
                let _ = stdin.write_all(&payload);
                for byte in &mut payload {
                    // SAFETY: Volatile zeroing keeps secrets from lingering on the heap.
                    unsafe { std::ptr::write_volatile(byte, 0) };
                }
            });
    }

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::debug!(program, "Linux helper command timed out");
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Runs `program` with `args`, draining stdout concurrently on a helper thread
/// so outputs larger than the 64 KiB pipe buffer never deadlock, and killing
/// the child if it does not exit within `timeout`.
pub fn run_output(
    program: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Option<Output> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env("LC_ALL", "C")
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = command.spawn().ok()?;
    let stdout_pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe
            .take(MAX_OUTPUT_BYTES as u64)
            .read_to_end(&mut buf);
        buf
    });

    if let Some(bytes) = stdin_bytes
        && let Some(mut stdin) = child.stdin.take()
    {
        let mut payload = bytes.to_vec();
        let _ = std::thread::Builder::new()
            .name("endu-ipc-stdin".into())
            .spawn(move || {
                let _ = stdin.write_all(&payload);
                for byte in &mut payload {
                    // SAFETY: Volatile zeroing keeps secrets from lingering on the heap.
                    unsafe { std::ptr::write_volatile(byte, 0) };
                }
            });
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::debug!(program, "Linux helper command timed out");
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };

    let stdout = reader.join().unwrap_or_default();
    Some(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

/// Alias for `run_status` when the caller only needs exit success.
pub fn run_success(
    program: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> bool {
    run_status(program, args, stdin_bytes, timeout)
}
