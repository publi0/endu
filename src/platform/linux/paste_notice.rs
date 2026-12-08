//! A brief, non-activating desktop notification when auto-paste is deferred
//! or copied, via `notify-send`. Closes itself after 5 s and never keeps the
//! UI loop turning.

use std::process::{Command, Stdio};

use crate::i18n::t;

fn paste_last_shortcut() -> Option<String> {
    crate::app_settings::paste_last_binding()
        .filter(|binding| !binding.is_empty())
        .map(|binding| binding.keycaps().join("+"))
}

pub struct PasteNotice;

impl PasteNotice {
    pub fn new() -> Result<Self, &'static str> {
        Ok(Self)
    }

    pub fn show(&mut self, copied_to_clipboard: bool) {
        if cfg!(test) {
            return;
        }
        let (title, body) = if copied_to_clipboard {
            (
                t("Dictation copied"),
                t("Auto-paste did not complete. Press Ctrl+V\nto paste the text in the app you choose.")
                    .to_owned(),
            )
        } else if let Some(shortcut) = paste_last_shortcut() {
            (
                t("Dictation ready"),
                tf!(
                    "Auto-paste paused. Press {shortcut} to insert\nthe text in the app you choose.",
                    shortcut = shortcut
                ),
            )
        } else {
            (
                t("Dictation ready"),
                t("Auto-paste paused. Use Paste Last Dictation in the\ntray menu to insert the text in the app you choose.")
                    .to_owned(),
            )
        };
        let _ = std::thread::Builder::new()
            .name("endu-paste-notice".into())
            .spawn(move || {
                let _ = Command::new("notify-send")
                    .args([
                        "--app-name=Endu",
                        "--expire-time=5000",
                        "--hint=int:transient:1",
                        title,
                        &body,
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            });
    }

    pub fn hide(&mut self) {}

    pub fn is_at_rest(&self) -> bool {
        true
    }

    pub fn maintain(&mut self) {}
}
