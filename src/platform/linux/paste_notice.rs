//! A brief, non-activating desktop notification when auto-paste is deferred
//! or copied, via `org.freedesktop.Notifications` over D-Bus (`zbus`) with
//! `notify-send` as fallback. Closes itself after 5 s and never keeps the
//! UI loop turning.

use std::collections::HashMap;

use zbus::zvariant::Value;

use super::util::{IPC_TIMEOUT, run_status};
use crate::i18n::t;

fn send_dbus_notification(title: &str, body: &str) -> bool {
    let Ok(builder) = zbus::blocking::connection::Builder::session() else {
        return false;
    };
    let Ok(conn) = builder.method_timeout(IPC_TIMEOUT).build() else {
        return false;
    };
    let actions: Vec<&str> = Vec::new();
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("transient", Value::from(true));
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "Endu", 0_u32, "endu", title, body, actions, hints, 5_000_i32,
        ),
    )
    .is_ok()
}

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
                if send_dbus_notification(title, &body) {
                    return;
                }
                let _ = run_status(
                    "notify-send",
                    &[
                        "--app-name=Endu",
                        "--expire-time=5000",
                        "--hint=int:transient:1",
                        title,
                        &body,
                    ],
                    None,
                    IPC_TIMEOUT,
                );
            });
    }

    pub fn hide(&mut self) {}

    pub fn is_at_rest(&self) -> bool {
        true
    }

    pub fn maintain(&mut self) {}
}
