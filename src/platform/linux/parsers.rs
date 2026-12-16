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

/// Parses `gdbus call ... Manager.GetSessionByPID` output, e.g.
/// `(objectpath '/org/freedesktop/login1/session/_32',)`.
pub fn parse_object_path(output: &str) -> Option<String> {
    let start = output.find('\'')? + 1;
    let rest = &output[start..];
    let end = rest.find('\'')?;
    let path = &rest[..end];
    (path.starts_with('/') && path.len() > 1).then(|| path.to_owned())
}

/// Parses a `LockedHint` property reply such as `(<true>,)` / `(<false>,)`.
pub fn parse_locked_hint(output: &str) -> Option<bool> {
    if output.contains("true") {
        Some(true)
    } else if output.contains("false") {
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
///
/// Returns `None` for "no preference" (`uint32 0`, `'default'`) so callers on
/// GNOME 40 (RHEL 9) fall through to `gtk-theme` (`'Adwaita-dark'`).
pub fn parse_dark_scheme(output: &str) -> Option<bool> {
    let lower = output.to_ascii_lowercase();
    if lower.contains("prefer-dark") || lower.contains("uint32 1") {
        return Some(true);
    }
    if lower.contains("prefer-light") || lower.contains("uint32 2") {
        return Some(false);
    }
    None
}

/// Strips Linux's trailing `" (deleted)"` suffix from `/proc/self/exe` after an
/// in-place binary replacement so autostart entries stay valid.
pub fn strip_deleted_suffix(path: &str) -> &str {
    path.strip_suffix(" (deleted)").unwrap_or(path)
}

/// Builds an XDG Autostart `.desktop` entry pointing at `executable`, launching
/// minimized into the tray for GNOME session login (`--autostart`).
pub fn format_autostart_desktop(executable: &str) -> String {
    let escaped = executable.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Endu\n\
         Comment=Dictation through your speech providers\n\
         Exec=\"{escaped}\" --autostart\n\
         Icon=endu\n\
         Terminal=false\n\
         StartupNotify=false\n\
         Categories=Utility;Audio;\n\
         X-GNOME-Autostart-enabled=true\n\
         X-GNOME-Autostart-Delay=2\n"
    )
}

/// Extracts the first executable token from a Desktop Entry `Exec=` value,
/// handling both quoted paths (`"/path/with spaces/endu" --autostart`) and
/// unquoted paths (`/usr/local/bin/endu --autostart`).
fn parse_desktop_exec_program(value: &str) -> String {
    let value = value.trim_start();
    if let Some(rest) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        out.push(escaped);
                    }
                }
                '"' => break,
                other => out.push(other),
            }
        }
        return out;
    }
    value.split_whitespace().next().unwrap_or("").to_owned()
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
                exec_matches = parse_desktop_exec_program(value) == executable;
            }
        }
    }
    exec_matches
}

/// Returns `true` for Linux terminal emulators whose default paste shortcut is
/// `Ctrl+Shift+V` rather than `Ctrl+V` (where `Ctrl+V` is quoted-insert).
pub fn is_linux_terminal_app(process_name: &str) -> bool {
    let base = process_name
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "gnome-terminal"
            | "gnome-terminal-server"
            | "gnome-terminal-"
            | "kgx"
            | "ptyxis"
            | "kitty"
            | "alacritty"
            | "wezterm"
            | "wezterm-gui"
            | "konsole"
            | "foot"
            | "footclient"
            | "tilix"
            | "ghostty"
            | "xfce4-terminal"
            | "mate-terminal"
            | "terminator"
            | "lxterminal"
            | "qterminal"
            | "guake"
            | "yakuake"
            | "rio"
            | "contour"
            | "blackbox"
            | "warp-terminal"
    )
}

/// Parses the version token from `endu --version` (e.g. `"voice-control 4.7.7\n"`).
pub fn parse_cli_version_output(output: &str) -> Option<String> {
    let token = output.split_whitespace().last()?.trim();
    let version = token.strip_prefix('v').unwrap_or(token);
    let mut parts = version.split('.');
    let valid = parts.next()?.parse::<u64>().is_ok()
        && parts.next()?.parse::<u64>().is_ok()
        && parts.next()?.parse::<u64>().is_ok()
        && parts.next().is_none();
    valid.then(|| version.to_owned())
}

/// Encodes a freedesktop Startup Notification `remove:` broadcast payload
/// (`remove: ID="<escaped>"\0`) into 20-byte X11 `ClientMessage` chunks.
/// Returns an empty list if `startup_id` is empty or contains only control bytes.
pub fn format_startup_notify_remove_chunks(startup_id: &str) -> Vec<[u8; 20]> {
    let clean: String = startup_id.chars().filter(|c| !c.is_control()).collect();
    if clean.is_empty() {
        return Vec::new();
    }
    let escaped = clean.replace('\\', "\\\\").replace('"', "\\\"");
    let mut bytes = format!("remove: ID=\"{escaped}\"").into_bytes();
    bytes.push(0);
    bytes
        .chunks(20)
        .map(|chunk| {
            let mut buf = [0u8; 20];
            buf[..chunk.len()].copy_from_slice(chunk);
            buf
        })
        .collect()
}

/// Checks whether `keycode` is currently marked pressed in an X11
/// `QueryKeymap` 32-byte bitset.
pub fn x11_keymap_contains(keys: &[u8; 32], keycode: u8) -> bool {
    let byte = usize::from(keycode / 8);
    let bit = keycode % 8;
    (keys[byte] & (1u8 << bit)) != 0
}

/// Finds the X11 keycode whose keysym mapping contains `target_keysym`,
/// preferring an unshifted (column 0) match over shifted levels so layouts
/// never pick an accidental shifted alias.
pub fn find_keycode_in_keysyms(
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: &[u32],
    target_keysym: u32,
) -> Option<u8> {
    if keysyms_per_keycode == 0 {
        return None;
    }
    let count = keysyms.len() / keysyms_per_keycode;
    let mut fallback = None;
    for offset in 0..count {
        let start = offset * keysyms_per_keycode;
        let end = start + keysyms_per_keycode;
        let row = &keysyms[start..end];
        let Some(keycode) = min_keycode.checked_add(u8::try_from(offset).ok()?) else {
            break;
        };
        if row.first() == Some(&target_keysym) {
            return Some(keycode);
        }
        if fallback.is_none() && row.contains(&target_keysym) {
            fallback = Some(keycode);
        }
    }
    fallback
}

/// Parses field 22 (`starttime`) from `/proc/<pid>/stat`, safely handling
/// process names (`comm`) containing spaces or parentheses.
pub fn parse_proc_stat_starttime(stat: &str) -> Option<u64> {
    let after_comm = stat.rsplit_once(')')?.1;
    // Field 3 (`state`) is index 0 after `)`; field 22 (`starttime`) is index 19.
    after_comm.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Parses the numeric object ID from `wpctl inspect @DEFAULT_AUDIO_SINK@`,
/// e.g. `"id 52, type PipeWire:Interface:Node"`.
pub fn parse_wpctl_sink_id(inspect: &str) -> Option<String> {
    let first = inspect.lines().next()?.trim();
    let rest = first.strip_prefix("id ")?;
    let id = rest.split([',', ' ']).next()?.trim();
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_owned())
}

/// Parses `hyprctl monitors -j` JSON output into `MonitorChoice` entries.
pub fn parse_hyprctl_monitors(json: &str) -> Vec<MonitorChoice> {
    let Ok(entries) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?;
            let description = item
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let label = match description {
                Some(desc) => format!("{name} — {desc}"),
                None => name.to_owned(),
            };
            Some(MonitorChoice {
                id: monitor_id_for_output(name),
                name: label,
            })
        })
        .collect()
}

/// Parses `wlr-randr` text output (non-indented lines start with output name).
pub fn parse_wlr_randr_monitors(output: &str) -> Vec<MonitorChoice> {
    let mut monitors = Vec::new();
    for line in output.lines() {
        if line.is_empty() || line.starts_with(char::is_whitespace) {
            continue;
        }
        let Some(name) = line.split_whitespace().next() else {
            continue;
        };
        let description = line
            .split_once('"')
            .and_then(|(_, rest)| rest.rsplit_once('"'))
            .map(|(desc, _)| desc.trim())
            .filter(|s| !s.is_empty());
        let label = match description {
            Some(desc) => format!("{name} — {desc}"),
            None => name.to_owned(),
        };
        monitors.push(MonitorChoice {
            id: monitor_id_for_output(name),
            name: label,
        });
    }
    monitors
}

/// Parses `org.gnome.Mutter.DisplayConfig.GetCurrentState` gdbus output
/// (GNOME 40+ Wayland/X11, including RHEL 9) into `MonitorChoice` entries.
pub fn parse_mutter_monitors(output: &str) -> Vec<MonitorChoice> {
    let mut monitors = Vec::new();
    // Monitor entries look like: `(('DP-1', 'DEL', 'DELL U2723QE', 'SERIAL'), ...)`
    let bytes = output.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'('
            && bytes[i + 1] == b'('
            && bytes[i + 2] == b'\''
            && let Some(tuple_end) = output[i + 2..].find(')')
        {
            let tuple = &output[i + 2..i + 2 + tuple_end];
            let fields: Vec<&str> = tuple
                .split('\'')
                .enumerate()
                .filter_map(|(idx, part)| (idx % 2 == 1).then_some(part))
                .collect();
            if let Some(&connector) = fields.first()
                && !connector.is_empty()
                && connector.contains('-')
                && !monitors
                    .iter()
                    .any(|m: &MonitorChoice| m.id == monitor_id_for_output(connector))
            {
                let product = fields.get(2).copied().unwrap_or("").trim();
                let label = if !product.is_empty() && product != "unknown" {
                    format!("{connector} — {product}")
                } else {
                    connector.to_owned()
                };
                monitors.push(MonitorChoice {
                    id: monitor_id_for_output(connector),
                    name: label,
                });
            }
            i += 2 + tuple_end;
            continue;
        }
        i += 1;
    }
    monitors
}

/// Result of `org.freedesktop.Secret.Service.SearchItems`: whether matching
/// items exist in the unlocked and/or locked collections.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecretSearchResult {
    pub has_unlocked: bool,
    pub has_locked: bool,
}

/// Parses `gdbus` output from `org.freedesktop.Secret.Service.SearchItems`,
/// e.g. `"(@ao [], @ao [])"` or `"(['/org/freedesktop/secrets/collection/login/1'], @ao [])"`.
pub fn parse_secret_search_items(output: &str) -> Option<SecretSearchResult> {
    let first_open = output.find('[')?;
    let first_close = first_open + output[first_open..].find(']')?;
    let rest = &output[first_close + 1..];
    let second_open = rest.find('[')?;
    let second_close = second_open + rest[second_open..].find(']')?;
    let unlocked = &output[first_open + 1..first_close];
    let locked = &rest[second_open + 1..second_close];
    Some(SecretSearchResult {
        has_unlocked: unlocked.contains("/org/freedesktop/secrets"),
        has_locked: locked.contains("/org/freedesktop/secrets"),
    })
}

/// Whether an evdev device name belongs to a virtual injection daemon
/// (`ydotool`, `dotool`, or Endu's own `/dev/uinput` keyboard) that should be
/// ignored to avoid feedback loops.
pub fn is_virtual_input_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "ydotoold virtual device" | "ydotool virtual device" | "endu virtual keyboard"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_acpi_lid_state() {
        assert_eq!(
            parse_object_path("(objectpath '/org/freedesktop/login1/session/_32',)"),
            Some("/org/freedesktop/login1/session/_32".into())
        );
        assert_eq!(parse_object_path("()"), None);
        assert_eq!(parse_locked_hint("(<true>,)"), Some(true));
        assert_eq!(parse_locked_hint("(<false>,)"), Some(false));
        assert_eq!(parse_locked_hint("error"), None);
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
        assert_eq!(parse_dark_scheme("(<uint32 2>,)"), Some(false));
        assert_eq!(parse_dark_scheme("'prefer-light'\n"), Some(false));
        // "No preference" returns None so GNOME 40 falls through to gtk-theme.
        assert_eq!(parse_dark_scheme("(<uint32 0>,)"), None);
        assert_eq!(parse_dark_scheme("'default'\n"), None);

        assert_eq!(
            strip_deleted_suffix("/home/user/.local/bin/endu (deleted)"),
            "/home/user/.local/bin/endu"
        );
        assert_eq!(
            strip_deleted_suffix("/home/user/.local/bin/endu"),
            "/home/user/.local/bin/endu"
        );

        let desktop = format_autostart_desktop("/home/user/.local/bin/endu");
        assert!(desktop.contains("--autostart"));
        assert!(desktop.contains("StartupNotify=false"));
        assert!(desktop.contains("X-GNOME-Autostart-Delay=2"));
        assert!(autostart_desktop_enabled(
            &desktop,
            "/home/user/.local/bin/endu"
        ));
        // Legacy autostart entries without `--autostart` still count as enabled.
        let legacy = "[Desktop Entry]\nExec=\"/home/user/.local/bin/endu\"\nX-GNOME-Autostart-enabled=true\n";
        assert!(autostart_desktop_enabled(
            legacy,
            "/home/user/.local/bin/endu"
        ));
        // Paths containing spaces stay parsed accurately.
        let spaced = format_autostart_desktop("/home/my user/.local/bin/endu");
        assert!(autostart_desktop_enabled(
            &spaced,
            "/home/my user/.local/bin/endu"
        ));
        assert!(!autostart_desktop_enabled(&desktop, "/usr/local/bin/endu"));
        assert!(!autostart_desktop_enabled(
            &format!("{desktop}Hidden=true\n"),
            "/home/user/.local/bin/endu"
        ));
    }

    #[test]
    fn parses_proc_stat_starttime_even_with_parens_in_comm() {
        let stat = "1234 (Web Content (1)) S 100 1234 1234 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 4 0 9876543 1000 50";
        assert_eq!(parse_proc_stat_starttime(stat), Some(9_876_543));
        assert_eq!(parse_proc_stat_starttime("malformed"), None);
    }

    #[test]
    fn x11_keymap_and_keysym_lookup_prefer_unshifted_and_decode_bits() {
        let mut keys = [0u8; 32];
        // Keycode 37 (Ctrl_L): byte 4, bit 5. Keycode 55 (v): byte 6, bit 7.
        keys[4] |= 1 << 5;
        keys[6] |= 1 << 7;
        assert!(x11_keymap_contains(&keys, 37));
        assert!(x11_keymap_contains(&keys, 55));
        assert!(!x11_keymap_contains(&keys, 36));
        assert!(!x11_keymap_contains(&keys, 0));

        // Keycode 8 has target 0x76 in column 1 (shifted), keycode 9 has 0x76 in column 0.
        let keysyms = [0x61, 0x76, 0x76, 0x56];
        assert_eq!(find_keycode_in_keysyms(8, 2, &keysyms, 0x76), Some(9));
        // Falls back to shifted match when no unshifted entry exists.
        assert_eq!(find_keycode_in_keysyms(8, 2, &keysyms, 0x56), Some(9));
        assert_eq!(find_keycode_in_keysyms(8, 2, &keysyms, 0xffff), None);
        assert_eq!(find_keycode_in_keysyms(8, 0, &keysyms, 0x76), None);
    }

    #[test]
    fn formats_startup_notify_remove_chunks_in_20_byte_frames() {
        assert!(format_startup_notify_remove_chunks("").is_empty());
        assert!(format_startup_notify_remove_chunks("\n\r").is_empty());

        let chunks = format_startup_notify_remove_chunks("gnome-shell/endu/1234-0-host_TIME99");
        assert!(chunks.len() >= 2);
        let flattened: Vec<u8> = chunks.into_iter().flatten().collect();
        let nul = flattened.iter().position(|&b| b == 0).unwrap();
        assert_eq!(
            &flattened[..nul],
            b"remove: ID=\"gnome-shell/endu/1234-0-host_TIME99\""
        );
        // Trailing padding bytes after the NUL terminator must all be zero.
        assert!(flattened[nul..].iter().all(|&b| b == 0));

        // Embedded quotes and backslashes are escaped per freedesktop spec.
        let escaped: Vec<u8> = format_startup_notify_remove_chunks(r#"a"b\c"#)
            .into_iter()
            .flatten()
            .collect();
        let nul = escaped.iter().position(|&b| b == 0).unwrap();
        assert_eq!(&escaped[..nul], br#"remove: ID="a\"b\\c""#);
    }

    #[test]
    fn recognizes_linux_terminals_and_cli_version_output() {
        for terminal in [
            "kitty",
            "gnome-terminal-server",
            "gnome-terminal-",
            "/usr/bin/alacritty",
            "wezterm-gui",
            "konsole",
            "ghostty",
            "ptyxis",
            "kgx",
        ] {
            assert!(
                is_linux_terminal_app(terminal),
                "expected {terminal} to use Ctrl+Shift+V"
            );
        }
        for regular in ["firefox", "chrome", "code", "slack", "nautilus", ""] {
            assert!(
                !is_linux_terminal_app(regular),
                "expected {regular} to use Ctrl+V"
            );
        }

        assert_eq!(
            parse_cli_version_output("voice-control 4.7.7\n"),
            Some("4.7.7".into())
        );
        assert_eq!(
            parse_cli_version_output("endu v4.8.0"),
            Some("4.8.0".into())
        );
        assert_eq!(parse_cli_version_output(""), None);
        assert_eq!(parse_cli_version_output("voice-control dev"), None);
    }

    #[test]
    fn parses_wpctl_sink_id_and_wayland_monitors() {
        assert_eq!(
            parse_wpctl_sink_id("id 52, type PipeWire:Interface:Node\n  * node.name = \"alsa\""),
            Some("52".into())
        );
        assert_eq!(parse_wpctl_sink_id("not an id"), None);

        let hypr =
            r#"[{"name":"DP-1","description":"Dell U2723QE"},{"name":"eDP-1","description":""}]"#;
        let hypr_monitors = parse_hyprctl_monitors(hypr);
        assert_eq!(hypr_monitors.len(), 2);
        assert_eq!(hypr_monitors[0].id, monitor_id_for_output("DP-1"));
        assert_eq!(hypr_monitors[0].name, "DP-1 — Dell U2723QE");
        assert_eq!(hypr_monitors[1].name, "eDP-1");

        let wlr =
            "eDP-1 \"BOE 0x095F (eDP-1)\"\n  Physical size: 309x174 mm\nDP-2 \"LG UltraFine\"\n";
        let wlr_monitors = parse_wlr_randr_monitors(wlr);
        assert_eq!(wlr_monitors.len(), 2);
        assert_eq!(wlr_monitors[0].name, "eDP-1 — BOE 0x095F (eDP-1)");
        assert_eq!(wlr_monitors[1].name, "DP-2 — LG UltraFine");

        assert!(is_virtual_input_name("ydotoold virtual device"));
        assert!(is_virtual_input_name("Endu Virtual Keyboard"));
        assert!(!is_virtual_input_name("AT Translated Set 2 keyboard"));

        let mutter = "(uint32 1, [(('DP-1', 'DEL', 'DELL U2723QE', 'ABC'), []), (('eDP-1', 'BOE', 'unknown', '0x0'), [])], [], {})";
        let mutter_monitors = parse_mutter_monitors(mutter);
        assert_eq!(mutter_monitors.len(), 2);
        assert_eq!(mutter_monitors[0].id, monitor_id_for_output("DP-1"));
        assert_eq!(mutter_monitors[0].name, "DP-1 — DELL U2723QE");
        assert_eq!(mutter_monitors[1].name, "eDP-1");

        assert_eq!(
            parse_secret_search_items("(@ao [], @ao [])"),
            Some(SecretSearchResult {
                has_unlocked: false,
                has_locked: false,
            })
        );
        assert_eq!(
            parse_secret_search_items("(['/org/freedesktop/secrets/collection/login/4'], @ao [])"),
            Some(SecretSearchResult {
                has_unlocked: true,
                has_locked: false,
            })
        );
        assert_eq!(
            parse_secret_search_items("(@ao [], ['/org/freedesktop/secrets/collection/login/4'])"),
            Some(SecretSearchResult {
                has_unlocked: false,
                has_locked: true,
            })
        );
    }
}
