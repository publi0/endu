//! Linux audio helpers: monotonic capture clock, `/dev/snd` hardware-change
//! notifications via `inotify` (blocking, zero polling), and capture device
//! transport classification.

use std::sync::OnceLock;

use super::input_catalog::alsa_input_catalog;
use super::parsers::classify_audio_device;
use crate::audio::InputTransport;
use crate::microphone::{DevicePreference, InputDeviceChoice};

pub(crate) use super::input_catalog::alsa_input_label as input_label;
pub(crate) use super::input_catalog::alsa_selection_id as input_selection_id;

pub(crate) fn input_choices(devices: Vec<DevicePreference>) -> Vec<InputDeviceChoice> {
    let cards = std::fs::read_to_string("/proc/asound/cards").unwrap_or_default();
    let pcms = std::fs::read_to_string("/proc/asound/pcm").unwrap_or_default();
    let product = std::fs::read_to_string("/sys/class/dmi/id/product_name").unwrap_or_default();
    alsa_input_catalog(devices, &cards, &pcms, product.trim())
}

/// `CLOCK_MONOTONIC` in nanoseconds, matching ALSA/PipeWire capture timestamps
/// and `evdev` input event timestamps.
pub fn clock_nanos() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid writable `timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// Watches `/dev/snd` with `inotify` (blocking when idle) and notifies Endu's
/// microphone watcher whenever sound devices are added or removed.
pub fn watch_hardware_changes() -> bool {
    static WATCHING: OnceLock<bool> = OnceLock::new();
    *WATCHING.get_or_init(|| {
        // SAFETY: `inotify_init1` creates a new non-inheritable descriptor.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        if fd < 0 {
            tracing::warn!("could not initialize inotify for /dev/snd");
            return false;
        }
        let path = c"/dev/snd";
        // SAFETY: Valid NUL-terminated path and open inotify descriptor.
        let wd = unsafe {
            libc::inotify_add_watch(
                fd,
                path.as_ptr(),
                libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM,
            )
        };
        if wd < 0 {
            // SAFETY: Closes the descriptor created above.
            unsafe { libc::close(fd) };
            tracing::debug!("could not watch /dev/snd for audio hardware changes");
            return false;
        }
        let spawned = std::thread::Builder::new()
            .name("endu-audio-watch".into())
            .spawn(move || {
                let mut buffer = [0u8; 4096];
                loop {
                    // SAFETY: Blocks until an inotify event arrives; zero polling.
                    let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
                    if n <= 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    crate::audio::hardware_changed();
                }
                // SAFETY: Releases the inotify descriptor on exit.
                unsafe { libc::close(fd) };
            });
        if spawned.is_err() {
            // SAFETY: Closes the descriptor if the thread failed to spawn.
            unsafe { libc::close(fd) };
            return false;
        }
        true
    })
}

pub fn input_transport(device: &cpal::Device) -> InputTransport {
    use cpal::traits::DeviceTrait;
    let Ok(description) = device.description() else {
        return InputTransport::Other;
    };
    classify_audio_device(description.name())
}
