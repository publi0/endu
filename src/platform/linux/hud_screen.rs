//! Connected monitors on Linux, via `xrandr --query`.

use std::process::{Command, Stdio};

use super::parsers::parse_xrandr_monitors;
use crate::hud_settings::MonitorChoice;

pub fn monitors() -> Vec<MonitorChoice> {
    let Ok(output) = Command::new("xrandr")
        .arg("--query")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8(output.stdout)
        .map(|text| parse_xrandr_monitors(&text))
        .unwrap_or_default()
}
