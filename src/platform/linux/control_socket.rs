//! Owner-only Unix domain socket (`$XDG_RUNTIME_DIR/endu-control.sock`) so a
//! user without root / `input` group membership on GNOME Wayland can bind a
//! GNOME Custom Shortcut to `endu toggle` or `endu cancel`.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use color_eyre::eyre::{Result, bail};

use crate::app_settings::{
    COMMAND_KEY_MASK, CONTROL_KEY_MASK, FUNCTION_KEY_MASK, HotkeyModifiers, LEFT_COMMAND_MASK,
    LEFT_CONTROL_MASK, LEFT_OPTION_MASK, LEFT_SHIFT_MASK, ModifierSide, OPTION_KEY_MASK,
    RIGHT_COMMAND_MASK, RIGHT_CONTROL_MASK, RIGHT_OPTION_MASK, RIGHT_SHIFT_MASK, SHIFT_KEY_MASK,
    dictation_hotkey,
};
use crate::audio::CaptureInstant;
use crate::suppression::hook::InputHook;
use crate::suppression::{ESCAPE_KEY_CODE, InputEvent};

const SOCKET_NAME: &str = "endu-control.sock";
const IO_TIMEOUT: Duration = Duration::from_secs(1);

pub fn socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join(SOCKET_NAME);
    }
    // SAFETY: `geteuid` is always safe and returns the effective user ID.
    let uid = unsafe { libc::geteuid() };
    std::env::temp_dir().join(format!("endu-control-{uid}.sock"))
}

/// Sends a trigger (`"toggle"` or `"cancel"`) to the running Endu instance.
pub fn send_command(command: &str) -> Result<()> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|error| {
        color_eyre::eyre::eyre!(
            "could not reach a running Endu instance at {} ({error}). Start Endu first.",
            path.display()
        )
    })?;
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    writeln!(stream, "{command}")?;
    stream.flush()?;
    let mut reply = [0u8; 16];
    let n = stream.read(&mut reply).unwrap_or(0);
    if !reply[..n].starts_with(b"ok") {
        bail!("Endu rejected command `{command}`");
    }
    Ok(())
}

pub struct ControlSocket {
    listener: UnixListener,
    path: PathBuf,
}

impl ControlSocket {
    pub fn bind() -> Option<Self> {
        if cfg!(test) {
            return None;
        }
        let path = socket_path();
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                // Another live instance already owns this socket.
                return None;
            }
            let _ = fs::remove_file(&path);
        }
        let listener = UnixListener::bind(&path).ok()?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true).ok()?;
        Some(Self { listener, path })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    pub fn drain(&self, hook: &InputHook) {
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                    let mut buf = [0u8; 32];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let cmd = std::str::from_utf8(&buf[..n]).unwrap_or("").trim();
                    let ok = match cmd {
                        "toggle" => {
                            inject_dictation_tap(hook);
                            true
                        }
                        "cancel" => {
                            inject_escape(hook);
                            true
                        }
                        _ => false,
                    };
                    let _ = stream.write_all(if ok { b"ok\n" } else { b"err\n" });
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn inject_dictation_tap(hook: &InputHook) {
    let hotkey = dictation_hotkey();
    if hotkey.is_empty() {
        return;
    }
    let flags = flags_for_modifiers(hotkey.modifiers);
    let now = CaptureInstant::now();
    let release_at = now.checked_add(Duration::from_millis(10)).unwrap_or(now);

    if let Some(code) = hotkey.key_code {
        if flags != 0 {
            let _ = hook.observe(InputEvent::Flags(flags), now, false);
        }
        let _ = hook.observe(
            InputEvent::Key {
                code,
                down: true,
                flags,
            },
            now,
            false,
        );
        let _ = hook.observe(
            InputEvent::Key {
                code,
                down: false,
                flags,
            },
            release_at,
            false,
        );
        if flags != 0 {
            let _ = hook.observe(InputEvent::Flags(0), release_at, false);
        }
    } else if flags != 0 {
        let _ = hook.observe(InputEvent::Flags(flags), now, false);
        let _ = hook.observe(InputEvent::Flags(0), release_at, false);
    }
}

fn inject_escape(hook: &InputHook) {
    let now = CaptureInstant::now();
    let release_at = now.checked_add(Duration::from_millis(10)).unwrap_or(now);
    let _ = hook.observe(
        InputEvent::Key {
            code: ESCAPE_KEY_CODE,
            down: true,
            flags: 0,
        },
        now,
        false,
    );
    let _ = hook.observe(
        InputEvent::Key {
            code: ESCAPE_KEY_CODE,
            down: false,
            flags: 0,
        },
        release_at,
        false,
    );
}

fn flags_for_modifiers(mods: HotkeyModifiers) -> u64 {
    let mut flags = 0u64;
    if let Some(side) = mods.control {
        flags |= CONTROL_KEY_MASK
            | match side {
                ModifierSide::Right => RIGHT_CONTROL_MASK,
                ModifierSide::Left | ModifierSide::Either => LEFT_CONTROL_MASK,
            };
    }
    if let Some(side) = mods.option {
        flags |= OPTION_KEY_MASK
            | match side {
                ModifierSide::Right => RIGHT_OPTION_MASK,
                ModifierSide::Left | ModifierSide::Either => LEFT_OPTION_MASK,
            };
    }
    if let Some(side) = mods.shift {
        flags |= SHIFT_KEY_MASK
            | match side {
                ModifierSide::Right => RIGHT_SHIFT_MASK,
                ModifierSide::Left | ModifierSide::Either => LEFT_SHIFT_MASK,
            };
    }
    if let Some(side) = mods.command {
        flags |= COMMAND_KEY_MASK
            | match side {
                ModifierSide::Right => RIGHT_COMMAND_MASK,
                ModifierSide::Left | ModifierSide::Either => LEFT_COMMAND_MASK,
            };
    }
    if mods.function {
        flags |= FUNCTION_KEY_MASK;
    }
    flags
}
