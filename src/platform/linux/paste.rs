//! Linux clipboard and paste/type primitives supporting RHEL 9 GNOME Wayland
//! (native `/dev/uinput` + XWayland `xclip`/`wl-clipboard`), wlroots Wayland
//! (`wtype`/`ydotool`), and X11 (`xclip`/`xsel` + `xdotool`).

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, bail, eyre};

use super::util::{IPC_TIMEOUT, is_gnome, is_wayland, run_output, run_status};
use crate::app_settings::{COMMAND_KEY_MASK, CONTROL_KEY_MASK, OPTION_KEY_MASK, SHIFT_KEY_MASK};

static CHANGE_COUNTER: AtomicIsize = AtomicIsize::new(0);
/// The last transcript Endu wrote to the clipboard, so `restore()` can check
/// whether the user copied something else during `PASTE_RESTORE_DELAY`.
static LAST_WRITTEN: Mutex<Option<String>> = Mutex::new(None);

/// How long a post waits for the user to release Shift, Alt, and Super before
/// injecting Ctrl+V or Return so the shortcut is not turned into another chord.
const MODIFIER_RELEASE_DEADLINE: Duration = Duration::from_secs(3);
const MODIFIER_RELEASE_POLL: Duration = Duration::from_millis(10);

/// Preserved clipboard state to restore after pasting.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClipboardSnapshot {
    /// `Some("")` means the clipboard was empty; `Some(text)` holds UTF-8 text;
    /// `None` means the clipboard could not be read as text and should not be
    /// overwritten on restore.
    text: Option<String>,
}

/// On GNOME 40 Wayland (RHEL 9), Mutter lacks `wlr-data-control`, so
/// `wl-copy`/`wl-paste` map a transient window to grab focus and can flash or
/// dismiss popups. Prefer XWayland `xclip` first when `DISPLAY` is available.
fn prefer_x11_clipboard() -> bool {
    !is_wayland() || (is_gnome() && std::env::var_os("DISPLAY").is_some())
}

fn read_clipboard_text() -> Option<String> {
    if prefer_x11_clipboard() {
        super::x11::read_clipboard()
            .or_else(|| {
                read_command(
                    "xclip",
                    &["-selection", "clipboard", "-t", "UTF8_STRING", "-o"],
                )
            })
            .or_else(|| read_command("xsel", &["--clipboard", "--output"]))
            .or_else(|| {
                is_wayland()
                    .then(|| {
                        read_command(
                            "wl-paste",
                            &["--no-newline", "--type", "text/plain;charset=utf-8"],
                        )
                    })
                    .flatten()
            })
    } else {
        read_command(
            "wl-paste",
            &["--no-newline", "--type", "text/plain;charset=utf-8"],
        )
        .or_else(super::x11::read_clipboard)
        .or_else(|| {
            std::env::var_os("DISPLAY").and_then(|_| {
                read_command(
                    "xclip",
                    &["-selection", "clipboard", "-t", "UTF8_STRING", "-o"],
                )
                .or_else(|| read_command("xsel", &["--clipboard", "--output"]))
            })
        })
    }
}

fn write_clipboard_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        if prefer_x11_clipboard() && super::x11::clear_clipboard() {
            return true;
        }
        if is_wayland() && run_status("wl-copy", &["--clear"], None, IPC_TIMEOUT) {
            return true;
        }
        if !prefer_x11_clipboard() && super::x11::clear_clipboard() {
            return true;
        }
    }
    let text = std::str::from_utf8(bytes).ok();
    if prefer_x11_clipboard() {
        text.is_some_and(super::x11::write_clipboard)
            || run_status(
                "xclip",
                &["-selection", "clipboard", "-t", "UTF8_STRING", "-in"],
                Some(bytes),
                IPC_TIMEOUT,
            )
            || run_status(
                "xsel",
                &["--clipboard", "--input"],
                Some(bytes),
                IPC_TIMEOUT,
            )
            || (is_wayland() && run_status("wl-copy", &[], Some(bytes), IPC_TIMEOUT))
    } else {
        run_status("wl-copy", &[], Some(bytes), IPC_TIMEOUT)
            || text.is_some_and(super::x11::write_clipboard)
            || (std::env::var_os("DISPLAY").is_some()
                && (run_status(
                    "xclip",
                    &["-selection", "clipboard", "-t", "UTF8_STRING", "-in"],
                    Some(bytes),
                    IPC_TIMEOUT,
                ) || run_status(
                    "xsel",
                    &["--clipboard", "--input"],
                    Some(bytes),
                    IPC_TIMEOUT,
                )))
    }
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
        Ok(ClipboardSnapshot {
            text: read_clipboard_text(),
        })
    }

    pub fn write_text(&self, text: &str) -> Result<()> {
        if !write_clipboard_bytes(text.as_bytes()) {
            bail!(
                "could not write to the Linux clipboard (install `wl-clipboard` on Wayland or `xclip`/`xsel` on X11/RHEL 9)"
            );
        }
        if let Ok(mut guard) = LAST_WRITTEN.lock() {
            *guard = Some(text.to_owned());
        }
        CHANGE_COUNTER.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn restore(&self, snapshot: &ClipboardSnapshot) -> Result<()> {
        let Some(previous) = &snapshot.text else {
            return Ok(());
        };
        // Guard against overwriting a newer copy (text or non-text image/file)
        // the user made during PASTE_RESTORE_DELAY.
        let expected = LAST_WRITTEN.lock().ok().and_then(|mut guard| guard.take());
        if let Some(expected) = expected
            && read_clipboard_text().as_deref() != Some(expected.as_str())
        {
            tracing::debug!("clipboard changed externally before restore; keeping user's copy");
            return Ok(());
        }
        let _ = write_clipboard_bytes(previous.as_bytes());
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
    match super::foreground::Application::capture() {
        Ok(app) if app.pid() == pid => Ok(()),
        // Any change — including unidentified Wayland -> XWayland or vice
        // versa — defers insertion instead of pasting into the wrong window.
        Ok(_) => bail!("the active window changed before posting output"),
        Err(_) => bail!("could not verify the active window before posting output"),
    }
}

/// Whether this Linux session can inject synthetic `Ctrl+V` keystrokes.
/// Returns `false` on zero-root GNOME Wayland without `/dev/uinput` or a live
/// `ydotoold` daemon, so the pipeline leaves the transcript on the clipboard
/// with a ready-to-paste notice instead of erasing it after a failed paste.
pub fn can_inject() -> bool {
    if !is_wayland() {
        return true;
    }
    if std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok()
    {
        return true;
    }
    // GNOME Mutter does not implement `zwp_virtual_keyboard_v1`, so `wtype`
    // always fails on GNOME Wayland even when installed in PATH.
    if !super::util::is_gnome() && command_in_path("wtype") {
        return true;
    }
    command_in_path("ydotool") && ydotoold_socket_reachable()
}

fn ydotoold_socket_reachable() -> bool {
    use std::os::unix::net::UnixStream;

    if let Some(path) = std::env::var_os("YDOTOOL_SOCKET")
        && UnixStream::connect(&path).is_ok()
    {
        return true;
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
        && UnixStream::connect(std::path::Path::new(&runtime).join(".ydotool_socket")).is_ok()
    {
        return true;
    }
    UnixStream::connect("/tmp/.ydotool_socket").is_ok()
}

fn command_in_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(name).is_file())
}

/// Waits for Shift, Alt, Super, and Ctrl to be released (checking both the
/// input monitor and, on Xorg, the X server's live `QueryKeymap`), then
/// verifies the destination process is still focused.
fn ready_to_post(pid: i32) -> Result<()> {
    let blocked_mask = SHIFT_KEY_MASK | OPTION_KEY_MASK | COMMAND_KEY_MASK | CONTROL_KEY_MASK;
    let started = Instant::now();
    while (super::input_state::hid_flags() & blocked_mask) != 0
        || (!is_wayland() && super::x11::any_modifier_pressed())
    {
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
            || (!super::util::is_gnome()
                && run_status("wtype", &["-k", "Return"], None, IPC_TIMEOUT))
            || run_status("ydotool", &["key", "28:1", "28:0"], None, IPC_TIMEOUT)
    } else {
        super::x11::send_return()
            || run_status(
                "xdotool",
                &["key", "--clearmodifiers", "Return"],
                None,
                IPC_TIMEOUT,
            )
            || super::uinput::send_return()
    }
}

fn pid_is_terminal(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        && super::parsers::is_linux_terminal_app(&comm)
    {
        return true;
    }
    if let Ok(path) = std::fs::read_link(format!("/proc/{pid}/exe"))
        && let Some(raw) = path.to_str()
        && super::parsers::is_linux_terminal_app(super::parsers::strip_deleted_suffix(raw))
    {
        return true;
    }
    // Wrapper-hosted terminals (e.g. `python3 /usr/bin/terminator`, `guake`)
    // report the interpreter in `comm`/`exe`, with the terminal script in `cmdline`.
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .is_some_and(|bytes| {
            bytes
                .split(|&b| b == 0)
                .take(4)
                .filter_map(|arg| std::str::from_utf8(arg).ok())
                .any(super::parsers::is_linux_terminal_app)
        })
}

pub fn post_paste(pid: i32) -> Result<()> {
    // Only inject Ctrl+V (or Ctrl+Shift+V in terminal emulators) into a
    // verified destination process; unidentified native Wayland windows fall
    // back to leaving the transcript on the clipboard with a ready-to-paste notice.
    if pid == super::foreground::WAYLAND_UNIDENTIFIED_PID {
        bail!("cannot verify the foreground process on this Wayland session before pasting");
    }
    ready_to_post(pid)?;
    let use_shift = pid_is_terminal(pid);
    let ok = if is_wayland() {
        // Native /dev/uinput works on GNOME/Mutter (RHEL 9) without extra
        // tools; fall back to wtype (wlroots, skipped on GNOME) or ydotool.
        let wtype_args: &[&str] = if use_shift {
            &[
                "-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl",
            ]
        } else {
            &["-M", "ctrl", "-k", "v", "-m", "ctrl"]
        };
        let ydotool_args: &[&str] = if use_shift {
            &["key", "29:1", "42:1", "47:1", "47:0", "42:0", "29:0"]
        } else {
            &["key", "29:1", "47:1", "47:0", "29:0"]
        };
        super::uinput::send_paste(use_shift)
            || (!super::util::is_gnome() && run_status("wtype", wtype_args, None, IPC_TIMEOUT))
            || run_status("ydotool", ydotool_args, None, IPC_TIMEOUT)
    } else {
        // In-process XTEST works on Xorg without root or `xdotool`.
        let xdotool_chord = if use_shift { "ctrl+shift+v" } else { "ctrl+v" };
        super::x11::send_paste(use_shift)
            || run_status(
                "xdotool",
                &["key", "--clearmodifiers", xdotool_chord],
                None,
                IPC_TIMEOUT,
            )
            || super::uinput::send_paste(use_shift)
    };
    if ok {
        Ok(())
    } else {
        Err(eyre!(
            "could not send Ctrl+V (on Wayland without `/dev/uinput` access, use GNOME on Xorg for rootless auto-paste or enable Copy on paste failure in Settings)"
        ))
    }
}

pub fn post_return(pid: i32) -> Result<()> {
    // Enter-to-submit must only go to a verified destination process.
    if pid == super::foreground::WAYLAND_UNIDENTIFIED_PID {
        bail!("cannot verify the foreground process on this Wayland session before sending Return");
    }
    ready_to_post(pid)?;
    if send_return_raw() {
        Ok(())
    } else {
        Err(eyre!("could not send Return"))
    }
}

pub fn type_text(text: &str, pid: i32) -> Result<()> {
    if pid == super::foreground::WAYLAND_UNIDENTIFIED_PID {
        bail!("cannot verify the foreground process on this Wayland session before typing");
    }
    ready_to_post(pid)?;
    for line in text.split_inclusive('\n') {
        let (segment, newline) = match line.strip_suffix('\n') {
            Some(segment) => (segment.strip_suffix('\r').unwrap_or(segment), true),
            None => (line, false),
        };
        if !segment.is_empty() {
            let ok = if is_wayland() {
                (!super::util::is_gnome()
                    && run_status("wtype", &["--", segment], None, IPC_TIMEOUT))
                    || run_status("ydotool", &["type", "--", segment], None, IPC_TIMEOUT)
            } else {
                run_status(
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
