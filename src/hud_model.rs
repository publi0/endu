//! The dictation HUD's behaviour, independent of how it is drawn: phases
//! driven by indicator events, live audio notices, springs, and the frame
//! description each platform paints (`HudFrame`, the Metal shader's
//! uniforms on macOS, a CPU rasterizer on Windows).

#![cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use crate::dictation_indicator::DictationIndicatorEvent;

pub(crate) const WINDOW_WIDTH: f32 = 112.0;
pub(crate) const WINDOW_HEIGHT: f32 = 64.0;
pub(crate) const CAPSULE_WIDTH: f32 = 56.0;
pub(crate) const CAPSULE_HEIGHT: f32 = 16.0;
/// Capsule width while hovered during transcription, leaving room for the
/// right-end stop button without shortening the waves.
pub(crate) const HOVER_CAPSULE_WIDTH: f32 = 68.0;
/// Center of the circular stop button inside the hovered capsule (concentric
/// with the right endcap).
pub(crate) const CANCEL_BUTTON_CENTER_X: f32 = HOVER_CAPSULE_WIDTH * 0.5 - CAPSULE_HEIGHT * 0.5;
pub(crate) const CANCEL_BUTTON_HIT_LEFT: f32 = CANCEL_BUTTON_CENTER_X - 10.0;
pub(crate) const CANCEL_BUTTON_HIT_RIGHT: f32 = HOVER_CAPSULE_WIDTH * 0.5 + 4.0;
pub(crate) const CANCEL_BUTTON_HIT_HALF_Y: f32 = CAPSULE_HEIGHT * 0.5 + 4.0;
pub(crate) const ENTRANCE_ANGULAR_FREQUENCY: f32 = 24.0;
pub(crate) const EXIT_ANGULAR_FREQUENCY: f32 = 24.0;
pub(crate) const GEOMETRY_ANGULAR_FREQUENCY: f32 = 24.0;

/// Returns `(pill_hovered, cancel_button_hovered)` for a pointer in capsule
/// coordinates while the HUD is in `Phase::Transcribing`. Hysteresis keeps the
/// pill steady once it widens to reveal the stop button.
pub(crate) fn hit_test_processing_pill(x: f32, y: f32, was_hovered: bool) -> (bool, bool) {
    if !x.is_finite() || !y.is_finite() {
        return (false, false);
    }
    let (half_x, half_y) = if was_hovered {
        (HOVER_CAPSULE_WIDTH * 0.5 + 6.0, CAPSULE_HEIGHT * 0.5 + 6.0)
    } else {
        (CAPSULE_WIDTH * 0.5 + 4.0, CAPSULE_HEIGHT * 0.5 + 4.0)
    };
    let pill_hovered = x.abs() <= half_x && y.abs() <= half_y;
    let button_hovered = pill_hovered
        && (CANCEL_BUTTON_HIT_LEFT..=CANCEL_BUTTON_HIT_RIGHT).contains(&x)
        && y.abs() <= CANCEL_BUTTON_HIT_HALF_Y;
    (pill_hovered, button_hovered)
}
pub(crate) const HIDDEN_SCALE: f32 = 0.82;
pub(crate) const HIDDEN_SOFTNESS: f32 = 4.0;
pub(crate) const PROCESSING_MORPH_DURATION: Duration = Duration::from_millis(250);
pub(crate) const RECORDING_FLASH_HALF_LIFE: Duration = Duration::from_millis(280);
pub(crate) const METER_STALE_AFTER: Duration = Duration::from_millis(250);
/// While recording, a second without any signal (or any meter sample) means
/// the microphone delivers nothing: the HUD says "No audio" at once.
pub(crate) const LIVE_NO_AUDIO_AFTER: Duration = Duration::from_secs(1);
/// After this long, peaks that never reach [`LIVE_LOW_PEAK`] mean speech is
/// too quiet to transcribe well: the HUD says "Low audio" until it rises.
pub(crate) const LIVE_LOW_AUDIO_AFTER: Duration = Duration::from_millis(2_500);
/// About -35 dBFS, the quiet-recording limit of the Microphone diagnostics.
pub(crate) const LIVE_LOW_PEAK: f32 = 0.0178;
/// Below about -80 dBFS a peak is no signal at all.
pub(crate) const LIVE_SILENT_PEAK: f32 = 0.0001;
pub(crate) const VOICE_WIDTH_GAIN: f32 = 12.0;
pub(crate) const VOICE_NOISE_FLOOR: f32 = 0.045;

/// The shader's visual parameters, fixed at the tuned defaults.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HudTuning {
    pub(crate) style: f32,
    pub(crate) line_count: f32,
    pub(crate) curvature: f32,
    pub(crate) speed: f32,
    pub(crate) sharpness: f32,
    pub(crate) glow: f32,
    pub(crate) depth: f32,
    pub(crate) light_angle: f32,
    pub(crate) outline: f32,
}

impl Default for HudTuning {
    fn default() -> Self {
        Self {
            style: 1.0,
            line_count: 2.0,
            curvature: 0.47,
            speed: 17.08,
            sharpness: 0.29,
            glow: 0.77,
            depth: 0.65,
            light_angle: 0.35,
            outline: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Phase {
    Hidden,
    Preparing,
    Recording,
    Transcribing,
    Completed,
    Cancelled,
    Failed,
    /// A short written notice inside the capsule, in place of its lines.
    Notice,
}

/// What a [`Phase::Notice`] says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HudNotice {
    NoAudio,
    LowAudio,
}

impl HudNotice {
    pub(crate) const fn code(self) -> u32 {
        match self {
            Self::NoAudio => 1,
            Self::LowAudio => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CapturePhase {
    Preparing,
    Recording,
}

pub(crate) fn active_phase(capture: Option<CapturePhase>, pending_jobs: usize) -> Option<Phase> {
    if let Some(capture) = capture {
        Some(match capture {
            CapturePhase::Preparing => Phase::Preparing,
            CapturePhase::Recording => Phase::Recording,
        })
    } else if pending_jobs > 0 {
        Some(Phase::Transcribing)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JobPhase {
    Queued,
    Transcribing,
}

impl Phase {
    pub(crate) fn visible_duration(self) -> Option<Duration> {
        match self {
            Self::Completed => Some(Duration::from_millis(240)),
            Self::Cancelled => Some(Duration::ZERO),
            Self::Failed => Some(Duration::from_millis(600)),
            // Long enough to read two words.
            Self::Notice => Some(Duration::from_millis(1_600)),
            _ => None,
        }
    }
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(crate) struct HudFrame {
    pub(crate) resolution: [f32; 2],
    pub(crate) time: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) opacity: f32,
    pub(crate) scale: f32,
    pub(crate) softness: f32,
    pub(crate) average: f32,
    pub(crate) peak: f32,
    pub(crate) processing: f32,
    pub(crate) post_processing: f32,
    pub(crate) capturing: f32,
    pub(crate) editing: f32,
    pub(crate) queued_count: f32,
    pub(crate) line_style: f32,
    pub(crate) line_count: f32,
    pub(crate) line_curvature: f32,
    pub(crate) line_speed: f32,
    pub(crate) line_sharpness: f32,
    pub(crate) line_glow: f32,
    pub(crate) sphere_depth: f32,
    pub(crate) light_angle: f32,
    pub(crate) sphere_outline: f32,
    pub(crate) completion: f32,
    pub(crate) recording_flash: f32,
    pub(crate) preparing: f32,
    pub(crate) recording_hue_shift: f32,
    pub(crate) transcription_hue_shift: f32,
    pub(crate) brightness: f32,
    /// 1 paints the light capsule, 0 the original dark one.
    pub(crate) light: f32,
    /// 1 hides the lines so a written notice can sit in the capsule.
    pub(crate) silenced: f32,
    /// 1 reveals the hover stop button on the right cap while transcribing.
    pub(crate) cancel_reveal: f32,
    /// 1 highlights the stop button when the pointer is directly over it.
    pub(crate) cancel_hover: f32,
    /// 1 depresses the stop button while pressed.
    pub(crate) cancel_pressed: f32,
    pub(crate) _cancel_padding: f32,
}

const _: () = assert!(std::mem::size_of::<HudFrame>() == 144);

pub(crate) fn recording_flash(elapsed: Duration) -> f32 {
    2.0_f32.powf(-elapsed.as_secs_f32() / RECORDING_FLASH_HALF_LIFE.as_secs_f32())
}

pub(crate) fn recording_flash_for(phase: Phase, elapsed: Duration) -> f32 {
    if matches!(phase, Phase::Recording) {
        recording_flash(elapsed)
    } else {
        0.0
    }
}

pub(crate) fn visual_meter_level(level: f32, gain: f32) -> f32 {
    if level.is_finite() {
        (level * gain).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

pub(crate) fn recording_width(average: f32) -> f32 {
    // The visual noise floor and gentle response do not modify captured audio.
    let activity = ((visual_meter_level(average, 1.0) - VOICE_NOISE_FLOOR)
        / (1.0 - VOICE_NOISE_FLOOR))
        .clamp(0.0, 1.0)
        .sqrt();
    CAPSULE_WIDTH + VOICE_WIDTH_GAIN * activity
}

pub(crate) struct HudModel {
    pub(crate) state_generation: u64,
    pub(crate) phase: Phase,
    pub(crate) capture_phase: Option<CapturePhase>,
    pub(crate) preparing: f32,
    pub(crate) jobs: BTreeMap<u64, JobPhase>,
    /// Jobs whose recording was very quiet.
    pub(crate) quiet_jobs: BTreeSet<u64>,
    pub(crate) notice: Option<HudNotice>,
    pub(crate) phase_started: Instant,
    pub(crate) render_started: Instant,
    pub(crate) last_frame: Instant,
    pub(crate) exiting: bool,
    pub(crate) completion_pending: bool,
    pub(crate) scale: f32,
    pub(crate) size_factor: f32,
    pub(crate) target_average: f32,
    pub(crate) target_peak: f32,
    pub(crate) last_meter: Option<Instant>,
    /// Recent raw meter peaks while recording, for the live notices.
    pub(crate) peak_history: VecDeque<(Instant, f32)>,
    /// A notice shown during recording, and when it appeared.
    pub(crate) live_notice: Option<(HudNotice, Instant)>,
    pub(crate) average: Spring,
    pub(crate) peak: Spring,
    pub(crate) width: Spring,
    pub(crate) opacity: Spring,
    pub(crate) visual_scale: Spring,
    pub(crate) softness: Spring,
    pub(crate) processing: Spring,
    pub(crate) hovered: bool,
    pub(crate) cancel_hovered: bool,
    pub(crate) cancel_pressed: bool,
    pub(crate) cancel_reveal: Spring,
    pub(crate) cancel_hover: Spring,
    pub(crate) cancel_press: Spring,
    pub(crate) tuning: HudTuning,
    /// The system appearance, sampled when the HUD opens so a System HUD
    /// matches macOS without querying defaults every frame.
    pub(crate) system_dark: bool,
}

impl HudModel {
    pub(crate) fn new() -> Self {
        let now = Instant::now();
        Self {
            state_generation: 0,
            phase: Phase::Hidden,
            capture_phase: None,
            preparing: 0.0,
            jobs: BTreeMap::new(),
            quiet_jobs: BTreeSet::new(),
            notice: None,
            phase_started: now,
            render_started: now,
            last_frame: now,
            exiting: true,
            completion_pending: false,
            scale: 2.0,
            size_factor: 1.0,
            target_average: 0.0,
            target_peak: 0.0,
            last_meter: None,
            peak_history: VecDeque::new(),
            live_notice: None,
            average: Spring::new(0.0),
            peak: Spring::new(0.0),
            width: Spring::new(CAPSULE_WIDTH),
            opacity: Spring::new(0.0),
            visual_scale: Spring::new(HIDDEN_SCALE),
            softness: Spring::new(HIDDEN_SOFTNESS),
            processing: Spring::new(0.0),
            hovered: false,
            cancel_hovered: false,
            cancel_pressed: false,
            cancel_reveal: Spring::new(0.0),
            cancel_hover: Spring::new(0.0),
            cancel_press: Spring::new(0.0),
            tuning: HudTuning::default(),
            system_dark: crate::appearance::system_is_dark(),
        }
    }

    pub(crate) fn handle(&mut self, event: DictationIndicatorEvent) {
        let now = Instant::now();
        match event {
            DictationIndicatorEvent::Preparing | DictationIndicatorEvent::Started => {
                self.system_dark = crate::appearance::system_is_dark();
                let preparing = matches!(event, DictationIndicatorEvent::Preparing);
                let was_preparing = self.capture_phase == Some(CapturePhase::Preparing);
                self.capture_phase = Some(if preparing {
                    CapturePhase::Preparing
                } else {
                    CapturePhase::Recording
                });
                self.preparing = if preparing { 1.0 } else { 0.0 };
                self.phase = if preparing {
                    Phase::Preparing
                } else {
                    Phase::Recording
                };
                // The microphone opened during this same capture. Light the existing
                // capsule without restarting its entrance or briefly hiding it.
                if was_preparing && !preparing {
                    self.phase_started = now;
                    self.render_started = now;
                    return;
                }
                self.phase_started = now;
                self.render_started = now;
                self.last_frame = now;
                self.exiting = false;
                self.completion_pending = false;
                self.target_average = 0.0;
                self.target_peak = 0.0;
                self.last_meter = None;
                self.peak_history.clear();
                self.live_notice = None;
                self.average.reset(0.0);
                self.peak.reset(0.0);
                self.width.reset(CAPSULE_WIDTH);
                self.opacity.reset(0.0);
                self.visual_scale.reset(HIDDEN_SCALE);
                self.softness.reset(HIDDEN_SOFTNESS);
                self.processing.reset(0.0);
                self.hovered = false;
                self.cancel_hovered = false;
                self.cancel_pressed = false;
                self.cancel_reveal.reset(0.0);
                self.cancel_hover.reset(0.0);
                self.cancel_press.reset(0.0);
            }
            DictationIndicatorEvent::Meter { average, peak } => {
                if self.capture_phase == Some(CapturePhase::Recording) {
                    self.target_average = visual_meter_level(average, 9.0);
                    self.target_peak = visual_meter_level(peak, 3.0);
                    self.last_meter = Some(now);
                    self.peak_history
                        .push_back((now, if peak.is_finite() { peak.abs() } else { 0.0 }));
                    while self
                        .peak_history
                        .front()
                        .is_some_and(|(at, _)| now.duration_since(*at) > LIVE_LOW_AUDIO_AFTER)
                    {
                        self.peak_history.pop_front();
                    }
                    self.update_live_notice(now);
                }
            }
            DictationIndicatorEvent::Submitted { job_id } => {
                self.capture_phase = None;
                self.jobs.insert(job_id, JobPhase::Queued);
                self.show_pipeline(now);
            }
            DictationIndicatorEvent::Transcribing { job_id } => {
                if let Some(phase) = self.jobs.get_mut(&job_id) {
                    *phase = JobPhase::Transcribing;
                    self.show_pipeline(now);
                }
            }
            DictationIndicatorEvent::Discarded => {
                self.capture_phase = None;
                self.completion_pending = false;
                self.freeze_visual_state();
                if self.jobs.is_empty() {
                    self.phase = Phase::Hidden;
                } else {
                    self.show_pipeline(now);
                }
            }
            DictationIndicatorEvent::Cancelled => {
                self.capture_phase = None;
                self.phase_started = now;
                self.completion_pending = false;
                self.freeze_visual_state();
                if self.jobs.is_empty() {
                    self.phase = Phase::Cancelled;
                } else {
                    self.show_pipeline(now);
                }
            }
            DictationIndicatorEvent::JobCompleted { job_id } => {
                if self.quiet_jobs.contains(&job_id) && crate::hud_settings::current().audio_notices
                {
                    self.notice = Some(HudNotice::LowAudio);
                    self.finish_job(job_id, now, Phase::Notice);
                } else {
                    self.finish_job(job_id, now, Phase::Completed);
                }
            }
            DictationIndicatorEvent::JobNoAudio { job_id } => {
                if crate::hud_settings::current().audio_notices {
                    self.notice = Some(HudNotice::NoAudio);
                    self.finish_job(job_id, now, Phase::Notice);
                } else {
                    // Without notices, silence simply leaves; a check would claim success.
                    self.finish_job(job_id, now, Phase::Hidden);
                }
            }
            DictationIndicatorEvent::JobQuiet { job_id } => {
                if self.jobs.contains_key(&job_id) {
                    self.quiet_jobs.insert(job_id);
                }
            }
            DictationIndicatorEvent::JobCancelled { job_id } => {
                self.finish_job(job_id, now, Phase::Cancelled);
            }
            DictationIndicatorEvent::JobFailed { job_id } => {
                self.finish_job(job_id, now, Phase::Failed);
            }
            DictationIndicatorEvent::JobReadyToPaste { job_id, .. } => {
                self.finish_job(job_id, now, Phase::Hidden);
            }
            DictationIndicatorEvent::ReadyToPaste { .. }
            | DictationIndicatorEvent::PasteCommitted => {}
            DictationIndicatorEvent::Failed => {
                self.capture_phase = None;
                self.phase_started = now;
                self.completion_pending = false;
                self.freeze_visual_state();
                if self.jobs.is_empty() {
                    self.phase = Phase::Failed;
                } else {
                    self.show_pipeline(now);
                }
            }
        }
        if !self.can_cancel_processing() {
            self.hovered = false;
            self.cancel_hovered = false;
            self.cancel_pressed = false;
        }
    }

    pub(crate) fn can_cancel_processing(&self) -> bool {
        matches!(self.phase, Phase::Transcribing)
            && !self.completion_pending
            && !self.jobs.is_empty()
    }

    pub(crate) fn set_hover_state(
        &mut self,
        hovered: bool,
        cancel_hovered: bool,
        cancel_pressed: bool,
    ) {
        if self.can_cancel_processing() {
            self.hovered = hovered;
            self.cancel_hovered = hovered && cancel_hovered;
            self.cancel_pressed = hovered && cancel_hovered && cancel_pressed;
        } else {
            self.hovered = false;
            self.cancel_hovered = false;
            self.cancel_pressed = false;
        }
    }

    pub(crate) fn show_pipeline(&mut self, now: Instant) {
        let Some(phase) = active_phase(self.capture_phase, self.jobs.len()) else {
            return;
        };
        self.phase = phase;
        if matches!(phase, Phase::Preparing | Phase::Recording) {
            return;
        }
        self.preparing = 0.0;
        self.phase_started = now;
        self.completion_pending = false;
        self.target_average = 0.0;
        self.target_peak = 0.0;
    }

    pub(crate) fn finish_job(&mut self, job_id: u64, now: Instant, terminal: Phase) {
        self.quiet_jobs.remove(&job_id);
        if self.jobs.remove(&job_id).is_none() {
            return;
        }
        if active_phase(self.capture_phase, self.jobs.len()).is_some() {
            self.show_pipeline(now);
            return;
        }
        if matches!(terminal, Phase::Completed) {
            self.phase = Phase::Transcribing;
            self.phase_started = now;
            self.completion_pending = true;
        } else {
            self.phase = terminal;
            self.phase_started = now;
            self.completion_pending = false;
            self.freeze_visual_state();
        }
    }

    /// The notice to show and its opacity: it eases in with the hidden lines
    /// and leaves with the capsule.
    /// The live notice for the recording so far, judged from the meter only;
    /// it never touches the captured audio.
    pub(crate) fn live_notice_for(&self, now: Instant) -> Option<HudNotice> {
        if self.phase != Phase::Recording || self.capture_phase != Some(CapturePhase::Recording) {
            return None;
        }
        let recording_for = now.saturating_duration_since(self.phase_started);
        if recording_for < LIVE_NO_AUDIO_AFTER {
            return None;
        }
        let loudest = |window: Duration| {
            self.peak_history
                .iter()
                .filter(|(at, _)| now.saturating_duration_since(*at) <= window)
                .map(|(_, peak)| *peak)
                .fold(None, |loudest: Option<f32>, peak| {
                    Some(loudest.map_or(peak, |l| l.max(peak)))
                })
        };
        match loudest(LIVE_NO_AUDIO_AFTER) {
            None => return Some(HudNotice::NoAudio),
            Some(peak) if peak < LIVE_SILENT_PEAK => return Some(HudNotice::NoAudio),
            Some(_) => {}
        }
        (recording_for >= LIVE_LOW_AUDIO_AFTER
            && loudest(LIVE_LOW_AUDIO_AFTER).is_some_and(|peak| peak < LIVE_LOW_PEAK))
        .then_some(HudNotice::LowAudio)
    }

    pub(crate) fn update_live_notice(&mut self, now: Instant) {
        let notice = if crate::hud_settings::current().audio_notices {
            self.live_notice_for(now)
        } else {
            None
        };
        if notice != self.live_notice.map(|(notice, _)| notice) {
            self.live_notice = notice.map(|notice| (notice, now));
        }
    }

    /// How far a notice has eased in over the capsule's lines.
    pub(crate) fn notice_ease(&self, now: Instant) -> Option<(HudNotice, f32)> {
        let (notice, since) = match (self.phase, self.notice, self.live_notice) {
            (Phase::Notice, Some(notice), _) => (notice, self.phase_started),
            (Phase::Recording, _, Some((notice, since))) => (notice, since),
            _ => return None,
        };
        Some((
            notice,
            (now.saturating_duration_since(since).as_secs_f32() / 0.18).clamp(0.0, 1.0),
        ))
    }

    pub(crate) fn notice_state(&self, now: Instant) -> (u32, f32) {
        self.notice_ease(now).map_or((0, 0.0), |(notice, ease)| {
            (notice.code(), self.opacity.value.clamp(0.0, 1.0) * ease)
        })
    }

    pub(crate) fn freeze_visual_state(&mut self) {
        self.target_average = self.average.value;
        self.target_peak = self.peak.value;
        self.average.velocity = 0.0;
        self.peak.velocity = 0.0;
        self.width.velocity = 0.0;
        self.processing.velocity = 0.0;
    }

    pub(crate) fn set_viewport(&mut self, scale: f32, size_factor: f32) {
        if (self.scale - scale).abs() < f32::EPSILON
            && (self.size_factor - size_factor).abs() < f32::EPSILON
        {
            return;
        }
        self.scale = scale;
        self.size_factor = size_factor;
    }

    pub(crate) fn recording_meter(&self, now: Instant, enabled: bool) -> (f32, f32) {
        if enabled
            && matches!(self.phase, Phase::Recording)
            && self.capture_phase == Some(CapturePhase::Recording)
            && self
                .last_meter
                .is_some_and(|last| now.saturating_duration_since(last) < METER_STALE_AFTER)
        {
            (self.target_average, self.target_peak)
        } else {
            (0.0, 0.0)
        }
    }

    pub(crate) fn step_frame(&mut self, now: Instant) -> (HudFrame, bool) {
        // A microphone that stops delivering samples also needs the notice.
        self.update_live_notice(now);
        if self.completion_pending
            && now.duration_since(self.phase_started) >= PROCESSING_MORPH_DURATION
        {
            self.processing.reset(1.0);
            self.phase = Phase::Completed;
            self.phase_started = now;
            self.completion_pending = false;
            self.freeze_visual_state();
        }
        let dt = now
            .duration_since(self.last_frame)
            .as_secs_f32()
            .min(1.0 / 20.0);
        self.last_frame = now;
        let preferences = crate::hud_settings::current();
        let (recording_average, recording_peak) =
            self.recording_meter(now, preferences.voice_reactive);
        let elapsed = now.duration_since(self.phase_started);
        let terminal_finished = self
            .phase
            .visible_duration()
            .is_some_and(|duration| elapsed >= duration);
        let visible = !matches!(self.phase, Phase::Hidden) && !terminal_finished;
        if !visible && !self.exiting {
            // Reversing an in-flight entrance velocity would briefly grow or sharpen the HUD.
            self.opacity.velocity = 0.0;
            self.visual_scale.velocity = 0.0;
            self.softness.velocity = 0.0;
            self.exiting = true;
        }
        let can_cancel = self.can_cancel_processing();
        if !can_cancel {
            self.hovered = false;
            self.cancel_hovered = false;
            self.cancel_pressed = false;
        }
        let target_width = match self.phase {
            Phase::Preparing => CAPSULE_WIDTH,
            Phase::Recording => recording_width(recording_average),
            // The capsule widens gently while hovered to make room for the stop button.
            Phase::Transcribing => {
                if can_cancel && self.hovered {
                    HOVER_CAPSULE_WIDTH
                } else {
                    CAPSULE_WIDTH
                }
            }
            Phase::Hidden | Phase::Completed | Phase::Cancelled | Phase::Failed | Phase::Notice => {
                self.width.value
            }
        };
        let target_processing = match self.phase {
            Phase::Preparing | Phase::Recording => 0.0,
            Phase::Transcribing => 1.0,
            Phase::Hidden | Phase::Completed | Phase::Cancelled | Phase::Failed | Phase::Notice => {
                self.processing.value
            }
        };

        let (target_average, target_peak) =
            if matches!(self.phase, Phase::Preparing | Phase::Recording) {
                (recording_average, recording_peak)
            } else {
                (self.target_average, self.target_peak)
            };
        self.average.step_critical(target_average, dt, 22.0);
        self.peak.step_critical(target_peak, dt, 26.0);
        self.width
            .step_critical(target_width, dt, GEOMETRY_ANGULAR_FREQUENCY);
        self.processing
            .step_critical(target_processing, dt, GEOMETRY_ANGULAR_FREQUENCY);
        self.cancel_reveal.step_critical(
            if can_cancel && self.hovered { 1.0 } else { 0.0 },
            dt,
            GEOMETRY_ANGULAR_FREQUENCY,
        );
        self.cancel_hover.step_critical(
            if can_cancel && self.cancel_hovered {
                1.0
            } else {
                0.0
            },
            dt,
            GEOMETRY_ANGULAR_FREQUENCY,
        );
        self.cancel_press.step_critical(
            if can_cancel && self.cancel_pressed {
                1.0
            } else {
                0.0
            },
            dt,
            GEOMETRY_ANGULAR_FREQUENCY,
        );
        let visibility_frequency = if visible {
            ENTRANCE_ANGULAR_FREQUENCY
        } else {
            EXIT_ANGULAR_FREQUENCY
        };
        self.opacity
            .step_critical(if visible { 1.0 } else { 0.0 }, dt, visibility_frequency);
        self.visual_scale.step_critical(
            if visible { 1.0 } else { HIDDEN_SCALE },
            dt,
            visibility_frequency,
        );
        self.softness.step_critical(
            if visible { 0.0 } else { HIDDEN_SOFTNESS },
            dt,
            visibility_frequency,
        );
        self.target_peak *= 0.91_f32.powf(dt * 60.0);

        let keep_rendering = visible
            || !self.opacity.is_settled(0.0, 0.002, EXIT_ANGULAR_FREQUENCY)
            || !self
                .visual_scale
                .is_settled(HIDDEN_SCALE, 0.002, EXIT_ANGULAR_FREQUENCY)
            || !self
                .softness
                .is_settled(HIDDEN_SOFTNESS, 0.02, EXIT_ANGULAR_FREQUENCY);
        let [recording_hue_shift, transcription_hue_shift] = preferences.hue_shifts();
        let uniforms = HudFrame {
            resolution: [
                WINDOW_WIDTH * self.scale * self.size_factor,
                WINDOW_HEIGHT * self.scale * self.size_factor,
            ],
            time: now.duration_since(self.render_started).as_secs_f32(),
            width: self.width.value,
            height: CAPSULE_HEIGHT,
            opacity: self.opacity.value.clamp(0.0, 1.0),
            scale: self.visual_scale.value.max(0.01),
            softness: self.softness.value.clamp(0.0, HIDDEN_SOFTNESS),
            average: if preferences.voice_reactive {
                self.average.value.clamp(0.0, 1.0)
            } else {
                0.0
            },
            peak: if preferences.voice_reactive {
                self.peak.value.clamp(0.0, 1.0)
            } else {
                0.0
            },
            processing: self.processing.value.clamp(0.0, 1.0),
            post_processing: 0.0,
            capturing: if self.capture_phase.is_some() {
                1.0
            } else {
                0.0
            },
            editing: 0.0,
            queued_count: if self.capture_phase.is_some() {
                self.jobs.len() as f32
            } else {
                self.jobs.len().saturating_sub(1) as f32
            },
            line_style: self.tuning.style,
            line_count: self.tuning.line_count,
            line_curvature: self.tuning.curvature,
            line_speed: self.tuning.speed,
            line_sharpness: self.tuning.sharpness,
            line_glow: self.tuning.glow,
            sphere_depth: self.tuning.depth,
            light_angle: self.tuning.light_angle,
            sphere_outline: self.tuning.outline,
            completion: if matches!(self.phase, Phase::Completed) {
                (elapsed.as_secs_f32() / 0.24).clamp(0.0, 1.0)
            } else {
                0.0
            },
            recording_flash: recording_flash_for(self.phase, elapsed),
            preparing: self.preparing,
            recording_hue_shift,
            transcription_hue_shift,
            brightness: preferences.brightness.factor(),
            light: if preferences.appearance.is_dark(self.system_dark) {
                0.0
            } else {
                1.0
            },
            silenced: self.notice_ease(now).map_or(0.0, |(_, ease)| ease),
            cancel_reveal: self.cancel_reveal.value.clamp(0.0, 1.0),
            cancel_hover: self.cancel_hover.value.clamp(0.0, 1.0),
            cancel_pressed: self.cancel_press.value.clamp(0.0, 1.0),
            _cancel_padding: 0.0,
        };
        if !keep_rendering {
            self.phase = Phase::Hidden;
            self.notice = None;
        }
        (uniforms, keep_rendering)
    }

    pub(crate) fn should_be_active(&self) -> bool {
        !matches!(self.phase, Phase::Hidden)
            || !self.opacity.is_settled(0.0, 0.002, EXIT_ANGULAR_FREQUENCY)
    }
}

pub(crate) struct Spring {
    pub(crate) value: f32,
    pub(crate) velocity: f32,
}

impl Spring {
    pub(crate) fn new(value: f32) -> Self {
        Self {
            value,
            velocity: 0.0,
        }
    }

    pub(crate) fn reset(&mut self, value: f32) {
        self.value = value;
        self.velocity = 0.0;
    }

    pub(crate) fn step_critical(&mut self, target: f32, dt: f32, angular_frequency: f32) {
        let displacement = self.value - target;
        let coefficient = self.velocity + angular_frequency * displacement;
        let decay = (-angular_frequency * dt).exp();
        self.value = target + (displacement + coefficient * dt) * decay;
        self.velocity = (self.velocity - angular_frequency * coefficient * dt) * decay;
    }

    pub(crate) fn is_settled(
        &self,
        target: f32,
        value_epsilon: f32,
        angular_frequency: f32,
    ) -> bool {
        (self.value - target).abs() <= value_epsilon
            && self.velocity.abs() <= value_epsilon * angular_frequency
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_phases_return_to_hidden_and_inactive_after_exit() {
        let mut model = HudModel::new();
        let start = Instant::now();
        model.handle(DictationIndicatorEvent::Started);
        model.handle(DictationIndicatorEvent::Cancelled);
        assert!(model.should_be_active());

        let mut now = start;
        let mut settled = false;
        for _ in 0..120 {
            now += Duration::from_millis(16);
            let (_, keep_rendering) = model.step_frame(now);
            if !keep_rendering {
                settled = true;
                break;
            }
        }
        assert!(settled, "cancelled HUD should settle within two seconds");
        assert!(
            !model.should_be_active(),
            "settled HUD must return to Phase::Hidden so the UI loop rests"
        );
    }
}
