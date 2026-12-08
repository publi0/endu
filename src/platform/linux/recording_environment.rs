//! Recording audio behaviour on Linux: idle-sleep inhibition via
//! `systemd-inhibit`, default output volume fading via `wpctl` (PipeWire) or
//! `pactl` (PulseAudio), and MPRIS2 media pause/resume via `playerctl`.

use std::process::{Child, Command, Stdio};

use super::parsers::{parse_pactl_mute, parse_pactl_volume, parse_wpctl_volume};
use crate::volume_fade::{VolumeDevice, VolumeState};

/// Keeps the session out of idle sleep while held, using `systemd-inhibit`.
pub struct PreventSleep {
    child: Child,
}

impl PreventSleep {
    pub fn start() -> std::io::Result<Self> {
        let child = Command::new("systemd-inhibit")
            .args([
                "--what=idle",
                "--who=Endu",
                "--why=Endu intentional recording",
                "--mode=block",
                "sleep",
                "infinity",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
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
    Wpctl,
    Pactl { sink: String },
}

/// The default output sink remembered at recording start.
pub struct OutputVolume {
    backend: VolumeBackend,
}

fn default_pactl_sink() -> Option<String> {
    let output = Command::new("pactl")
        .arg("get-default-sink")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sink = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!sink.is_empty()).then_some(sink)
}

impl OutputVolume {
    pub fn default_output() -> Option<Self> {
        if let Some(sink) = default_pactl_sink() {
            return Some(Self {
                backend: VolumeBackend::Pactl { sink },
            });
        }
        let wpctl_ok = Command::new("wpctl")
            .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .is_some_and(|out| out.status.success());
        wpctl_ok.then_some(Self {
            backend: VolumeBackend::Wpctl,
        })
    }
}

impl VolumeDevice for OutputVolume {
    fn is_current_output(&mut self) -> bool {
        match &self.backend {
            VolumeBackend::Wpctl => true,
            VolumeBackend::Pactl { sink } => default_pactl_sink().as_deref() == Some(sink.as_str()),
        }
    }

    fn read(&mut self) -> Option<VolumeState> {
        match &self.backend {
            VolumeBackend::Wpctl => {
                let out = Command::new("wpctl")
                    .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .ok()?;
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
                let vol_out = Command::new("pactl")
                    .args(["get-sink-volume", sink])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .ok()?;
                if !vol_out.status.success() {
                    return None;
                }
                let volume = parse_pactl_volume(&String::from_utf8_lossy(&vol_out.stdout))?;
                let muted = Command::new("pactl")
                    .args(["get-sink-mute", sink])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .ok()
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
            VolumeBackend::Wpctl => Command::new("wpctl")
                .args([
                    "set-volume",
                    "@DEFAULT_AUDIO_SINK@",
                    &format!("{clamped:.3}"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success()),
            VolumeBackend::Pactl { sink } => {
                let percent = (clamped * 100.0).round() as u32;
                Command::new("pactl")
                    .args(["set-sink-volume", sink, &format!("{percent}%")])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            }
        }
    }
}

/// MPRIS2 player names Endu paused so only still-paused players are resumed.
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

fn player_status(player: &str) -> Option<String> {
    let out = Command::new("playerctl")
        .args(["-p", player, "status"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub fn pause_media() -> PausedMedia {
    let Ok(out) = Command::new("playerctl")
        .arg("--list-all")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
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
            && Command::new("playerctl")
                .args(["-p", player, "pause"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        {
            paused.push(player.to_owned());
        }
    }
    PausedMedia(paused)
}

pub fn resume_media(paused: &PausedMedia) {
    for player in &paused.0 {
        if player_status(player).as_deref() == Some("Paused") {
            let _ = Command::new("playerctl")
                .args(["-p", player, "play"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}
