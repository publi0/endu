//! System appearance on Linux via the XDG Desktop Portal, GNOME settings, or
//! `GTK_THEME`.

use super::parsers::parse_dark_scheme;
use super::util::{IPC_TIMEOUT, run_output};

pub fn set_application_appearance(_dark: Option<bool>) {}

/// Reads the user's dark-mode preference without blocking on missing daemons.
pub fn system_is_dark() -> bool {
    if let Some(dark) = query_portal_color_scheme() {
        return dark;
    }
    if let Some(dark) = query_gsettings_color_scheme() {
        return dark;
    }
    std::env::var("GTK_THEME")
        .ok()
        .is_some_and(|theme| theme.to_ascii_lowercase().contains("dark"))
}

fn query_portal_color_scheme() -> Option<bool> {
    let output = run_output(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.freedesktop.appearance",
            "color-scheme",
        ],
        None,
        IPC_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    parse_dark_scheme(&text)
}

fn query_gsettings_color_scheme() -> Option<bool> {
    let output = run_output(
        "gsettings",
        &["get", "org.gnome.desktop.interface", "color-scheme"],
        None,
        IPC_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    parse_dark_scheme(&text)
}
