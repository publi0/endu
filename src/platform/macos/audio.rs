//! CoreAudio specifics for microphone capture: the capture clock, device
//! change notifications and how an input is connected.

use std::sync::OnceLock;

use cpal::Device;
use cpal::traits::DeviceTrait;

use crate::audio::InputTransport;
pub(crate) use crate::microphone::default_input_choices as input_choices;
pub(crate) use crate::microphone::name_only_selection_id as input_selection_id;
pub(crate) use crate::microphone::unchanged_input_label as input_label;

/// `mach_absolute_time` in nanoseconds: the clock CoreAudio stream
/// timestamps and CGEvent timestamps use.
pub fn clock_nanos() -> u64 {
    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
    }
    // SAFETY: a pure read of the monotonic tick counter.
    let ticks = unsafe { mach_absolute_time() };
    let Some((numerator, denominator)) = mach_timebase() else {
        return 0;
    };
    scale_mach_ticks(ticks, numerator, denominator)
}

fn scale_mach_ticks(ticks: u64, numerator: u32, denominator: u32) -> u64 {
    let nanos = u128::from(ticks) * u128::from(numerator) / u128::from(denominator);
    u64::try_from(nanos).unwrap_or(u64::MAX)
}

fn mach_timebase() -> Option<(u32, u32)> {
    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    }

    static TIMEBASE: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    *TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
        let status = unsafe { mach_timebase_info(&mut info) };
        (status == 0 && info.denom != 0).then_some((info.numer, info.denom))
    })
}

static HARDWARE_WATCHING: OnceLock<bool> = OnceLock::new();

/// Listens for CoreAudio device-list and default-input changes once per
/// process.
pub fn watch_hardware_changes() -> bool {
    *HARDWARE_WATCHING.get_or_init(|| {
        use objc2_core_audio::{
            AudioObjectAddPropertyListener, AudioObjectID, AudioObjectPropertyAddress,
            kAudioHardwarePropertyDefaultInputDevice, kAudioHardwarePropertyDevices,
            kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
            kAudioObjectSystemObject,
        };
        use std::ffi::c_void;
        use std::ptr::NonNull;

        unsafe extern "C-unwind" fn on_hardware_change(
            _object_id: AudioObjectID,
            _num_addresses: u32,
            _addresses: NonNull<AudioObjectPropertyAddress>,
            _client_data: *mut c_void,
        ) -> i32 {
            crate::audio::hardware_changed();
            0
        }

        let mut ok = true;
        for selector in [
            kAudioHardwarePropertyDevices,
            kAudioHardwarePropertyDefaultInputDevice,
        ] {
            let mut address = AudioObjectPropertyAddress {
                mSelector: selector,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain,
            };
            // SAFETY: Process-lifetime CoreAudio property listener whose
            // callback only increments an atomic counter.
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    kAudioObjectSystemObject as AudioObjectID,
                    NonNull::from(&mut address),
                    Some(on_hardware_change),
                    std::ptr::null_mut(),
                )
            };
            if status != 0 {
                tracing::warn!(
                    status,
                    selector,
                    "could not register CoreAudio device listener"
                );
                ok = false;
            }
        }
        ok
    })
}

/// How a CoreAudio input connects, from its transport type and data source.
pub fn input_transport(device: &Device) -> InputTransport {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use objc2_core_audio::{
        AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
        AudioObjectPropertySelector, kAudioDevicePropertyTransportType,
        kAudioDeviceTransportTypeAggregate, kAudioDeviceTransportTypeBluetooth,
        kAudioDeviceTransportTypeBluetoothLE, kAudioDeviceTransportTypeBuiltIn,
        kAudioDeviceTransportTypeVirtual, kAudioHardwarePropertyTranslateUIDToDevice,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    };
    use objc2_core_foundation::CFString;

    /// `kAudioDevicePropertyDataSource` and `kAudioObjectPropertyScopeInput`.
    const DATA_SOURCE_SELECTOR: u32 = u32::from_be_bytes(*b"ssrc");
    const INPUT_SCOPE: u32 = u32::from_be_bytes(*b"inpt");

    fn read_u32(
        object: AudioObjectID,
        selector: AudioObjectPropertySelector,
        scope: u32,
        qualifier: Option<NonNull<c_void>>,
        qualifier_size: u32,
    ) -> Option<u32> {
        let mut address = AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: scope,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut value = 0_u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                NonNull::from(&mut address),
                qualifier_size,
                qualifier.map_or(std::ptr::null(), |qualifier| qualifier.as_ptr()),
                NonNull::from(&mut size),
                NonNull::from(&mut value).cast(),
            )
        };
        (status == 0 && size as usize == std::mem::size_of::<u32>()).then_some(value)
    }

    let Ok(id) = device.id() else {
        return InputTransport::Other;
    };
    let uid = CFString::from_str(id.id());
    let uid_ref: *const CFString = &*uid;
    let Some(device_id) = read_u32(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyTranslateUIDToDevice,
        kAudioObjectPropertyScopeGlobal,
        Some(NonNull::from(&uid_ref).cast()),
        std::mem::size_of::<*const CFString>() as u32,
    )
    .filter(|device_id| *device_id != 0) else {
        return InputTransport::Other;
    };
    match read_u32(
        device_id,
        kAudioDevicePropertyTransportType,
        kAudioObjectPropertyScopeGlobal,
        None,
        0,
    ) {
        Some(transport) if transport == kAudioDeviceTransportTypeBuiltIn => {
            let data_source = read_u32(device_id, DATA_SOURCE_SELECTOR, INPUT_SCOPE, None, 0);
            // A headphone-jack microphone is built in but stays on with the
            // lid closed.
            if crate::platform::clamshell::is_lid_switched_microphone(id.id(), data_source) {
                InputTransport::BuiltIn
            } else {
                InputTransport::Other
            }
        }
        Some(transport)
            if transport == kAudioDeviceTransportTypeBluetooth
                || transport == kAudioDeviceTransportTypeBluetoothLE =>
        {
            InputTransport::Bluetooth
        }
        Some(transport)
            if transport == kAudioDeviceTransportTypeVirtual
                || transport == kAudioDeviceTransportTypeAggregate =>
        {
            InputTransport::Virtual
        }
        _ => InputTransport::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mach_event_ticks_are_converted_to_nanoseconds() {
        assert_eq!(scale_mach_ticks(72_000_000, 125, 3), 3_000_000_000);
        assert_eq!(scale_mach_ticks(3_000_000_000, 1, 1), 3_000_000_000);
    }
}
