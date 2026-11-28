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
