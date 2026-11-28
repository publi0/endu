//! The `platform` API on targets without a native port yet. Each item keeps
//! the macOS signature and does the least surprising thing: report nothing
//! special, change nothing, or fail with a clear error. A Windows or Linux
//! port replaces this file with a real module; nothing here ships.

pub mod app {
    pub fn set_dock_icon_visible(_visible: bool) {}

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
}

pub mod permissions {
    use crate::onboarding::PermissionState;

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
        pub fn start(_callback: impl Fn() + 'static) -> Self {
            Self
        }
    }
}

pub mod audio {
    use crate::audio::InputTransport;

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
    use color_eyre::eyre::{Result, bail};

    use crate::paste::{PasteOptions, PasteOutcome};
    use crate::suppression::InputActivity;

    /// Delivers transcripts into the foreground application.
    pub struct Paster;

    impl Paster {
        pub fn new(_activity: InputActivity) -> Self {
            Self
        }

        pub fn prepare(&mut self) {}

        pub fn paste(
            &mut self,
            _text: &str,
            _target: &crate::context::ContextSnapshot,
            _options: PasteOptions,
            _commit: impl Fn() -> bool,
        ) -> Result<PasteOutcome> {
            bail!("pasting is not available on this platform yet")
        }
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
