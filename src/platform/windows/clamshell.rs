//! A laptop's lid on Windows, from the lid-switch power setting. The system
//! reports the current state as soon as Endu subscribes and every change
//! after; computers without a lid never report and read open.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, POWERBROADCAST_SETTING, PowerSettingRegisterNotification,
};
use windows::Win32::System::SystemServices::GUID_LIDSWITCH_STATE_CHANGE;
use windows::Win32::UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE};

use crate::clamshell::notify_change;

const UNKNOWN: u8 = 0;
const OPEN: u8 = 1;
const CLOSED: u8 = 2;

static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);

/// Whether the lid is closed, as the last notification said.
pub fn closed() -> bool {
    watch();
    STATE.load(Ordering::Acquire) == CLOSED
}

unsafe extern "system" fn on_setting(
    _context: *const core::ffi::c_void,
    kind: u32,
    setting: *const core::ffi::c_void,
) -> u32 {
    if kind != PBT_POWERSETTINGCHANGE || setting.is_null() {
        return 0;
    }
    // SAFETY: For this notification `setting` is a POWERBROADCAST_SETTING
    // followed by `DataLength` bytes of data.
    let state = unsafe {
        let setting = &*setting.cast::<POWERBROADCAST_SETTING>();
        if setting.PowerSetting != GUID_LIDSWITCH_STATE_CHANGE || setting.DataLength < 4 {
            return 0;
        }
        std::ptr::read_unaligned(setting.Data.as_ptr().cast::<u32>())
    };
    let state = if state == 0 { CLOSED } else { OPEN };
    if STATE.swap(state, Ordering::AcqRel) != state {
        notify_change();
    }
    0
}

/// Subscribes once per process. The callback runs on a system thread and
/// only stores the state and wakes waiting loops.
pub fn watch() {
    struct Parameters(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS);
    // SAFETY: Read-only after initialization; the context pointer is null.
    unsafe impl Sync for Parameters {}
    static WATCHING: OnceLock<()> = OnceLock::new();
    static PARAMETERS: Parameters = Parameters(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(on_setting),
        Context: std::ptr::null_mut(),
    });
    if WATCHING.set(()).is_err() {
        return;
    }
    let mut registration = std::ptr::null_mut();
    // SAFETY: The parameters are static and the registration is kept for the
    // life of the process.
    let status = unsafe {
        PowerSettingRegisterNotification(
            &GUID_LIDSWITCH_STATE_CHANGE,
            DEVICE_NOTIFY_CALLBACK,
            HANDLE((&raw const PARAMETERS.0).cast_mut().cast()),
            &mut registration,
        )
    };
    if status.is_err() {
        tracing::warn!(status = status.0, "could not observe the laptop lid");
    }
}
