//! A laptop's lid state, for microphone selection.
//!
//! With a MacBook's lid closed the internal microphone is switched off in
//! hardware, yet CoreAudio still lists it, often as the default input, so
//! capturing from it records silence; on Windows laptops it is switched off
//! or muffled under the lid. A microphone in the headphone jack stays on.
//!
//! The platform reads the state whenever an input is resolved, never on the
//! capture or shortcut threads, and calls [`notify_change`] when the lid
//! opens or closes, so the audio owner and the Microphone pane resolve again
//! without polling. Computers without a lid read open.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

pub use crate::platform::clamshell::{closed, watch};

/// The message reported to the user when nothing but the internal
/// microphone is listed and the lid is closed. Compared by the Microphone
/// pane, which translates it at display.
pub const LID_CLOSED_ERROR: &str = "the built-in microphone is off while the lid is closed";

static GENERATION: AtomicU64 = AtomicU64::new(0);
static NEXT_WAKE_ID: AtomicU64 = AtomicU64::new(1);
type WakeCallback = Box<dyn Fn() + Send + Sync>;
static WAKES: LazyLock<Mutex<Vec<(u64, WakeCallback)>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Unregisters a lid-change wake callback on drop.
pub struct WakeGuard(u64);

impl Drop for WakeGuard {
    fn drop(&mut self) {
        WAKES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|(id, _)| *id != self.0);
    }
}

/// Registers a lightweight, non-blocking callback invoked whenever the lid
/// opens or closes so sleeping loops wake immediately from backoff.
pub fn on_change(callback: impl Fn() + Send + Sync + 'static) -> WakeGuard {
    let id = NEXT_WAKE_ID.fetch_add(1, Ordering::Relaxed);
    WAKES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((id, Box::new(callback)));
    WakeGuard(id)
}

/// Called by the platform when the lid opens or closes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn notify_change() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    let wakes = WAKES.lock().unwrap_or_else(|error| error.into_inner());
    for (_, callback) in wakes.iter() {
        callback();
    }
}

/// Advances each time the lid opens or closes.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}
