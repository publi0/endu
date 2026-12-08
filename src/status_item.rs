//! The menu bar (or system tray) item. The platform draws it; this module
//! holds the actions its menu sends to the app, the activity its icon
//! shows and the text of its rows.

#![cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]

use std::collections::BTreeSet;

use crate::dictation_indicator::DictationIndicatorEvent;
use crate::i18n::t;

pub use crate::platform::status_item::{
    animate, handle_indicator, install, installed, is_animating, set_pending_update,
    set_ready_to_paste, set_stores,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StatusItemAction {
    OpenSettings,
    OpenMicrophone,
    OpenProviders,
    OpenPostProcessing,
    OpenModels,
    OpenHud,
    OpenHistory,
    /// Opens one failed recording in History.
    OpenRecovery(String),
    OpenStatistics,
    PasteLast,
    SetLanguage(String),
    SetMicrophone(Option<String>),
    CopyRecentHistory(u64),
    RestartToUpdate,
    Quit,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum IconPhase {
    #[default]
    Idle,
    Recording,
    Processing,
}

impl IconPhase {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Idle => "Endu",
            Self::Recording => t("Endu — recording"),
            Self::Processing => t("Endu — transcribing"),
        }
    }
}

#[derive(Default)]
pub(crate) struct IconActivity {
    recording: bool,
    jobs: BTreeSet<u64>,
}

impl IconActivity {
    pub(crate) fn apply(&mut self, event: DictationIndicatorEvent) {
        match event {
            DictationIndicatorEvent::Started => self.recording = true,
            DictationIndicatorEvent::Preparing
            | DictationIndicatorEvent::Discarded
            | DictationIndicatorEvent::Cancelled
            | DictationIndicatorEvent::Failed => self.recording = false,
            DictationIndicatorEvent::Submitted { job_id } => {
                self.recording = false;
                self.jobs.insert(job_id);
            }
            DictationIndicatorEvent::JobCompleted { job_id }
            | DictationIndicatorEvent::JobCancelled { job_id }
            | DictationIndicatorEvent::JobFailed { job_id }
            | DictationIndicatorEvent::JobNoAudio { job_id }
            | DictationIndicatorEvent::JobReadyToPaste { job_id, .. } => {
                self.jobs.remove(&job_id);
            }
            // A late Transcribing event must not resurrect a cancelled job.
            DictationIndicatorEvent::Transcribing { .. }
            | DictationIndicatorEvent::JobQuiet { .. }
            | DictationIndicatorEvent::Meter { .. }
            | DictationIndicatorEvent::ReadyToPaste { .. }
            | DictationIndicatorEvent::PasteCommitted => {}
        }
    }

    pub(crate) fn phase(&self) -> IconPhase {
        if self.recording {
            IconPhase::Recording
        } else if !self.jobs.is_empty() {
            IconPhase::Processing
        } else {
            IconPhase::Idle
        }
    }
}

/// A failed recording is worth a menu row only shortly after it failed; older
/// ones wait in History.
pub(crate) const RECENT_FAILURE_WINDOW_MS: u64 = 15 * 60 * 1000;

/// Ids of unrecovered, idle recordings that failed within the window, in the
/// given (newest-first) order.
pub(crate) fn recent_failures(
    entries: &[crate::recording_recovery::RecoveryEntry],
    now_ms: u64,
) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| {
            entry.status != crate::recording_recovery::RecoveryStatus::Recovered
                && !entry.busy
                && now_ms.saturating_sub(entry.timestamp_ms) <= RECENT_FAILURE_WINDOW_MS
        })
        .map(|entry| entry.id.clone())
        .collect()
}

pub(crate) fn recovery_menu_label(count: usize) -> String {
    if count == 1 {
        t("1 failed recording to recover…").to_owned()
    } else {
        tf!("{count} failed recordings to recover…", count = count)
    }
}

pub(crate) fn recent_menu_label(text: &str, application: Option<&str>) -> String {
    const MAX_PREVIEW_CHARS: usize = 44;
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut preview: String = collapsed.chars().take(MAX_PREVIEW_CHARS).collect();
    if collapsed.chars().count() > MAX_PREVIEW_CHARS {
        preview.push('…');
    }
    match application.map(str::trim).filter(|app| !app.is_empty()) {
        Some(app) => format!("{preview} · {app}"),
        None => preview,
    }
}

pub(crate) fn status_headline(
    phase: IconPhase,
    ready_to_paste: bool,
    permissions_missing: bool,
    mode: crate::app_settings::DictationMode,
    dictation: Option<&str>,
) -> String {
    use crate::app_settings::DictationMode;
    match phase {
        IconPhase::Recording => return t("Recording…").into(),
        IconPhase::Processing => return t("Transcribing…").into(),
        IconPhase::Idle => {}
    }
    if permissions_missing {
        return t("Dictation needs permissions").into();
    }
    if ready_to_paste {
        return t("Dictation ready to paste").into();
    }
    match dictation {
        Some(shortcut) => tf!(
            "{gesture} {shortcut} to dictate",
            gesture = match mode {
                DictationMode::TapOrHold => t("Tap or hold"),
                DictationMode::Hold => t("Hold"),
                DictationMode::DoubleTap => t("Double-tap"),
            },
            shortcut = shortcut
        ),
        None => t("Ready to dictate").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_offers_only_recent_unrecovered_failures_newest_first() {
        let now = 1_000 * RECENT_FAILURE_WINDOW_MS;
        let entry = |id: char, age: u64, status: &str, busy: bool| {
            let mut entry: crate::recording_recovery::RecoveryEntry =
                serde_json::from_value(serde_json::json!({
                    "version": 1,
                    "id": id.to_string().repeat(32),
                    "timestamp_ms": now - age,
                    "audio_ms": 1000,
                    "status": status,
                    "message": null,
                    "text": null,
                }))
                .unwrap();
            entry.busy = busy;
            entry
        };
        let entries = [
            entry('a', 60_000, "failed", false),
            entry('b', 120_000, "pending", false),
            entry('c', 0, "failed", true),
            entry('d', 0, "recovered", false),
            entry('e', RECENT_FAILURE_WINDOW_MS, "failed", false),
            entry('f', RECENT_FAILURE_WINDOW_MS + 1, "failed", false),
            entry('1', 4 * 24 * 60 * 60 * 1000, "failed", false),
        ];
        let ids: Vec<_> = recent_failures(&entries, now)
            .into_iter()
            .map(|id| id.chars().next().unwrap())
            .collect();
        assert_eq!(ids, ['a', 'b', 'e']);
        assert!(recent_failures(&entries[3..4], now).is_empty());
    }

    #[test]
    fn menu_labels_format_recovery_counts_and_truncate_recent_dictations() {
        assert_eq!(recovery_menu_label(1), "1 failed recording to recover…");
        assert_eq!(recovery_menu_label(3), "3 failed recordings to recover…");
        assert_eq!(
            recent_menu_label("hello\n  world", Some("Notes")),
            "hello world · Notes"
        );
        let long = "a".repeat(60);
        let formatted = recent_menu_label(&long, None);
        assert!(formatted.ends_with('…'));
        assert_eq!(formatted.chars().count(), 45);
    }
}
