#![cfg_attr(target_os = "linux", allow(dead_code, unused_imports))]

//! The `platform` API on targets without a native port yet. Each item keeps
//! the macOS signature and does the least surprising thing: report nothing
//! special, change nothing, or fail with a clear error. The Linux port
//! replaces items from this file with real modules.

pub mod app {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};

    pub fn on_main_thread() -> bool {
        true
    }

    pub fn attach_parent_console() {}

    pub fn complete_startup_notification() {}

    pub const HAS_DOCK: bool = false;

    pub fn play_alert(_sound: &str, _volume: f32) {}

    pub fn reduce_motion() -> bool {
        false
    }

    // Kept for the session only until the port persists them.
    static PREFERENCES: LazyLock<Mutex<HashMap<String, String>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub fn preference(key: &str) -> Option<String> {
        PREFERENCES.lock().ok()?.get(key).cloned()
    }

    pub fn set_preference(key: &str, value: &str) {
        if let Ok(mut preferences) = PREFERENCES.lock() {
            preferences.insert(key.to_owned(), value.to_owned());
        }
    }

    pub fn set_dock_icon_visible(_visible: bool) {}

    pub fn prioritize_current_thread() {}

    pub fn hide_application() {}

    pub fn show_about_panel() {}
}

pub mod appearance {
    pub fn set_application_appearance(_dark: Option<bool>) {}

    pub fn system_is_dark() -> bool {
        false
    }
}

pub mod keyboard {
    use color_eyre::eyre::{Result, bail};

    /// The virtual key code that types `character` on the current layout.
    pub fn key_code_for(character: char) -> Result<u16> {
        bail!("no keyboard layout support for {character:?} on this platform yet")
    }

    pub fn initialize_layout() -> Result<()> {
        Ok(())
    }

    pub fn observe_layout_changes() {}
}

pub mod keycaps {
    use crate::app_settings::{ModifierKey, ModifierSide};

    pub const DICTATION_OPTION_SIDE: ModifierSide = ModifierSide::Either;

    /// The keycap a shortcut shows for a modifier, as PC keyboards label
    /// them.
    pub fn modifier_keycap(key: ModifierKey, side: Option<ModifierSide>) -> &'static str {
        let side = side.unwrap_or_default();
        match (key, side) {
            (ModifierKey::Function, _) => "Fn",
            (ModifierKey::Control, ModifierSide::Left) => "LCtrl",
            (ModifierKey::Control, ModifierSide::Right) => "RCtrl",
            (ModifierKey::Control, ModifierSide::Either) => "Ctrl",
            (ModifierKey::Option, ModifierSide::Left) => "LAlt",
            (ModifierKey::Option, ModifierSide::Right) => "RAlt",
            (ModifierKey::Option, ModifierSide::Either) => "Alt",
            (ModifierKey::Shift, ModifierSide::Left) => "L⇧",
            (ModifierKey::Shift, ModifierSide::Right) => "R⇧",
            (ModifierKey::Shift, ModifierSide::Either) => "⇧",
            (ModifierKey::Command, ModifierSide::Left) => "LSuper",
            (ModifierKey::Command, ModifierSide::Right) => "RSuper",
            (ModifierKey::Command, ModifierSide::Either) => "Super",
        }
    }
}

/// Until a port names its own places, other targets keep the macOS wording.
#[path = "macos/text.rs"]
pub mod text;

pub mod permissions {
    use crate::onboarding::PermissionState;

    pub const SYSTEM_GRANTS: bool = false;

    // Windows and Linux have no Input Monitoring or Accessibility grants for
    // desktop apps; a denied microphone surfaces when capture opens.
    pub fn microphone() -> PermissionState {
        PermissionState::Ready
    }

    pub fn input_monitoring() -> PermissionState {
        PermissionState::Ready
    }

    pub fn accessibility() -> PermissionState {
        PermissionState::Ready
    }

    pub fn request_microphone() {}

    pub fn open_permission_settings(_permission: &str) {}
}

pub mod clamshell {
    /// Whether a laptop lid is closed; read as open until a port knows.
    pub fn closed() -> bool {
        false
    }

    pub fn watch() {}
}

pub mod recording_environment {
    use crate::volume_fade::{VolumeDevice, VolumeState};

    /// Keeps the system awake while held. No-op until a port implements it.
    pub struct PreventSleep;

    impl PreventSleep {
        pub fn start() -> std::io::Result<Self> {
            Err(std::io::Error::other(
                "idle-sleep prevention is not available on this platform yet",
            ))
        }
    }

    /// The default output device's volume; unavailable until a port.
    pub struct OutputVolume;

    impl OutputVolume {
        pub fn default_output() -> Option<Self> {
            None
        }
    }

    impl VolumeDevice for OutputVolume {
        fn is_current_output(&mut self) -> bool {
            false
        }
        fn read(&mut self) -> Option<VolumeState> {
            None
        }
        fn write(&mut self, _volume: f32) -> bool {
            false
        }
    }

    #[derive(Debug, Default)]
    pub struct PausedMedia;

    impl PausedMedia {
        pub fn is_empty(&self) -> bool {
            true
        }

        pub fn clear(&mut self) {}
    }

    pub fn pause_media() -> PausedMedia {
        PausedMedia
    }

    pub fn resume_media(_paused: &PausedMedia) {}
}

pub mod foreground {
    use color_eyre::eyre::{Result, bail};

    /// A running application instance.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Application;

    impl Application {
        pub fn capture() -> Result<Self> {
            bail!("foreground application tracking is not available on this platform yet")
        }

        pub fn current_process_id(&self) -> Option<i32> {
            None
        }

        pub fn bundle_path(&self) -> Option<std::path::PathBuf> {
            None
        }

        pub fn name(&self) -> Option<String> {
            None
        }
    }

    /// Calls back whenever another application becomes active.
    pub struct ActivationObserver;

    impl ActivationObserver {
        pub fn start(_callback: impl Fn() + Send + 'static) -> Self {
            Self
        }
    }
}

pub mod audio {
    use crate::audio::InputTransport;
    #[cfg(not(target_os = "linux"))]
    pub(crate) use crate::microphone::default_input_choices as input_choices;
    #[cfg(not(target_os = "linux"))]
    pub(crate) use crate::microphone::name_only_selection_id as input_selection_id;
    #[cfg(not(target_os = "linux"))]
    pub(crate) use crate::microphone::unchanged_input_label as input_label;

    /// A monotonic clock for capture boundaries. A port must use the clock
    /// its audio callbacks and input events report, or boundaries drift.
    pub fn clock_nanos() -> u64 {
        static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let elapsed = ORIGIN.get_or_init(std::time::Instant::now).elapsed();
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    }

    pub fn watch_hardware_changes() -> bool {
        false
    }

    pub fn input_transport(_device: &cpal::Device) -> InputTransport {
        InputTransport::Other
    }
}

pub mod paste {
    use std::path::Path;

    use color_eyre::eyre::{Result, bail};

    /// Nothing to put back: this clipboard never holds anything.
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct ClipboardSnapshot;

    pub struct Clipboard;

    impl Clipboard {
        pub fn system() -> Self {
            Self
        }

        pub fn change_count(&self) -> isize {
            0
        }

        pub fn capture(&self) -> Result<ClipboardSnapshot> {
            Ok(ClipboardSnapshot)
        }

        pub fn write_text(&self, _text: &str) -> Result<()> {
            bail!("the clipboard is not available on this platform yet")
        }

        pub fn restore(&self, _snapshot: &ClipboardSnapshot) -> Result<()> {
            Ok(())
        }
    }

    pub fn can_inject() -> bool {
        true
    }

    pub fn post_paste(_pid: i32) -> Result<()> {
        bail!("pasting is not available on this platform yet")
    }

    pub fn post_return(_pid: i32) -> Result<()> {
        bail!("posting Return is not available on this platform yet")
    }

    pub fn type_text(_text: &str, _pid: i32) -> Result<()> {
        bail!("typing is not available on this platform yet")
    }

    pub fn types_instead_of_pasting(_install: &Path) -> bool {
        false
    }
}

pub mod input_state {
    pub fn hid_flags() -> u64 {
        0
    }

    pub fn session_flags() -> u64 {
        0
    }

    pub fn key_down(_hid: bool, _code: u16) -> bool {
        false
    }
}

pub mod event_tap {
    use std::sync::Arc;
    use std::sync::mpsc::Receiver;

    use color_eyre::eyre::{Result, bail};

    use crate::doorbell::Doorbell;
    use crate::suppression::{
        InputActivity, ObservedInputEvent, PendingInputAcknowledgement, PendingInputEvents,
    };

    /// The global input source that feeds the shortcut machine.
    pub struct InputMonitor {
        pub events: Receiver<ObservedInputEvent>,
        pub activity: InputActivity,
        pending: PendingInputEvents,
    }

    impl InputMonitor {
        pub fn start(_wake: Arc<Doorbell>) -> Result<Self> {
            bail!("global shortcuts are not available on this platform yet")
        }

        pub fn set_escape_cancels(&self, _enabled: bool) {}

        pub fn set_suspended(&self, _suspended: bool) {}

        pub fn reset_submit_guard(&self, _locked: bool) {}

        pub fn submit_epoch(&self) -> u64 {
            0
        }

        pub fn pending_events(&self) -> PendingInputEvents {
            self.pending.clone()
        }

        pub fn acknowledge_after(
            &self,
            event: ObservedInputEvent,
        ) -> PendingInputAcknowledgement<'_> {
            PendingInputAcknowledgement {
                pending: &self.pending,
                sequence: event.sequence,
            }
        }
    }
}

pub mod credentials {
    use color_eyre::Result;
    use color_eyre::eyre::bail;

    /// Outcome of reading one secret. Only `Found` ever involved decrypting it.
    pub enum SecretRead {
        Found(String),
        Missing,
        Unavailable,
    }

    // Until the port adds a credential store, keys come only from the
    // provider's API key environment variable.
    pub fn read_secret(_account: &str) -> SecretRead {
        SecretRead::Missing
    }

    pub fn item_exists(_account: &str) -> bool {
        false
    }

    pub fn store_secret(_account: &str, _secret: &str) -> Result<()> {
        bail!(
            "No credential store on this platform yet; use the provider's API key environment variable."
        )
    }

    pub fn delete_secret(_account: &str) -> Result<()> {
        bail!("No credential store on this platform yet.")
    }
}

pub mod dictation_hud {
    use std::sync::Arc;

    use crate::dictation_indicator::DictationIndicatorEvent;

    /// The floating dictation HUD; not drawn until the port adds one.
    pub struct DictationIndicatorUi;

    impl DictationIndicatorUi {
        pub fn new(_on_cancel_processing: Arc<dyn Fn() + Send + Sync>) -> Self {
            Self
        }

        pub fn handle(&mut self, _event: DictationIndicatorEvent, _cx: &mut gpui::App) {}

        pub fn follow_pointer(&mut self, _cx: &mut gpui::App) {}

        pub fn is_at_rest(&self) -> bool {
            true
        }
    }
}

pub mod hud_screen {
    use crate::hud_settings::MonitorChoice;

    pub fn monitors() -> Vec<MonitorChoice> {
        Vec::new()
    }
}

pub mod login_item {
    use color_eyre::eyre::{Result, bail};

    use crate::login_item::LoginItemStatus;

    pub fn status() -> Result<LoginItemStatus> {
        bail!("Launch at Login is not available on this platform yet")
    }

    pub fn set_enabled(_enabled: bool) -> Result<LoginItemStatus> {
        status()
    }

    pub fn open_settings() {}
}

pub mod paste_notice {
    /// The "ready to paste" notice beside the pointer.
    pub struct PasteNotice;

    impl PasteNotice {
        pub fn new() -> Result<Self, &'static str> {
            Err("the paste notice is not available on this platform yet")
        }

        pub fn show(&mut self, _copied_to_clipboard: bool) {}

        pub fn hide(&mut self) {}

        pub fn is_at_rest(&self) -> bool {
            true
        }

        pub fn maintain(&mut self) {}
    }
}

pub mod permission_guide {
    pub(crate) fn show_input_monitoring() {}

    pub(crate) fn show_accessibility() {}
}

pub mod status_item {
    use std::sync::mpsc::Receiver;

    use color_eyre::eyre::{Result, bail};

    use crate::dictation_indicator::DictationIndicatorEvent;
    use crate::status_item::StatusItemAction;

    pub fn install() -> Result<Receiver<StatusItemAction>> {
        bail!("the menu bar item is not available on this platform yet")
    }

    pub fn set_stores(
        _history: Option<crate::history::History>,
        _recovery: Option<crate::recording_recovery::RecordingRecovery>,
    ) {
    }

    pub fn installed() -> bool {
        false
    }

    pub fn handle_indicator(_event: DictationIndicatorEvent) {}

    pub fn animate() {}

    pub fn is_animating() -> bool {
        false
    }

    pub fn set_ready_to_paste(_ready: bool) {}

    pub fn set_pending_update(_version: Option<String>) {}
}

pub mod update_check {
    use std::path::{Path, PathBuf};

    pub fn bundle_path() -> Option<PathBuf> {
        None
    }

    pub fn pending_update() -> Option<String> {
        None
    }

    pub fn relaunch_and_quit(_bundle: &Path) -> bool {
        false
    }
}
