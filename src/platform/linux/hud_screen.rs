//! Connected monitors on Linux (Wayland via `hyprctl`/`wlr-randr`, X11 via
//! `xrandr --query`).

use super::parsers::{parse_hyprctl_monitors, parse_wlr_randr_monitors, parse_xrandr_monitors};
use super::util::{IPC_TIMEOUT, is_wayland, run_output};
use crate::hud_settings::MonitorChoice;

pub fn monitors() -> Vec<MonitorChoice> {
    if is_wayland() {
        if let Some(output) = run_output("hyprctl", &["monitors", "-j"], None, IPC_TIMEOUT)
            && output.status.success()
            && let Ok(text) = String::from_utf8(output.stdout)
        {
            let found = parse_hyprctl_monitors(&text);
            if !found.is_empty() {
                return found;
            }
        }
        if let Some(output) = run_output("wlr-randr", &[], None, IPC_TIMEOUT)
            && output.status.success()
            && let Ok(text) = String::from_utf8(output.stdout)
        {
            let found = parse_wlr_randr_monitors(&text);
            if !found.is_empty() {
                return found;
            }
        }
    }
    let Some(output) = run_output("xrandr", &["--query"], None, IPC_TIMEOUT) else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8(output.stdout)
        .map(|text| parse_xrandr_monitors(&text))
        .unwrap_or_default()
}
