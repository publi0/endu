//! Global input monitoring on Linux via kernel `evdev` (`/dev/input/event*`).
//!
//! Works identically under X11 and Wayland without polling: a dedicated thread
//! blocks in `poll(2)` on all readable keyboard/mouse event devices, an
//! `inotify` descriptor on `/dev/input` for hotplug, and an `eventfd` for
//! immediate shutdown. Requires read access to `/dev/input/event*` (typically
//! membership in the `input` group).

use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

use color_eyre::eyre::{Result, eyre};

use super::key_events::{self, KeyState, TranslatedEvent};
use crate::audio::CaptureInstant;
use crate::doorbell::Doorbell;
use crate::suppression::hook::{INPUT_QUEUE_CAPACITY, InputControls, InputHook};
use crate::suppression::{
    InputActivity, InputEvent, ObservedInputEvent, PendingInputAcknowledgement, PendingInputEvents,
};

/// Kernel `struct input_event` layout on 64-bit / standard Linux ABIs.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawInputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    kind: u16,
    code: u16,
    value: i32,
}

/// `EVIOCGBIT(0, 4)` — queries supported event types (`EV_KEY`, `EV_REL`).
const EVIOCGBIT_0_4: libc::c_ulong = 0x8004_4520;
/// `EVIOCGBIT(EV_KEY, 96)` — queries supported key/button bits (`0..768`).
const EVIOCGBIT_KEY_96: libc::c_ulong = 0x8060_4521;
/// `EVIOCGNAME(256)` — queries human-readable device name.
const EVIOCGNAME_256: libc::c_ulong = 0x8100_4506;
/// `EVIOCSCLOCKID` — switches evdev timestamps to `CLOCK_MONOTONIC`.
const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45A0;
/// `EVIOCSMASK` — filters which event codes wake `poll(2)` (kernel >= 4.4).
const EVIOCSMASK: libc::c_ulong = 0x4010_4593;
const EV_SYN: u16 = 0x00;
const SYN_REPORT: u16 = 0x00;
const SYN_DROPPED: u16 = 0x03;

#[repr(C)]
struct InputMask {
    event_type: u32,
    codes_size: u32,
    codes_ptr: u64,
}

pub struct InputMonitor {
    pub events: Receiver<ObservedInputEvent>,
    pub activity: InputActivity,
    pending: PendingInputEvents,
    controls: InputControls,
    wake_fd: OwnedFd,
    worker: Option<JoinHandle<()>>,
}

impl InputMonitor {
    pub fn start(wake: Arc<Doorbell>) -> Result<Self> {
        let (sender, events) = sync_channel::<ObservedInputEvent>(INPUT_QUEUE_CAPACITY);
        let activity = InputActivity::default();
        let controls = InputControls::default();
        let pending = PendingInputEvents::default();
        let hook = InputHook::new(
            sender,
            wake,
            activity.clone(),
            controls.clone(),
            pending.clone(),
        );
        // SAFETY: Creates a non-blocking, close-on-exec eventfd for shutdown.
        let wake_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if wake_raw < 0 {
            return Err(eyre!(
                "could not create shutdown eventfd: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `wake_raw` is a fresh valid file descriptor.
        let wake_fd = unsafe { OwnedFd::from_raw_fd(wake_raw) };
        let worker_wake = wake_fd.try_clone()?;

        let (ready_tx, ready_rx) = sync_channel::<Result<usize>>(1);
        let worker = thread::Builder::new()
            .name("endu-linux-input".into())
            .spawn(move || run_evdev_loop(hook, worker_wake, ready_tx))
            .map_err(|error| eyre!("could not start the Linux input thread: {error}"))?;

        match ready_rx.recv() {
            Ok(Ok(count)) => {
                tracing::info!(devices = count, "Linux evdev input monitor started");
                super::session_lock::watch(controls.clone());
                if super::util::is_wayland() {
                    super::uinput::warm_up();
                }
                Ok(Self {
                    events,
                    activity,
                    pending,
                    controls,
                    wake_fd,
                    worker: Some(worker),
                })
            }
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = worker.join();
                Err(eyre!("the Linux input thread stopped before starting"))
            }
        }
    }

    pub fn set_escape_cancels(&self, enabled: bool) {
        self.controls.set_escape_cancels(enabled);
    }

    pub fn set_suspended(&self, suspended: bool) {
        self.controls.set_suspended(suspended);
    }

    pub fn reset_submit_guard(&self, locked: bool) {
        self.controls.reset_submit_guard(locked);
    }

    pub fn submit_epoch(&self) -> u64 {
        self.controls.submit_epoch()
    }

    pub fn pending_events(&self) -> PendingInputEvents {
        self.pending.clone()
    }

    pub fn acknowledge_after(&self, event: ObservedInputEvent) -> PendingInputAcknowledgement<'_> {
        PendingInputAcknowledgement {
            pending: &self.pending,
            sequence: event.sequence,
        }
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        let one: u64 = 1;
        // SAFETY: Writes an 8-byte counter increment to wake `poll(2)`.
        unsafe {
            let _ = libc::write(
                self.wake_fd.as_raw_fd(),
                (&raw const one).cast(),
                size_of::<u64>(),
            );
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct InputDevice {
    path: PathBuf,
    file: File,
    is_keyboard: bool,
    monotonic_clock: bool,
    dropping_until_sync: bool,
}

fn bit_set(bits: &[u8], code: u16) -> bool {
    let idx = usize::from(code);
    bits.get(idx / 8)
        .is_some_and(|byte| (byte & (1u8 << (idx % 8))) != 0)
}

fn apply_evdev_masks(fd: RawFd) {
    // Only let EV_SYN, EV_KEY and EV_REL reach this fd; block high-frequency
    // REL_X/REL_Y pointer motion so the input thread stays asleep while idle.
    let mut ev_mask: u32 = (1 << EV_SYN) | (1 << key_events::EV_KEY) | (1 << key_events::EV_REL);
    let ev_req = InputMask {
        event_type: 0,
        codes_size: size_of::<u32>() as u32,
        codes_ptr: (&raw mut ev_mask) as u64,
    };
    let mut rel_mask: u32 = (1 << key_events::REL_WHEEL) | (1 << key_events::REL_HWHEEL);
    let rel_req = InputMask {
        event_type: u32::from(key_events::EV_REL),
        codes_size: size_of::<u32>() as u32,
        codes_ptr: (&raw mut rel_mask) as u64,
    };
    // SAFETY: `ev_req` and `rel_req` point to valid stack masks for the call.
    unsafe {
        let _ = libc::ioctl(fd, EVIOCSMASK as _, &ev_req);
        let _ = libc::ioctl(fd, EVIOCSMASK as _, &rel_req);
    }
}

fn open_evdev_device(path: &Path) -> Option<InputDevice> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let fd = file.as_raw_fd();
    let mut name_buf = [0u8; 256];
    // SAFETY: `EVIOCGNAME_256` writes at most 256 bytes into `name_buf`.
    let name_len = unsafe { libc::ioctl(fd, EVIOCGNAME_256 as _, name_buf.as_mut_ptr()) };
    if name_len > 0 {
        let end = name_buf
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_len as usize);
        let name = String::from_utf8_lossy(&name_buf[..end]);
        if super::parsers::is_virtual_input_name(&name) {
            return None;
        }
    }
    let mut ev_bits = [0u8; 4];
    // SAFETY: `EVIOCGBIT_0_4` writes at most 4 bytes into `ev_bits`.
    let rc = unsafe { libc::ioctl(fd, EVIOCGBIT_0_4 as _, ev_bits.as_mut_ptr()) };
    if rc < 0 {
        return None;
    }
    let has_keys = (ev_bits[0] & (1 << key_events::EV_KEY)) != 0;
    let has_rel = (ev_bits[0] & (1 << key_events::EV_REL)) != 0;
    if !has_keys && !has_rel {
        return None;
    }
    // Only open real keyboards (have KEY_A + KEY_SPACE) or pointers (BTN_LEFT),
    // skipping power buttons, lid switches, and headset media keys.
    let mut key_bits = [0u8; 96];
    // SAFETY: `EVIOCGBIT_KEY_96` writes at most 96 bytes into `key_bits`.
    let key_rc = unsafe { libc::ioctl(fd, EVIOCGBIT_KEY_96 as _, key_bits.as_mut_ptr()) };
    if key_rc < 0 {
        return None;
    }
    let is_keyboard =
        bit_set(&key_bits, super::keymap::KEY_A) && bit_set(&key_bits, super::keymap::KEY_SPACE);
    let is_pointer = bit_set(&key_bits, key_events::BTN_LEFT);
    if !is_keyboard && !is_pointer {
        return None;
    }
    apply_evdev_masks(fd);
    let clock_id = libc::CLOCK_MONOTONIC;
    // SAFETY: Requests `CLOCK_MONOTONIC` timestamps to match `audio::clock_nanos`.
    let monotonic_clock = unsafe { libc::ioctl(fd, EVIOCSCLOCKID as _, &clock_id) } == 0;
    Some(InputDevice {
        path: path.to_path_buf(),
        file,
        is_keyboard,
        monotonic_clock,
        dropping_until_sync: false,
    })
}

fn scan_input_devices(existing: &[InputDevice]) -> Vec<InputDevice> {
    let mut added = Vec::new();
    let Ok(entries) = fs::read_dir("/dev/input") else {
        return added;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_event = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("event"));
        if !is_event || existing.iter().any(|dev| dev.path == path) {
            continue;
        }
        if let Some(device) = open_evdev_device(&path) {
            added.push(device);
        }
    }
    added
}

fn open_input_inotify() -> Option<OwnedFd> {
    // SAFETY: Non-blocking, close-on-exec inotify descriptor.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let path = c"/dev/input";
    // SAFETY: Valid NUL-terminated path and open inotify descriptor.
    let wd =
        unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB) };
    if wd < 0 {
        // SAFETY: Releases `fd` on failure.
        unsafe { libc::close(fd) };
        return None;
    }
    // SAFETY: `fd` is a valid owned descriptor.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn event_instant(event: &RawInputEvent, monotonic_clock: bool) -> CaptureInstant {
    if monotonic_clock && event.tv_sec >= 0 && event.tv_usec >= 0 {
        let nanos = (event.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add((event.tv_usec as u64).saturating_mul(1_000));
        if nanos > 0 {
            return CaptureInstant::from_nanos(nanos);
        }
    }
    CaptureInstant::now()
}

fn open_trigger_wake() -> Option<(OwnedFd, OwnedFd)> {
    // SAFETY: Creates a non-blocking, close-on-exec eventfd for control triggers.
    let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if raw < 0 {
        return None;
    }
    // SAFETY: `raw` is a fresh valid file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let clone = fd.try_clone().ok()?;
    Some((fd, clone))
}

fn drain_eventfd(fd: RawFd) {
    let mut counter: u64 = 0;
    // SAFETY: Reads an 8-byte counter from a valid non-blocking eventfd.
    unsafe {
        let _ = libc::read(fd, (&raw mut counter).cast(), size_of::<u64>());
    }
}

fn run_evdev_loop(hook: InputHook, wake_fd: OwnedFd, ready: SyncSender<Result<usize>>) {
    let trigger = open_trigger_wake().map(|(read_fd, write_fd)| {
        let rx = super::control_socket::register_trigger(write_fd);
        (read_fd, rx)
    });
    let mut devices = scan_input_devices(&[]);
    let has_keyboard = devices.iter().any(|device| device.is_keyboard);
    if !has_keyboard {
        // Zero-root fallback #1: XInput2 raw events on Xorg (full tap/hold/pre-roll).
        if !super::util::is_wayland()
            && let Some(xinput) = super::x11::XInput2Monitor::open()
        {
            tracing::info!("Linux input monitor using rootless X11 XInput2");
            let _ = ready.send(Ok(1));
            run_xinput2_loop(hook, wake_fd, xinput, trigger);
            super::control_socket::clear_trigger();
            return;
        }
        // Zero-root fallback #2: Wayland control socket (`endu toggle` / `endu cancel`
        // bound to a GNOME Custom Shortcut).
        if let Some((trigger_fd, trigger_rx)) = trigger
            && super::control_socket::server_available()
        {
            tracing::info!(
                socket = %super::control_socket::socket_path().display(),
                "Linux input monitor using rootless Wayland control socket (`endu toggle`)"
            );
            let _ = ready.send(Ok(0));
            run_control_trigger_loop(hook, wake_fd, trigger_fd, trigger_rx);
            super::control_socket::clear_trigger();
            return;
        }
        super::control_socket::clear_trigger();
        let _ = ready.send(Err(eyre!(
            "no readable keyboard devices in /dev/input/event* and neither X11 XInput2 nor the control socket is available"
        )));
        return;
    }
    let inotify = open_input_inotify();
    let _ = ready.send(Ok(devices.len()));

    let mut state = KeyState::default();
    let mut poll_fds: Vec<libc::pollfd> = Vec::new();
    let mut raw_buf = [0u8; size_of::<RawInputEvent>() * 16];

    loop {
        if hook.disconnected() {
            break;
        }
        poll_fds.clear();
        poll_fds.push(libc::pollfd {
            fd: wake_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let trigger_slot = trigger.as_ref().map(|(fd, _)| {
            let index = poll_fds.len();
            poll_fds.push(libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            index
        });
        let inotify_slot = inotify.as_ref().map(|fd| {
            let index = poll_fds.len();
            poll_fds.push(libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            index
        });
        let first_device_slot = poll_fds.len();
        for device in &devices {
            poll_fds.push(libc::pollfd {
                fd: device.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }

        // SAFETY: `poll_fds` is a valid slice; blocks with `-1` timeout (zero polling).
        let ready_count = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as _, -1) };
        if ready_count < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            tracing::warn!(%err, "Linux input poll failed");
            break;
        }
        if poll_fds[0].revents & libc::POLLIN != 0 {
            break;
        }
        if let Some(slot) = trigger_slot
            && poll_fds[slot].revents & libc::POLLIN != 0
            && let Some((fd, rx)) = &trigger
        {
            drain_eventfd(fd.as_raw_fd());
            while let Ok(cmd) = rx.try_recv() {
                super::control_socket::dispatch_trigger(&hook, cmd);
            }
        }

        let mut rescan = false;
        if let Some(slot) = inotify_slot
            && poll_fds[slot].revents & libc::POLLIN != 0
        {
            drain_fd(poll_fds[slot].fd);
            rescan = true;
        }

        let mut disconnected_indices = Vec::new();
        for (idx, device) in devices.iter_mut().enumerate() {
            let revents = poll_fds[first_device_slot + idx].revents;
            if revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                disconnected_indices.push(idx);
                continue;
            }
            if revents & libc::POLLIN == 0 {
                continue;
            }
            loop {
                match device.file.read(&mut raw_buf) {
                    Ok(0) => {
                        disconnected_indices.push(idx);
                        break;
                    }
                    Ok(bytes) => {
                        let count = bytes / size_of::<RawInputEvent>();
                        for i in 0..count {
                            let offset = i * size_of::<RawInputEvent>();
                            // SAFETY: `raw_buf` holds `count` complete `RawInputEvent` records.
                            let event = unsafe {
                                std::ptr::read_unaligned(
                                    raw_buf.as_ptr().add(offset).cast::<RawInputEvent>(),
                                )
                            };
                            if event.kind == EV_SYN && event.code == SYN_DROPPED {
                                device.dropping_until_sync = true;
                                state.clear();
                                super::input_state::clear();
                                hook.interrupted();
                                continue;
                            }
                            if device.dropping_until_sync {
                                if event.kind == EV_SYN && event.code == SYN_REPORT {
                                    device.dropping_until_sync = false;
                                }
                                continue;
                            }
                            match key_events::translate(
                                &mut state,
                                event.kind,
                                event.code,
                                event.value,
                            ) {
                                Some(TranslatedEvent::Input {
                                    event: input,
                                    repeat,
                                }) => {
                                    super::input_state::update(state.flags(), &state.keys);
                                    let _ = hook.observe(
                                        input,
                                        event_instant(&event, device.monotonic_clock),
                                        repeat,
                                    );
                                }
                                Some(TranslatedEvent::Scroll) => {
                                    hook.activity.mark_interaction(InputEvent::MouseDown);
                                }
                                None => {}
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        disconnected_indices.push(idx);
                        break;
                    }
                }
            }
        }

        if !disconnected_indices.is_empty() {
            for idx in disconnected_indices.into_iter().rev() {
                devices.remove(idx);
            }
            if !state.modifiers.is_empty() || !state.keys.is_empty() {
                state.clear();
                super::input_state::clear();
                hook.interrupted();
            }
        }
        if rescan {
            let added = scan_input_devices(&devices);
            devices.extend(added);
        }
    }

    state.clear();
    super::input_state::clear();
    super::control_socket::clear_trigger();
}

fn drain_fd(fd: RawFd) {
    let mut discard = [0u8; 512];
    loop {
        // SAFETY: Non-blocking drain of pending inotify records.
        let n = unsafe { libc::read(fd, discard.as_mut_ptr().cast(), discard.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn run_xinput2_loop(
    hook: InputHook,
    wake_fd: OwnedFd,
    mut xinput: super::x11::XInput2Monitor,
    trigger: Option<(OwnedFd, Receiver<super::control_socket::ControlTrigger>)>,
) {
    let mut poll_fds: Vec<libc::pollfd> = Vec::with_capacity(3);
    let mut disconnected = false;
    loop {
        if hook.disconnected() {
            break;
        }
        poll_fds.clear();
        poll_fds.push(libc::pollfd {
            fd: wake_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        poll_fds.push(libc::pollfd {
            fd: xinput.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let trigger_slot = trigger.as_ref().map(|(fd, _)| {
            let index = poll_fds.len();
            poll_fds.push(libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            index
        });

        // SAFETY: Valid pollfd slice; blocks with zero CPU usage while idle.
        let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as _, -1) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            tracing::warn!(%err, "Linux XInput2 poll failed");
            hook.interrupted();
            disconnected = true;
            break;
        }
        if poll_fds[0].revents & libc::POLLIN != 0 {
            break;
        }
        if poll_fds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            tracing::warn!("Linux XInput2 connection closed");
            hook.interrupted();
            disconnected = true;
            break;
        }
        if poll_fds[1].revents & libc::POLLIN != 0 && !xinput.drain(&hook) {
            hook.interrupted();
            disconnected = true;
            break;
        }
        if let Some(slot) = trigger_slot
            && poll_fds[slot].revents & libc::POLLIN != 0
            && let Some((fd, rx)) = &trigger
        {
            drain_eventfd(fd.as_raw_fd());
            while let Ok(cmd) = rx.try_recv() {
                super::control_socket::dispatch_trigger(&hook, cmd);
            }
        }
    }
    super::input_state::clear();
    // If XInput2 disconnected (not an intentional shutdown), keep the control
    // socket trigger loop alive so `endu toggle`/`endu cancel` still work.
    if disconnected && let Some((trigger_fd, trigger_rx)) = trigger {
        drop(xinput);
        run_control_trigger_loop(hook, wake_fd, trigger_fd, trigger_rx);
    }
}

fn run_control_trigger_loop(
    hook: InputHook,
    wake_fd: OwnedFd,
    trigger_fd: OwnedFd,
    trigger_rx: Receiver<super::control_socket::ControlTrigger>,
) {
    let mut poll_fds = [
        libc::pollfd {
            fd: wake_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: trigger_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        if hook.disconnected() {
            break;
        }
        poll_fds[0].revents = 0;
        poll_fds[1].revents = 0;
        // SAFETY: Valid 2-element pollfd array; blocks with zero CPU usage while idle.
        let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as _, -1) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if poll_fds[0].revents & libc::POLLIN != 0 {
            break;
        }
        if poll_fds[1].revents & libc::POLLIN != 0 {
            drain_eventfd(trigger_fd.as_raw_fd());
            while let Ok(cmd) = trigger_rx.try_recv() {
                super::control_socket::dispatch_trigger(&hook, cmd);
            }
        }
    }
}
