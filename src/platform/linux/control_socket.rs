//! Owner-only Unix domain socket (`$XDG_RUNTIME_DIR/endu-control.sock`) running
//! on its own background thread so:
//! - A zero-root user on GNOME Wayland can bind a GNOME Custom Shortcut to
//!   `endu toggle` or `endu cancel`.
//! - Clicking the Endu launcher again after closing the Settings window
//!   sends `show` to reopen/focus the running instance.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use color_eyre::eyre::{Result, bail};

use crate::app_settings::{
    COMMAND_KEY_MASK, CONTROL_KEY_MASK, FUNCTION_KEY_MASK, HotkeyModifiers, LEFT_COMMAND_MASK,
    LEFT_CONTROL_MASK, LEFT_OPTION_MASK, LEFT_SHIFT_MASK, ModifierSide, OPTION_KEY_MASK,
    RIGHT_COMMAND_MASK, RIGHT_CONTROL_MASK, RIGHT_OPTION_MASK, RIGHT_SHIFT_MASK, SHIFT_KEY_MASK,
    dictation_hotkey, hotkey_capture_active,
};
use crate::audio::CaptureInstant;
use crate::suppression::hook::InputHook;
use crate::suppression::{ESCAPE_KEY_CODE, InputEvent};

const SOCKET_NAME: &str = "endu-control.sock";
const IO_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
pub enum ControlTrigger {
    Toggle,
    Cancel,
}

#[derive(Clone, Copy, Debug)]
pub enum AppCommand {
    Show,
    Quit,
}

struct TriggerSink {
    tx: SyncSender<ControlTrigger>,
    wake_fd: OwnedFd,
}

impl TriggerSink {
    fn send(&self, trigger: ControlTrigger) -> bool {
        if self.tx.try_send(trigger).is_err() {
            return false;
        }
        let one: u64 = 1;
        // SAFETY: Writes an 8-byte increment to a valid eventfd.
        unsafe {
            let _ = libc::write(
                self.wake_fd.as_raw_fd(),
                (&raw const one).cast(),
                size_of::<u64>(),
            );
        }
        true
    }
}

static TRIGGER_SINK: Mutex<Option<TriggerSink>> = Mutex::new(None);
static SERVER_STARTED: OnceLock<bool> = OnceLock::new();

pub fn socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join(SOCKET_NAME);
    }
    // SAFETY: `geteuid` is always safe and returns the effective user ID.
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::temp_dir().join(format!("endu-{uid}"));
    let _ = fs::create_dir_all(&dir);
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    if fs::symlink_metadata(&dir).is_ok_and(|meta| meta.uid() == uid && meta.is_dir()) {
        dir.join(SOCKET_NAME)
    } else {
        std::env::temp_dir().join(format!("endu-control-{uid}-{}.sock", std::process::id()))
    }
}

/// Sends a command (`"toggle"`, `"cancel"`, or `"show"`) to the running Endu
/// instance.
pub fn send_command(command: &str) -> Result<()> {
    let path = socket_path();
    let mut stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(error) => {
            if matches!(command, "toggle" | "cancel") {
                notify_failure("Endu is not running. Open Endu from Applications first.");
            }
            bail!(
                "could not reach a running Endu instance at {} ({error}). Start Endu first.",
                path.display()
            );
        }
    };
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    writeln!(stream, "{command}")?;
    stream.flush()?;
    let mut reply = [0u8; 16];
    let n = stream.read(&mut reply).unwrap_or(0);
    if !reply[..n].starts_with(b"ok") {
        if command == "toggle" {
            notify_failure(
                "Endu could not start dictation right now. Open Endu to check settings.",
            );
        } else if command == "cancel" {
            notify_failure("Endu has no dictation to cancel right now.");
        }
        bail!("Endu rejected command `{command}`");
    }
    Ok(())
}

fn notify_failure(message: &str) {
    let _ = super::util::run_status(
        "notify-send",
        &["--app-name=Endu", "Endu", message],
        None,
        super::util::IPC_TIMEOUT,
    );
}

/// Starts the dedicated control-socket thread once per process so `show` and
/// `quit` work immediately after startup (even before the listener starts) and
/// socket I/O never touches the shortcut thread.
pub fn start_server(app_tx: SyncSender<AppCommand>) {
    if cfg!(test) {
        return;
    }
    SERVER_STARTED.get_or_init(move || {
        let Some(listener) = bind_listener() else {
            return false;
        };
        let spawned = thread::Builder::new()
            .name("endu-control-sock".into())
            .spawn(move || run_server_loop(listener, app_tx));
        spawned.is_ok()
    });
}

/// Registers the input monitor's trigger channel and wakeup eventfd.
pub fn register_trigger(wake_fd: OwnedFd) -> std::sync::mpsc::Receiver<ControlTrigger> {
    let (tx, rx) = sync_channel::<ControlTrigger>(16);
    if let Ok(mut guard) = TRIGGER_SINK.lock() {
        *guard = Some(TriggerSink { tx, wake_fd });
    }
    rx
}

pub fn clear_trigger() {
    if let Ok(mut guard) = TRIGGER_SINK.lock() {
        *guard = None;
    }
}

pub fn server_available() -> bool {
    SERVER_STARTED.get().copied().unwrap_or(false)
}

fn bind_listener() -> Option<UnixListener> {
    let path = socket_path();
    if path.exists() {
        if UnixStream::connect(&path).is_ok() {
            return None;
        }
        let _ = fs::remove_file(&path);
    }
    let listener = UnixListener::bind(&path).ok()?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Some(listener)
}

fn peer_is_same_user(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `getsockopt(SO_PEERCRED)` writes `libc::ucred` for a valid Unix socket fd.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return false;
    }
    // SAFETY: `geteuid` is always safe.
    let my_uid = unsafe { libc::geteuid() };
    cred.uid == my_uid
}

fn run_server_loop(listener: UnixListener, app_tx: SyncSender<AppCommand>) {
    for stream in listener.incoming().flatten() {
        if !peer_is_same_user(&stream) {
            continue;
        }
        let mut stream = stream;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
        let mut buf = [0u8; 32];
        let n = stream.read(&mut buf).unwrap_or(0);
        let cmd = std::str::from_utf8(&buf[..n]).unwrap_or("").trim();
        let ok = match cmd {
            "show" => app_tx.try_send(AppCommand::Show).is_ok(),
            "quit" => app_tx.try_send(AppCommand::Quit).is_ok(),
            "toggle" => {
                if hotkey_capture_active() || dictation_hotkey().is_empty() {
                    false
                } else {
                    TRIGGER_SINK
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|s| s.send(ControlTrigger::Toggle)))
                        .unwrap_or(false)
                }
            }
            "cancel" => TRIGGER_SINK
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.send(ControlTrigger::Cancel)))
                .unwrap_or(false),
            _ => false,
        };
        let _ = stream.write_all(if ok { b"ok\n" } else { b"err\n" });
    }
}

pub fn dispatch_trigger(hook: &InputHook, trigger: ControlTrigger) {
    match trigger {
        ControlTrigger::Toggle => inject_dictation_tap(hook),
        ControlTrigger::Cancel => inject_escape(hook),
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
