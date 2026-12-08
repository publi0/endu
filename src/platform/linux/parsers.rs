//! Pure parsers for Linux system interfaces (`/proc`, `wpctl`, `pactl`,
//! `xrandr`, XDG autostart `.desktop` files, appearance portals, X11
//! properties). Tested on macOS as well via `linux_pure`.

use crate::audio::InputTransport;
use crate::hud_settings::{MonitorChoice, MonitorId};

/// Parses `/proc/acpi/button/lid/*/state` content (e.g. `"state:      closed\n"`).
pub fn parse_lid_closed(content: &str) -> Option<bool> {
    let value = content
        .lines()
        .find_map(|line| line.split_once(':').map(|(_, rhs)| rhs.trim()))?;
    if value.eq_ignore_ascii_case("closed") {
        Some(true)
    } else if value.eq_ignore_ascii_case("open") {
        Some(false)
    } else {
        None
    }
}

/// Classifies a Linux ALSA/PipeWire/PulseAudio capture device name.
pub fn classify_audio_device(name: &str) -> InputTransport {
    let lower = name.to_ascii_lowercase();
    if lower.contains("bluez") || lower.contains("bluetooth") || lower.contains("handsfree") {
        return InputTransport::Bluetooth;
    }
    if lower.contains("monitor")
        || lower.contains("loopback")
        || lower.contains("null")
        || lower.contains("virtual")
        || lower.contains("easy effects")
        || lower.contains("easyeffects")
    {
        return InputTransport::Virtual;
    }
    if lower.contains("internal")
        || lower.contains("built-in")
        || lower.contains("builtin")
        || lower.contains("digital microphone")
        || lower.contains("dmic")
        || lower.contains("sof-hda")
        || lower.contains("acp")
    {
        return InputTransport::BuiltIn;
    }
    InputTransport::Other
}

/// Parses `wpctl get-volume @DEFAULT_AUDIO_SINK@` output:
/// `"Volume: 0.45"` or `"Volume: 0.45 [MUTED]"`.
pub fn parse_wpctl_volume(output: &str) -> Option<(f32, bool)> {
    let rest = output.trim().strip_prefix("Volume:")?.trim();
    let number = rest.split_whitespace().next()?;
    let volume: f32 = number.parse().ok()?;
    let muted = rest.contains("[MUTED]");
    Some((volume.clamp(0.0, 1.5), muted))
}

/// Parses `pactl get-sink-volume <sink>` output, averaging channel percentages.
/// Example: `"Volume: front-left: 32768 /  50% / -18.06 dB,   front-right: 32768 /  50% / -18.06 dB"`
pub fn parse_pactl_volume(output: &str) -> Option<f32> {
    let mut sum = 0.0_f32;
    let mut count = 0usize;
    for token in output.split_whitespace() {
        if let Some(percent) = token.strip_suffix('%')
            && let Ok(value) = percent.parse::<f32>()
        {
            sum += value / 100.0;
            count += 1;
        }
    }
    (count > 0).then_some((sum / count as f32).clamp(0.0, 1.5))
}

/// Parses `pactl get-sink-mute <sink>` output (`"Mute: yes"` / `"Mute: no"`).
pub fn parse_pactl_mute(output: &str) -> Option<bool> {
    let value = output.trim().strip_prefix("Mute:")?.trim();
    if value.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if value.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

/// Deterministic 128-bit monitor identifier derived from an output name such
/// as `"DP-1"`.
pub fn monitor_id_for_output(name: &str) -> MonitorId {
    let mut hi: u64 = 0xcbf2_9ce4_8422_2325;
    let mut lo: u64 = 0x8422_2325_cbf2_9ce4;
    for byte in name.as_bytes() {
        hi ^= u64::from(*byte);
        hi = hi.wrapping_mul(0x0000_0100_0000_01b3);
        lo ^= u64::from(*byte).wrapping_add(0x9e);
        lo = lo.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&hi.to_be_bytes());
    bytes[8..].copy_from_slice(&lo.to_be_bytes());
    MonitorId::from_bytes(bytes)
}

/// Parses `xrandr --query` connected outputs into `MonitorChoice` entries.
pub fn parse_xrandr_monitors(output: &str) -> Vec<MonitorChoice> {
    let mut monitors = Vec::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if parts.next() != Some("connected") {
            continue;
        }
        let primary = parts.next() == Some("primary");
        let label = if primary {
            format!("{name} (Primary)")
        } else {
            name.to_owned()
        };
        monitors.push(MonitorChoice {
            id: monitor_id_for_output(name),
            name: label,
        });
    }
    monitors
}

/// Parses `xprop -root _NET_ACTIVE_WINDOW` (`"... window id # 0x3a00004"`) into
/// the hexadecimal window ID string.
pub fn parse_xprop_window_id(output: &str) -> Option<String> {
    let hex = output.split('#').nth(1)?.split(',').next()?.trim();
    if !hex.starts_with("0x") || hex == "0x0" {
        return None;
    }
    Some(hex.to_owned())
}

/// Parses `xprop -id <win> _NET_WM_PID` (`"_NET_WM_PID(CARDINAL) = 12345"`).
pub fn parse_xprop_pid(output: &str) -> Option<i32> {
    output
        .split('=')
        .nth(1)?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|pid| *pid > 0)
}

/// Parses XDG portal `color-scheme` (`<<uint32 1>>` / `uint32 1`) or
/// `gsettings` (`'prefer-dark'`).
pub fn parse_dark_scheme(output: &str) -> Option<bool> {
    let lower = output.to_ascii_lowercase();
    if lower.contains("prefer-dark") || lower.contains("uint32 1") {
        return Some(true);
    }
    if lower.contains("prefer-light")
        || lower.contains("default")
        || lower.contains("uint32 2")
        || lower.contains("uint32 0")
    {
        return Some(false);
    }
    None
}

/// Builds an XDG Autostart `.desktop` entry pointing at `executable`.
pub fn format_autostart_desktop(executable: &str) -> String {
    let escaped = executable.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Endu\n\
         Comment=Dictation through your speech providers\n\
         Exec=\"{escaped}\"\n\
         Terminal=false\n\
         Categories=Utility;Audio;\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// Checks whether an existing `.desktop` autostart entry is enabled for
/// `executable`.
pub fn autostart_desktop_enabled(content: &str, executable: &str) -> bool {
    let mut exec_matches = false;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            let value = value.trim();
            if key == "Hidden" && value.eq_ignore_ascii_case("true") {
                return false;
            }
            if key == "X-GNOME-Autostart-enabled" && value.eq_ignore_ascii_case("false") {
                return false;
            }
            if key == "Exec" {
                let unquoted = value.trim_matches('"').replace("\\\"", "\"");
                exec_matches = unquoted == executable;
            }
        }
    }
    exec_matches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_acpi_lid_state() {
        assert_eq!(parse_lid_closed("state:      closed\n"), Some(true));
        assert_eq!(parse_lid_closed("state:      open\n"), Some(false));
        assert_eq!(parse_lid_closed("invalid"), None);
    }

    #[test]
    fn classifies_linux_audio_devices() {
        assert_eq!(
            classify_audio_device("bluez_input.AA_BB_CC.handsfree"),
            InputTransport::Bluetooth
        );
        assert_eq!(
            classify_audio_device("Monitor of Built-in Audio Analog Stereo"),
            InputTransport::Virtual
        );
        assert_eq!(
            classify_audio_device("sof-hda-dsp Digital Microphone"),
            InputTransport::BuiltIn
        );
        assert_eq!(
            classify_audio_device("Blue Yeti Stereo Microphone"),
            InputTransport::Other
        );
    }

    #[test]
    fn parses_wpctl_and_pactl_volume_outputs() {
        assert_eq!(parse_wpctl_volume("Volume: 0.65\n"), Some((0.65, false)));
        assert_eq!(
            parse_wpctl_volume("Volume: 0.40 [MUTED]\n"),
            Some((0.40, true))
        );
        assert_eq!(
            parse_pactl_volume(
                "Volume: front-left: 32768 /  50% / -18.06 dB,   front-right: 45875 /  70% / -9.00 dB"
            ),
            Some(0.6)
        );
        assert_eq!(parse_pactl_mute("Mute: yes\n"), Some(true));
        assert_eq!(parse_pactl_mute("Mute: no\n"), Some(false));
    }

    #[test]
    fn parses_xrandr_and_xprop_outputs() {
        let xrandr = "\
Screen 0: minimum 8 x 8, current 3840 x 1080
DP-1 connected primary 1920x1080+0+0 (normal) 527mm x 296mm
HDMI-1 disconnected (normal)
eDP-1 connected 1920x1080+1920+0 (normal) 309mm x 174mm";
        let monitors = parse_xrandr_monitors(xrandr);
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].id, monitor_id_for_output("DP-1"));
        assert_eq!(monitors[0].name, "DP-1 (Primary)");
        assert_eq!(monitors[1].id, monitor_id_for_output("eDP-1"));
        assert_eq!(monitors[1].name, "eDP-1");
        assert_ne!(monitors[0].id, monitors[1].id);

        assert_eq!(
            parse_xprop_window_id("_NET_ACTIVE_WINDOW(WINDOW): window id # 0x3a00004\n"),
            Some("0x3a00004".into())
        );
        assert_eq!(
            parse_xprop_window_id("_NET_ACTIVE_WINDOW(WINDOW): window id # 0x0\n"),
            None
        );
        assert_eq!(
            parse_xprop_pid("_NET_WM_PID(CARDINAL) = 4219\n"),
            Some(4219)
        );
    }

    #[test]
    fn parses_dark_scheme_and_autostart_desktop() {
        assert_eq!(parse_dark_scheme("(<uint32 1>,)"), Some(true));
        assert_eq!(parse_dark_scheme("'prefer-dark'\n"), Some(true));
        assert_eq!(parse_dark_scheme("'default'\n"), Some(false));

        let desktop = format_autostart_desktop("/home/user/.local/bin/endu");
        assert!(autostart_desktop_enabled(
            &desktop,
            "/home/user/.local/bin/endu"
        ));
        assert!(!autostart_desktop_enabled(&desktop, "/usr/local/bin/endu"));
        assert!(!autostart_desktop_enabled(
            &format!("{desktop}Hidden=true\n"),
            "/home/user/.local/bin/endu"
        ));
    }
}
