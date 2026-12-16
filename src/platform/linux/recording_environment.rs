//! Recording audio behaviour on Linux: idle-sleep inhibition via
//! `systemd-inhibit`, default output volume fading via `wpctl` (PipeWire) or
//! `pactl` (PulseAudio), and MPRIS2 media pause/resume via `playerctl`.

use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

use super::parsers::{
    parse_pactl_mute, parse_pactl_volume, parse_wpctl_sink_id, parse_wpctl_volume,
};
use super::util::{IPC_TIMEOUT, run_output, run_success};
use crate::volume_fade::{VolumeDevice, VolumeState};

/// Keeps the session out of sleep and idle while held, using `systemd-inhibit`
/// with `PR_SET_PDEATHSIG(SIGTERM)` so it never outlives Endu after SIGKILL.
pub struct PreventSleep {
    child: Child,
}

impl PreventSleep {
    pub fn start() -> std::io::Result<Self> {
        let mut command = Command::new("systemd-inhibit");
        command
            .args([
                "--what=sleep:idle",
                "--who=Endu",
                "--why=Endu intentional recording",
                "--mode=block",
                "sleep",
                "infinity",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGTERM)` is async-signal-safe and
        // ensures the inhibitor exits automatically if the parent dies.
        unsafe {
            command.pre_exec(|| {
                let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let child = command.spawn()?;
        Ok(Self { child })
    }
}

impl Drop for PreventSleep {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Debug)]
enum VolumeBackend {
    Wpctl { sink_id: String },
    Pactl { sink: String },
}

/// The default output sink remembered by ID at recording start so mid-clip
/// output switches still restore the original device's volume.
pub struct OutputVolume {
    backend: VolumeBackend,
}

fn default_pactl_sink() -> Option<String> {
    let output = run_output("pactl", &["get-default-sink"], None, IPC_TIMEOUT)?;
    if !output.status.success() {
        return None;
    }
    let sink = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!sink.is_empty()).then_some(sink)
}

fn default_wpctl_sink_id() -> Option<String> {
    let output = run_output(
        "wpctl",
        &["inspect", "@DEFAULT_AUDIO_SINK@"],
        None,
        IPC_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    parse_wpctl_sink_id(&String::from_utf8_lossy(&output.stdout))
}

impl OutputVolume {
    pub fn default_output() -> Option<Self> {
        if let Some(sink) = default_pactl_sink() {
            return Some(Self {
                backend: VolumeBackend::Pactl { sink },
            });
        }
        let sink_id = default_wpctl_sink_id()?;
        Some(Self {
            backend: VolumeBackend::Wpctl { sink_id },
        })
    }
}

impl VolumeDevice for OutputVolume {
    fn is_current_output(&mut self) -> bool {
        match &self.backend {
            VolumeBackend::Wpctl { sink_id } => {
                default_wpctl_sink_id().as_deref() == Some(sink_id.as_str())
            }
            VolumeBackend::Pactl { sink } => default_pactl_sink().as_deref() == Some(sink.as_str()),
        }
    }

    fn read(&mut self) -> Option<VolumeState> {
        match &self.backend {
            VolumeBackend::Wpctl { sink_id } => {
                let out = run_output("wpctl", &["get-volume", sink_id], None, IPC_TIMEOUT)?;
                if !out.status.success() {
                    return None;
                }
                let (volume, muted) = parse_wpctl_volume(&String::from_utf8_lossy(&out.stdout))?;
                Some(VolumeState {
                    volume: volume.clamp(0.0, 1.0),
                    muted: Some(muted),
                })
            }
            VolumeBackend::Pactl { sink } => {
                let vol_out = run_output("pactl", &["get-sink-volume", sink], None, IPC_TIMEOUT)?;
                if !vol_out.status.success() {
                    return None;
                }
                let volume = parse_pactl_volume(&String::from_utf8_lossy(&vol_out.stdout))?;
                let muted = run_output("pactl", &["get-sink-mute", sink], None, IPC_TIMEOUT)
                    .filter(|out| out.status.success())
                    .and_then(|out| parse_pactl_mute(&String::from_utf8_lossy(&out.stdout)));
                Some(VolumeState {
                    volume: volume.clamp(0.0, 1.0),
                    muted,
                })
            }
        }
    }

    fn write(&mut self, volume: f32) -> bool {
        let clamped = volume.clamp(0.0, 1.0);
        match &self.backend {
            VolumeBackend::Wpctl { sink_id } => run_success(
                "wpctl",
                &["set-volume", sink_id, &format!("{clamped:.3}")],
                None,
                IPC_TIMEOUT,
            ),
            VolumeBackend::Pactl { sink } => {
                let percent = (clamped * 100.0).round() as u32;
                run_success(
                    "pactl",
                    &["set-sink-volume", sink, &format!("{percent}%")],
                    None,
                    IPC_TIMEOUT,
                )
            }
        }
    }
}

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
/// Bounded per-call and total budgets so a hung media player can never stall
/// the recording-environment worker or hold `systemd-inhibit` indefinitely.
const MPRIS_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
const MPRIS_TOTAL_BUDGET: std::time::Duration = std::time::Duration::from_millis(2_500);

/// MPRIS2 player names Endu paused so only still-paused players are resumed.
/// Entries starting with `org.mpris.MediaPlayer2.` were paused directly via
/// D-Bus (`zbus`); shorter names came from the `playerctl` fallback.
#[derive(Debug, Default)]
pub struct PausedMedia(Vec<String>);

impl PausedMedia {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

fn bounded_session_bus() -> Option<zbus::blocking::Connection> {
    zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(MPRIS_CALL_TIMEOUT)
        .build()
        .ok()
}

fn dbus_mpris_status(conn: &zbus::blocking::Connection, bus_name: &str) -> Option<String> {
    let reply = conn
        .call_method(
            Some(bus_name),
            MPRIS_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(MPRIS_PLAYER_IFACE, "PlaybackStatus"),
        )
        .ok()?;
    let value: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    String::try_from(value).ok()
}

fn pause_media_dbus() -> Option<PausedMedia> {
    let started = std::time::Instant::now();
    let conn = bounded_session_bus()?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).ok()?;
    let names = dbus.list_names().ok()?;
    let mut paused = Vec::new();
    for name in names {
        if started.elapsed() >= MPRIS_TOTAL_BUDGET {
            break;
        }
        let bus_name = name.as_str();
        if !bus_name.starts_with(MPRIS_PREFIX) {
            continue;
        }
        if dbus_mpris_status(&conn, bus_name).as_deref() == Some("Playing")
            && conn
                .call_method(
                    Some(bus_name),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "Pause",
                    &(),
                )
                .is_ok()
        {
            paused.push(bus_name.to_owned());
        }
    }
    Some(PausedMedia(paused))
}

fn player_status(player: &str) -> Option<String> {
    let out = run_output("playerctl", &["-p", player, "status"], None, IPC_TIMEOUT)?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub fn pause_media() -> PausedMedia {
    if let Some(paused) = pause_media_dbus() {
        return paused;
    }
    let Some(out) = run_output("playerctl", &["--list-all"], None, IPC_TIMEOUT) else {
        return PausedMedia::default();
    };
    if !out.status.success() {
        return PausedMedia::default();
    }
    let mut paused = Vec::new();
    for player in String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        if player_status(player).as_deref() == Some("Playing")
            && run_success("playerctl", &["-p", player, "pause"], None, IPC_TIMEOUT)
        {
            paused.push(player.to_owned());
        }
    }
    PausedMedia(paused)
}

pub fn resume_media(paused: &PausedMedia) {
    if paused.0.is_empty() {
        return;
    }
    let started = std::time::Instant::now();
    let needs_dbus = paused.0.iter().any(|p| p.starts_with(MPRIS_PREFIX));
    let dbus_conn = needs_dbus.then(bounded_session_bus).flatten();
    for player in &paused.0 {
        if started.elapsed() >= MPRIS_TOTAL_BUDGET {
            break;
        }
        if player.starts_with(MPRIS_PREFIX) {
            if let Some(conn) = &dbus_conn
                && dbus_mpris_status(conn, player).as_deref() == Some("Paused")
            {
                let _ = conn.call_method(
                    Some(player.as_str()),
                    MPRIS_PATH,
                    Some(MPRIS_PLAYER_IFACE),
                    "Play",
                    &(),
                );
            }
        } else if player_status(player).as_deref() == Some("Paused") {
            let _ = run_success("playerctl", &["-p", player, "play"], None, IPC_TIMEOUT);
        }
    }
}
