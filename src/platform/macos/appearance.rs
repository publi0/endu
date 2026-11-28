//! The application-wide light/dark override and the system appearance.

/// Overrides the application's appearance: `Some(true)` dark, `Some(false)`
/// light, `None` follows the system. Must run on the main thread; elsewhere it
/// does nothing.
pub fn set_application_appearance(dark: Option<bool>) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    };
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return;
    };
    let name = dark.map(|dark| {
        // SAFETY: AppKit's appearance names are immutable framework constants.
        if dark {
            unsafe { NSAppearanceNameDarkAqua }
        } else {
            unsafe { NSAppearanceNameAqua }
        }
    });
    let appearance = name.and_then(NSAppearance::appearanceNamed);
    NSApplication::sharedApplication(mtm).setAppearance(appearance.as_deref());
}

/// The system-wide appearance, independent of Endu's own override. The global
/// `AppleInterfaceStyle` default is "Dark" in dark mode and absent otherwise,
/// including while macOS switches automatically.
pub fn system_is_dark() -> bool {
    use objc2_foundation::{NSString, NSUserDefaults};
    NSUserDefaults::standardUserDefaults()
        .stringForKey(&NSString::from_str("AppleInterfaceStyle"))
        .is_some_and(|style| style.to_string().eq_ignore_ascii_case("dark"))
}
