//! What the dictation HUD shows, as events from the listener and pipeline.
//! The HUD itself is drawn by the platform (`DictationIndicatorUi`).

#![cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]

use std::sync::mpsc::{self, Receiver, Sender};

pub use crate::platform::dictation_hud::DictationIndicatorUi;

#[derive(Clone, Copy, Debug)]
pub enum DictationIndicatorEvent {
    Preparing,
    Started,
    Meter {
        average: f32,
        peak: f32,
    },
    Submitted {
        job_id: u64,
    },
    Transcribing {
        job_id: u64,
    },
    Discarded,
    Cancelled,
    JobCompleted {
        job_id: u64,
    },
    JobCancelled {
        job_id: u64,
    },
    JobFailed {
        job_id: u64,
    },
    /// The clip held no speech: the HUD says "No audio" instead of a check.
    JobNoAudio {
        job_id: u64,
    },
    /// The clip was very quiet; a successful result says "Low audio".
    JobQuiet {
        job_id: u64,
    },
    JobReadyToPaste {
        job_id: u64,
        copied_to_clipboard: bool,
    },
    ReadyToPaste {
        copied_to_clipboard: bool,
    },
    PasteCommitted,
    Failed,
}

#[derive(Clone)]
pub struct DictationIndicatorSender(Sender<DictationIndicatorEvent>);

impl DictationIndicatorSender {
    pub fn send(&self, event: DictationIndicatorEvent) {
        if self.0.send(event).is_ok() {
            crate::desktop::wake_ui();
        }
    }

    pub fn meter(&self, samples: &[f32]) {
        if let Some((average, peak)) = meter_levels(samples) {
            self.send(DictationIndicatorEvent::Meter { average, peak });
        }
    }
}

/// RMS and absolute peak around the chunk's mean, so a microphone's DC offset
/// never reads as loudness; `None` for no samples. Only a measurement: the
/// audio itself is never changed.
fn meter_levels(samples: &[f32]) -> Option<(f32, f32)> {
    if samples.is_empty() {
        return None;
    }
    let count = samples.len() as f32;
    let mean = samples.iter().sum::<f32>() / count;
    let mut sum_of_squares = 0.0;
    let mut peak = 0.0_f32;
    for sample in samples {
        let centered = sample - mean;
        sum_of_squares += centered * centered;
        peak = peak.max(centered.abs());
    }
    Some(((sum_of_squares / count).sqrt(), peak))
}

pub fn channel() -> (DictationIndicatorSender, Receiver<DictationIndicatorEvent>) {
    let (sender, receiver) = mpsc::channel();
    (DictationIndicatorSender(sender), receiver)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_reports_rms_and_peak() {
        let (sender, receiver) = channel();
        sender.meter(&[-0.5, 0.5]);
        let DictationIndicatorEvent::Meter { average, peak } = receiver.recv().unwrap() else {
            panic!("expected meter event");
        };
        assert!((average - 0.5).abs() < f32::EPSILON);
        assert!((peak - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn a_dc_offset_never_reads_as_loudness() {
        let (average, peak) = meter_levels(&[0.2; 512]).unwrap();
        assert!(
            average < 1e-5,
            "a constant offset reads as silence: {average}"
        );
        assert!(peak < 1e-5, "and has no peak: {peak}");
        let (average, peak) = meter_levels(&[0.7, -0.3]).unwrap();
        assert!((average - 0.5).abs() < 1e-6);
        assert!((peak - 0.5).abs() < 1e-6);
        assert!(meter_levels(&[]).is_none());
    }
}
