//! Application-level AppKit calls: Dock policy, hiding and the About panel.

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

/// Shows or hides the Dock icon (regular vs accessory activation policy).
pub fn set_dock_icon_visible(visible: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::warn!("Dock icon visibility must be changed on the main thread");
        return;
    };
    let application = NSApplication::sharedApplication(mtm);
    let policy = if visible {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    };
    if !application.setActivationPolicy(policy) {
        tracing::warn!(visible, "could not change Dock icon visibility");
    }
}

pub fn on_main_thread() -> bool {
    MainThreadMarker::new().is_some()
}

pub fn complete_startup_notification() {}

/// Whether the user asked the system to reduce motion.
pub fn reduce_motion() -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

/// A small string preference in the app's user defaults.
pub fn preference(key: &str) -> Option<String> {
    use objc2_foundation::{NSString, NSUserDefaults};
    NSUserDefaults::standardUserDefaults()
        .stringForKey(&NSString::from_str(key))
        .map(|value| value.to_string())
}

pub fn set_preference(key: &str, value: &str) {
    use objc2_foundation::{NSString, NSUserDefaults};
    let value = NSString::from_str(value);
    // SAFETY: both arguments are live NSStrings; NSUserDefaults copies them.
    unsafe {
        NSUserDefaults::standardUserDefaults()
            .setObject_forKey(Some(&value), &NSString::from_str(key))
    };
}

pub fn hide_application() {
    let Some(marker) = MainThreadMarker::new() else {
        tracing::warn!("cannot hide Endu outside the main thread");
        return;
    };
    NSApplication::sharedApplication(marker).hide(None);
}

/// The standard About panel reads the name, version and icon from the bundle.
pub fn show_about_panel() {
    let Some(marker) = MainThreadMarker::new() else {
        tracing::warn!("cannot show the About panel outside the main thread");
        return;
    };
    NSApplication::sharedApplication(marker).orderFrontStandardAboutPanel(None);
}

/// Raises the calling thread to user-initiated QoS, for work the user waits
/// on (transcription).
pub fn prioritize_current_thread() {
    const QOS_CLASS_USER_INITIATED: u32 = 0x19;
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: configures only the calling thread through the public macOS
    // pthread QoS API; relative priority zero is valid for this class.
    let status = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0) };
    if status != 0 {
        tracing::warn!(status, "could not raise dictation transcription QoS");
    }
}

/// macOS programs always write to the terminal that started them.
pub fn attach_parent_console() {}

/// Plays a system alert sound by name ("Basso") at `volume`, without waiting.
pub fn play_alert(sound: &str, volume: f32) {
    use std::process::{Command, Stdio};
    let child = Command::new("/usr/bin/afplay")
        .args([
            "-v",
            &volume.to_string(),
            &format!("/System/Library/Sounds/{sound}.aiff"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Whether the platform has a Dock icon to show or hide.
pub const HAS_DOCK: bool = true;
