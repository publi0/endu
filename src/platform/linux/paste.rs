//! Linux clipboard and paste/type primitives supporting both Wayland
//! (`wl-copy`/`wl-paste` + `wtype`/`ydotool`) and X11 (`xclip`/`xsel` +
//! `xdotool`).

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicIsize, Ordering};

use color_eyre::eyre::{Result, bail, eyre};

static CHANGE_COUNTER: AtomicIsize = AtomicIsize::new(0);

fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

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
            read_command("wl-paste", &["--no-newline"])
        } else {
            read_command("xclip", &["-selection", "clipboard", "-o"])
                .or_else(|| read_command("xsel", &["--clipboard", "--output"]))
        };
        Ok(ClipboardSnapshot { text })
    }

    pub fn write_text(&self, text: &str) -> Result<()> {
        let ok = if is_wayland() {
            write_command("wl-copy", &[], text)
        } else {
            write_command("xclip", &["-selection", "clipboard", "-in"], text)
                || write_command("xsel", &["--clipboard", "--input"], text)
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
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn write_command(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(text.as_bytes()).is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    child.wait().is_ok_and(|status| status.success())
}

fn verify_foreground(pid: i32) -> Result<()> {
    if let Ok(app) = super::foreground::Application::capture()
        && app.pid() != pid
    {
        bail!("the active window changed before posting output");
    }
    Ok(())
}

fn run_ok(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn post_paste(pid: i32) -> Result<()> {
    verify_foreground(pid)?;
    let ok = if is_wayland() {
        // Ctrl+V via wtype or ydotool (evdev 29=LCtrl, 47=V).
        run_ok("wtype", &["-M", "ctrl", "-k", "v", "-m", "ctrl"])
            || run_ok("ydotool", &["key", "29:1", "47:1", "47:0", "29:0"])
    } else {
        run_ok("xdotool", &["key", "--clearmodifiers", "ctrl+v"])
    };
    if ok {
        Ok(())
    } else {
        Err(eyre!(
            "could not send Ctrl+V (install `wtype` or `ydotool` on Wayland, or `xdotool` on X11)"
        ))
    }
}

pub fn post_return(pid: i32) -> Result<()> {
    verify_foreground(pid)?;
    let ok = if is_wayland() {
        run_ok("wtype", &["-k", "Return"]) || run_ok("ydotool", &["key", "28:1", "28:0"])
    } else {
        run_ok("xdotool", &["key", "--clearmodifiers", "Return"])
    };
    if ok {
        Ok(())
    } else {
        Err(eyre!("could not send Return"))
    }
}

pub fn type_text(text: &str, pid: i32) -> Result<()> {
    verify_foreground(pid)?;
    let ok = if is_wayland() {
        run_ok("wtype", &["--", text]) || run_ok("ydotool", &["type", "--", text])
    } else {
        run_ok("xdotool", &["type", "--clearmodifiers", "--", text])
    };
    if ok {
        Ok(())
    } else {
        Err(eyre!("could not type text into the active Linux window"))
    }
}

pub fn types_instead_of_pasting(_install: &Path) -> bool {
    false
}
