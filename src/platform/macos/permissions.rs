//! macOS privacy permissions: Microphone (AVFoundation), Input Monitoring
//! (IOHID) and Accessibility (event posting).

use std::process::Command;

use block2::RcBlock;
use objc2::msg_send;
use objc2::runtime::{AnyClass, Bool};
use objc2_foundation::NSString;

use crate::onboarding::PermissionState;

pub fn microphone() -> PermissionState {
    microphone_state()
}

pub fn input_monitoring() -> PermissionState {
    settings(input_monitoring_granted())
}

pub fn accessibility() -> PermissionState {
    settings(accessibility_granted())
}

pub fn request_microphone() {
    let Some(class) = AnyClass::get(c"AVCaptureDevice") else {
        tracing::error!("AVCaptureDevice is unavailable");
        return;
    };
    let handler = RcBlock::new(|granted: Bool| {
        tracing::info!(
            granted = granted.as_bool(),
            "microphone permission request finished"
        );
    });
    unsafe {
        let _: () = msg_send![
            class,
            requestAccessForMediaType: &*AVMediaTypeAudio,
            completionHandler: &*handler
        ];
    }
}

pub fn open_permission_settings(permission: &str) {
    let pane = match permission {
        "microphone" => "Privacy_Microphone",
        "input" => "Privacy_ListenEvent",
        "accessibility" => "Privacy_Accessibility",
        _ => "Privacy",
    };
    match Command::new("/usr/bin/open")
        .arg(format!(
            "x-apple.systempreferences:com.apple.preference.security?{pane}"
        ))
        .spawn()
    {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => {
            tracing::error!(%error, "could not open Privacy & Security settings");
        }
    }
}

fn microphone_state() -> PermissionState {
    let Some(class) = AnyClass::get(c"AVCaptureDevice") else {
        return PermissionState::NeedsRequest;
    };
    let status: isize =
        unsafe { msg_send![class, authorizationStatusForMediaType: &*AVMediaTypeAudio] };
    microphone_authorization_state(status)
}

const fn settings(value: bool) -> PermissionState {
    if value {
        PermissionState::Ready
    } else {
        PermissionState::NeedsSettings
    }
}

const fn microphone_authorization_state(status: isize) -> PermissionState {
    match status {
        0 => PermissionState::NeedsRequest,
        3 => PermissionState::Ready,
        _ => PermissionState::NeedsSettings,
    }
}

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVMediaTypeAudio: *const NSString;
}

/// The CoreGraphics preflights keep answering "denied" for the life of the
/// process after the user grants access in System Settings, which forced a
/// relaunch. The Accessibility and IOHID checks read the current grant.
fn accessibility_granted() -> bool {
    AXIsProcessTrusted() || CGPreflightPostEventAccess()
}

fn input_monitoring_granted() -> bool {
    const LISTEN_EVENT: u32 = 1;
    const GRANTED: u32 = 0;
    IOHIDCheckAccess(LISTEN_EVENT) == GRANTED || CGPreflightListenEventAccess()
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    safe fn CGPreflightListenEventAccess() -> bool;
    safe fn CGPreflightPostEventAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    safe fn AXIsProcessTrusted() -> bool;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    safe fn IOHIDCheckAccess(request: u32) -> u32;
}

/// macOS asks the user to grant Input Monitoring and Accessibility.
pub const SYSTEM_GRANTS: bool = true;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_microphone_permission_requires_system_settings() {
        assert_eq!(
            microphone_authorization_state(0),
            PermissionState::NeedsRequest
        );
        assert_eq!(
            microphone_authorization_state(2),
            PermissionState::NeedsSettings
        );
        assert_eq!(microphone_authorization_state(3), PermissionState::Ready);
    }
}
