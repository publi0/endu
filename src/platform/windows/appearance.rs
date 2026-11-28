//! Light and dark appearance on Windows.

use super::util;

/// GPUI follows the system theme on Windows; an explicit choice applies to
/// Endu's own window through the theme tokens.
pub fn set_application_appearance(_dark: Option<bool>) {}

/// The "Choose your app mode" setting.
pub fn system_is_dark() -> bool {
    util::user_dword(
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
    ) == Some(0)
}
