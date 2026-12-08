//! Linux clipboard and paste/type primitives supporting RHEL 9 GNOME Wayland
//! (native `/dev/uinput` + `wl-clipboard`/XWayland fallback), wlroots Wayland
//! (`wtype`/`ydotool`), and X11 (`xclip`/`xsel` + `xdotool`).

use std::path::Path;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, bail, eyre};

use super::util::{IPC_TIMEOUT, is_wayland, run_output, run_success};
use crate::app_settings::{COMMAND_KEY_MASK, CONTROL_KEY_MASK, OPTION_KEY_MASK, SHIFT_KEY_MASK};

static CHANGE_COUNTER: AtomicIsize = AtomicIsize::new(0);

/// How long a post waits for the user to release Shift, Alt, and Super before
/// injecting Ctrl+V or Return so the shortcut is not turned into another chord.
const MODIFIER_RELEASE_DEADLINE: Duration = Duration::from_secs(3);
const MODIFIER_RELEASE_POLL: Duration = Duration::from_millis(10);

/// Preserved clipboard text to restore after pasting.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClipboardSnapshot {
    text: Option<String>,
}

pub struct Clipboard;

impl Clipboard {
    pub fn system() -> Self {
        Self
    }

    pub fn change_count(&self) -> isize {
        CHANGE_COUNTER.load(Ordering::Acquire)
    }

    pub fn capture(&self) -> Result<ClipboardSnapshot> {
        let text = if is_wayland() {
            read_command("wl-paste", &["--no-newline"]).or_else(|| {
                std::env::var_os("DISPLAY").and_then(|_| {
                    read_command("xclip", &["-selection", "clipboard", "-o"])
                        .or_else(|| read_command("xsel", &["--clipboard", "--output"]))
                })
            })
        } else {
            read_command("xclip", &["-selection", "clipboard", "-o"])
                .or_else(|| read_command("xsel", &["--clipboard", "--output"]))
        };
        Ok(ClipboardSnapshot { text })
    }

    pub fn write_text(&self, text: &str) -> Result<()> {
        let bytes = text.as_bytes();
        let ok = if is_wayland() {
            run_success("wl-copy", &[], Some(bytes), IPC_TIMEOUT)
                || (std::env::var_os("DISPLAY").is_some()
                    && (run_success(
                        "xclip",
                        &["-selection", "clipboard", "-in"],
                        Some(bytes),
                        IPC_TIMEOUT,
                    ) || run_success(
                        "xsel",
                        &["--clipboard", "--input"],
                        Some(bytes),
                        IPC_TIMEOUT,
                    )))
        } else {
            run_success(
                "xclip",
                &["-selection", "clipboard", "-in"],
                Some(bytes),
                IPC_TIMEOUT,
            ) || run_success(
                "xsel",
                &["--clipboard", "--input"],
                Some(bytes),
                IPC_TIMEOUT,
            )
        };
        if !ok {
            bail!(
                "could not write to the Linux clipboard (install `wl-clipboard` on Wayland or `xclip`/`xsel` on X11)"
            );
        }
        CHANGE_COUNTER.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn restore(&self, snapshot: &ClipboardSnapshot) -> Result<()> {
        if let Some(text) = &snapshot.text {
            self.write_text(text)?;
        }
        Ok(())
    }
}

fn read_command(program: &str, args: &[&str]) -> Option<String> {
    let output = run_output(program, args, None, IPC_TIMEOUT)?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn verify_foreground(pid: i32) -> Result<()> {
    if pid == super::foreground::WAYLAND_UNIDENTIFIED_PID {
        return Ok(());
    }
    if let Ok(app) = super::foreground::Application::capture()
        && app.pid() != super::foreground::WAYLAND_UNIDENTIFIED_PID
        && app.pid() != pid
    {
        bail!("the active window changed before posting output");
    }
    Ok(())
}

/// Waits for Shift, Alt, Super (and Ctrl unless `control_ok`) to be released,
/// then verifies the destination process is still focused.
fn ready_to_post(pid: i32, control_ok: bool) -> Result<()> {
    let blocked_mask = SHIFT_KEY_MASK
        | OPTION_KEY_MASK
        | COMMAND_KEY_MASK
        | if control_ok { 0 } else { CONTROL_KEY_MASK };
    let started = Instant::now();
    while (super::input_state::hid_flags() & blocked_mask) != 0 {
        if started.elapsed() >= MODIFIER_RELEASE_DEADLINE {
            bail!("modifier keys stayed held; refusing to post output");
        }
        thread::sleep(MODIFIER_RELEASE_POLL);
    }
    verify_foreground(pid)
}

fn send_return_raw() -> bool {
    if is_wayland() {
        super::uinput::send_return()
            || run_success("wtype", &["-k", "Return"], None, IPC_TIMEOUT)
            || run_success("ydotool", &["key", "28:1", "28:0"], None, IPC_TIMEOUT)
    } else {
        run_success(
            "xdotool",
            &["key", "--clearmodifiers", "Return"],
            None,
            IPC_TIMEOUT,
        ) || super::uinput::send_return()
    }
}

pub fn post_paste(pid: i32) -> Result<()> {
    ready_to_post(pid, true)?;
    let ok = if is_wayland() {
        // Native /dev/uinput works on GNOME/Mutter (RHEL 9) without extra
        // tools; fall back to wtype (wlroots) or ydotool.
        super::uinput::send_ctrl_v()
            || run_success(
                "wtype",
                &["-M", "ctrl", "-k", "v", "-m", "ctrl"],
                None,
                IPC_TIMEOUT,
            )
            || run_success(
                "ydotool",
                &["key", "29:1", "47:1", "47:0", "29:0"],
                None,
                IPC_TIMEOUT,
            )
    } else {
        run_success(
            "xdotool",
            &["key", "--clearmodifiers", "ctrl+v"],
            None,
            IPC_TIMEOUT,
        ) || super::uinput::send_ctrl_v()
    };
    if ok {
        Ok(())
    } else {
        Err(eyre!(
            "could not send Ctrl+V (grant `/dev/uinput` access to the `input` group on Wayland/RHEL 9, or install `xdotool` on X11)"
        ))
    }
}

pub fn post_return(pid: i32) -> Result<()> {
    ready_to_post(pid, false)?;
    if send_return_raw() {
        Ok(())
    } else {
        Err(eyre!("could not send Return"))
    }
}

pub fn type_text(text: &str, pid: i32) -> Result<()> {
    ready_to_post(pid, false)?;
    for line in text.split_inclusive('\n') {
        let (segment, newline) = match line.strip_suffix('\n') {
            Some(segment) => (segment.strip_suffix('\r').unwrap_or(segment), true),
            None => (line, false),
        };
        if !segment.is_empty() {
            let ok = if is_wayland() {
                run_success("wtype", &["--", segment], None, IPC_TIMEOUT)
                    || run_success("ydotool", &["type", "--", segment], None, IPC_TIMEOUT)
            } else {
                run_success(
                    "xdotool",
                    &["type", "--clearmodifiers", "--", segment],
                    None,
                    IPC_TIMEOUT,
                )
            };
            if !ok {
                return Err(eyre!("could not type text into the active Linux window"));
            }
        }
        if newline && !send_return_raw() {
            return Err(eyre!("could not send Return while typing text"));
        }
    }
    Ok(())
}

pub fn types_instead_of_pasting(_install: &Path) -> bool {
    false
}
