//! WASAPI specifics for microphone capture: the capture clock, device
//! change notifications and how each endpoint is attached.

use std::sync::OnceLock;

use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IDeviceTopology, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, IPart, MMDeviceEnumerator,
};
use windows::Win32::Media::KernelStreaming::{
    IKsJackDescription, KSJACK_DESCRIPTION, KSNODETYPE_MICROPHONE_ARRAY, ePortConnIntegratedDevice,
    ePortConnUnknown,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage, CoTaskMemFree,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::{Interface, PWSTR};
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
        // Keep the process MTA alive even if the first calling thread exits.
        // SAFETY: Process-lifetime MTA usage cookie; intentionally retained.
        let _ = unsafe { CoIncrementMTAUsage() };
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

/// How a capture endpoint is attached: Bluetooth, virtual, the internal
/// microphone (which a closed lid muffles or switches off), or anything
/// else, including a microphone in the computer's own jack.
pub fn input_transport(device: &cpal::Device) -> InputTransport {
    use cpal::traits::DeviceTrait;
    let Ok(id) = device.id() else {
        return InputTransport::Other;
    };
    endpoint_transport(id.id()).unwrap_or(InputTransport::Other)
}

fn endpoint_transport(endpoint_id: &str) -> windows::core::Result<InputTransport> {
    use super::endpoint_bus::{Bus, classify};
    util::ensure_com();
    let id = util::wide(endpoint_id);
    // SAFETY: COM calls on interfaces owned by this function; the adapter
    // path is freed with the allocator that returned it.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let endpoint = enumerator.GetDevice(PCWSTR(id.as_ptr()))?;
        let topology: IDeviceTopology = endpoint.Activate(CLSCTX_ALL, None)?;
        let connector = topology.GetConnector(0)?;
        let adapter: PWSTR = connector.GetDeviceIdConnectedTo()?;
        let path = adapter.to_string().unwrap_or_default();
        CoTaskMemFree(Some(adapter.0.cast()));
        Ok(match classify(&path) {
            Bus::Bluetooth => InputTransport::Bluetooth,
            Bus::Virtual => InputTransport::Virtual,
            Bus::External => InputTransport::Other,
            Bus::Internal => {
                let part: IPart = connector.GetConnectedTo()?.cast()?;
                if is_integrated_microphone(&part) {
                    InputTransport::BuiltIn
                } else {
                    InputTransport::Other
                }
            }
        })
    }
}

/// Whether the adapter pin behind an endpoint is the built-in microphone
/// rather than a jack: its jack description says integrated, or, without
/// one, the pin is a microphone array.
fn is_integrated_microphone(part: &IPart) -> bool {
    // SAFETY: COM calls on `part`; the jack interface is owned once created.
    unsafe {
        let mut raw = std::ptr::null_mut();
        if part
            .Activate(
                CLSCTX_INPROC_SERVER.0,
                &IKsJackDescription::IID,
                Some(&mut raw),
            )
            .is_ok()
            && !raw.is_null()
        {
            let jacks = IKsJackDescription::from_raw(raw);
            let count = jacks.GetJackCount().unwrap_or(0);
            if count > 0 {
                let mut saw_known_connection = false;
                let mut all_integrated = true;
                for index in 0..count {
                    let mut jack = KSJACK_DESCRIPTION::default();
                    if jacks.GetJackDescription(index, &mut jack).is_err() {
                        all_integrated = false;
                        continue;
                    }
                    if jack.PortConnection != ePortConnUnknown {
                        saw_known_connection = true;
                        if jack.PortConnection != ePortConnIntegratedDevice {
                            all_integrated = false;
                        }
                    }
                }
                if saw_known_connection {
                    return all_integrated;
                }
            }
        }
        part.GetSubType()
            .is_ok_and(|kind| kind == KSNODETYPE_MICROPHONE_ARRAY)
    }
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
