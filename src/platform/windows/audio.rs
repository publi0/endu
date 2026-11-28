//! WASAPI specifics for microphone capture: the capture clock and device
//! change notifications.

use std::sync::OnceLock;

use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::{PCWSTR, implement};

use super::util;
use crate::audio::InputTransport;

/// The performance counter in nanoseconds, rounded through 100 ns units
/// exactly as cpal's WASAPI host stamps capture buffers, so input event
/// times and audio times compare without drift.
pub fn clock_nanos() -> u64 {
    static FREQUENCY: OnceLock<u64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut frequency = 0i64;
        // SAFETY: Writes one integer; never fails on XP and later.
        let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
        u64::try_from(frequency).unwrap_or(0)
    });
    let mut counter = 0i64;
    // SAFETY: Writes one integer.
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    qpc_to_nanos(u64::try_from(counter).unwrap_or(0), frequency)
}

fn qpc_to_nanos(counter: u64, frequency: u64) -> u64 {
    if frequency == 0 {
        return 0;
    }
    let units_100ns = u128::from(counter) * 10_000_000 / u128::from(frequency);
    u64::try_from(units_100ns * 100).unwrap_or(u64::MAX)
}

#[implement(IMMNotificationClient)]
struct HardwareWatcher;

impl IMMNotificationClient_Impl for HardwareWatcher_Impl {
    fn OnDeviceStateChanged(
        &self,
        _device: &PCWSTR,
        _state: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        crate::audio::hardware_changed();
        Ok(())
    }

    fn OnDeviceAdded(&self, _device: &PCWSTR) -> windows::core::Result<()> {
        crate::audio::hardware_changed();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device: &PCWSTR) -> windows::core::Result<()> {
        crate::audio::hardware_changed();
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        _device: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == windows::Win32::Media::Audio::eCapture {
            crate::audio::hardware_changed();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _device: &PCWSTR,
        _key: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

static HARDWARE_WATCHING: OnceLock<bool> = OnceLock::new();

/// Listens for endpoint additions, removals, state and default-input
/// changes once per process. The enumerator and client live for the rest of
/// the process: WASAPI calls the client on its own threads.
pub fn watch_hardware_changes() -> bool {
    *HARDWARE_WATCHING.get_or_init(|| {
        util::ensure_com();
        // SAFETY: Standard enumerator creation in the joined apartment.
        let enumerator: windows::core::Result<IMMDeviceEnumerator> =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) };
        let enumerator = match enumerator {
            Ok(enumerator) => enumerator,
            Err(error) => {
                tracing::warn!(%error, "could not watch audio hardware changes");
                return false;
            }
        };
        let client: IMMNotificationClient = HardwareWatcher.into();
        // SAFETY: `client` stays registered and alive for the process.
        if let Err(error) = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
            tracing::warn!(%error, "could not watch audio hardware changes");
            return false;
        }
        std::mem::forget(client);
        std::mem::forget(enumerator);
        true
    })
}

/// Windows does not say how a capture endpoint is attached through cpal;
/// only macOS's lid handling needs to know.
pub fn input_transport(_device: &cpal::Device) -> InputTransport {
    InputTransport::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_ticks_round_through_100_ns_units_like_cpal() {
        assert_eq!(qpc_to_nanos(10_000_000, 10_000_000), 1_000_000_000);
        // 3 ticks at 3 MHz: exactly 1 µs.
        assert_eq!(qpc_to_nanos(3, 3_000_000), 1_000);
        // 1 tick at 3 MHz is 333.3 ns, which cpal reports as 300 ns.
        assert_eq!(qpc_to_nanos(1, 3_000_000), 300);
        assert_eq!(qpc_to_nanos(5, 0), 0);
    }
}
