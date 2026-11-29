//! The monitor the HUD and the paste notice appear on, by the HUD's screen
//! preference. Reads geometry only.

use std::collections::HashMap;

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    EDD_GET_DEVICE_INTERFACE_NAME, GetCursorPos, GetForegroundWindow,
};
use windows::core::{BOOL, PCWSTR};

use super::util::from_wide;
use crate::hud_settings::{HudPreferences, HudScreen, MonitorChoice, MonitorId};

/// A monitor's work area (without the taskbar), in physical pixels, and its
/// scale relative to 96 DPI.
pub struct ResolvedScreen {
    pub work_area: RECT,
    pub scale: f32,
}

struct Monitor {
    handle: HMONITOR,
    device: String,
    work_area: RECT,
}

fn all_monitors() -> Vec<Monitor> {
    unsafe extern "system" fn visit(
        handle: HMONITOR,
        _dc: HDC,
        _rect: *mut RECT,
        found: LPARAM,
    ) -> BOOL {
        // SAFETY: `found` points to the vector below for this call only.
        let monitors = unsafe { &mut *(found.0 as *mut Vec<Monitor>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `info` is sized for the extended structure.
        if unsafe { GetMonitorInfoW(handle, (&raw mut info).cast::<MONITORINFO>()) }.as_bool() {
            monitors.push(Monitor {
                handle,
                device: from_wide(&info.szDevice),
                work_area: info.monitorInfo.rcWork,
            });
        }
        BOOL::from(true)
    }
    let mut monitors = Vec::new();
    // SAFETY: The callback runs only during this call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(visit),
            LPARAM((&raw mut monitors) as isize),
        )
    };
    monitors
}

/// The monitor attached to an adapter output such as `\\.\DISPLAY1`.
fn monitor_device(adapter_output: &str) -> Option<DISPLAY_DEVICEW> {
    let name = super::util::wide(adapter_output);
    let mut device = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: `device` is sized for the call.
    unsafe {
        EnumDisplayDevicesW(
            PCWSTR(name.as_ptr()),
            0,
            &mut device,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
    }
    .as_bool()
    .then_some(device)
}

/// 128 bits of FNV-1a over the monitor's device interface path, which stays
/// the same across reboots and reconnection; the adapter output name
/// (`\\.\DISPLAY2`) does not.
fn stable_id(text: &str) -> MonitorId {
    let hash = |seed: u64| {
        text.bytes().fold(seed, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3)
        })
    };
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&hash(0xCBF2_9CE4_8422_2325).to_le_bytes());
    bytes[8..].copy_from_slice(&hash(0x6C62_272E_07BB_0142).to_le_bytes());
    MonitorId::from_bytes(bytes)
}

fn identity(monitor: &Monitor) -> (MonitorId, String) {
    match monitor_device(&monitor.device) {
        Some(device) => {
            let path = from_wide(&device.DeviceID);
            let name = from_wide(&device.DeviceString);
            (
                stable_id(if path.is_empty() {
                    &monitor.device
                } else {
                    &path
                }),
                if name.is_empty() {
                    monitor.device.clone()
                } else {
                    name
                },
            )
        }
        None => (stable_id(&monitor.device), monitor.device.clone()),
    }
}

pub fn monitors() -> Vec<MonitorChoice> {
    let names = friendly_names();
    all_monitors()
        .iter()
        .map(|monitor| {
            let (id, fallback) = identity(monitor);
            let name = names.get(&monitor.device).cloned().unwrap_or(fallback);
            MonitorChoice { id, name }
        })
        .collect()
}

/// The names Windows Settings shows, from each display's EDID, by adapter
/// output (`\\.\DISPLAY1`). A laptop panel often has none and reads as the
/// built-in display.
fn friendly_names() -> HashMap<String, String> {
    let mut names = HashMap::new();
    let mut paths = Vec::new();
    let mut path_count = 0u32;
    // SAFETY: Sizes, then fills, buffers of the sizes reported; retries if
    // the display topology changed between the two calls.
    unsafe {
        let mut queried = false;
        for _ in 0..3 {
            let mut mode_count = 0u32;
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
                .is_err()
            {
                return names;
            }
            paths.resize(path_count as usize, DISPLAYCONFIG_PATH_INFO::default());
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
            let status = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            );
            if status.is_ok() {
                queried = true;
                break;
            }
            if status != ERROR_INSUFFICIENT_BUFFER {
                return names;
            }
        }
        if !queried {
            return names;
        }
        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0
                || DisplayConfigGetDeviceInfo(&mut target.header) != 0
            {
                continue;
            }
            let name = from_wide(&target.monitorFriendlyDeviceName);
            let built_in = [
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
                DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
            ]
            .contains(&target.outputTechnology);
            let name = if built_in {
                crate::i18n::t("Built-in display").to_owned()
            } else if name.is_empty() {
                continue;
            } else {
                name
            };
            names.insert(from_wide(&source.viewGdiDeviceName), name);
        }
    }
    names
}

fn scale_of(monitor: HMONITOR) -> f32 {
    let (mut x, mut y) = (96u32, 96u32);
    // SAFETY: Writes two integers.
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) };
    (x.max(48) as f32) / 96.0
}

pub fn resolve(preferences: HudPreferences) -> Option<ResolvedScreen> {
    let monitors = all_monitors();
    let fixed = (preferences.screen == HudScreen::FixedMonitor)
        .then_some(preferences.fixed_monitor)
        .flatten()
        .and_then(|id| {
            monitors
                .iter()
                .find(|monitor| identity(monitor).0 == id)
                .map(|monitor| monitor.handle)
        });
    let active = (preferences.screen == HudScreen::ActiveWindow)
        .then(|| {
            // SAFETY: Reads the foreground window.
            let window = unsafe { GetForegroundWindow() };
            // SAFETY: Any window handle, even a stale one, maps to a monitor.
            (!window.is_invalid())
                .then(|| unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) })
        })
        .flatten();
    let handle = fixed.or(active).unwrap_or_else(|| {
        let mut pointer = POINT::default();
        // SAFETY: Writes the cursor position.
        let _ = unsafe { GetCursorPos(&mut pointer) };
        // SAFETY: Any point maps to its nearest monitor.
        unsafe { MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST) }
    });
    let monitor = monitors
        .iter()
        .find(|monitor| monitor.handle == handle)
        .or_else(|| monitors.first())?;
    Some(ResolvedScreen {
        work_area: monitor.work_area,
        scale: scale_of(monitor.handle),
    })
}

/// The top of a window `window_height` tall whose `content_height` content
/// sits `gap` from the top or bottom of `work_area`, all in physical pixels.
pub fn window_top(
    position: crate::hud_settings::HudPosition,
    work_area: RECT,
    window_height: i32,
    content_height: i32,
    gap: i32,
) -> i32 {
    let margin = (window_height - content_height) / 2;
    let gap = gap.clamp(
        0,
        (work_area.bottom - work_area.top - content_height).max(0),
    );
    match position {
        crate::hud_settings::HudPosition::Top => work_area.top + gap - margin,
        crate::hud_settings::HudPosition::Bottom => work_area.bottom - gap + margin - window_height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hud_settings::HudPosition;

    #[test]
    fn content_sits_the_gap_from_the_chosen_edge() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        // A 64 px window around 16 px of content: 24 px of margin each side.
        assert_eq!(window_top(HudPosition::Top, work, 64, 16, 10), 10 - 24);
        assert_eq!(
            window_top(HudPosition::Bottom, work, 64, 16, 10) + 64 - 24,
            1040 - 10
        );
    }

    #[test]
    fn monitor_ids_are_stable_and_distinct() {
        assert_eq!(stable_id("a"), stable_id("a"));
        assert_ne!(stable_id(r"\\?\DISPLAY#A"), stable_id(r"\\?\DISPLAY#B"));
    }
}
