use std::fs::{self, OpenOptions};
use std::path::Path;

pub use crate::platform::permissions::{open_permission_settings, request_microphone};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PermissionState {
    Ready,
    NeedsRequest,
    NeedsSettings,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PermissionKind {
    Microphone,
    InputMonitoring,
    Accessibility,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PermissionAction {
    RequestMicrophone,
    OpenMicrophoneSettings,
    OpenInputMonitoringSettings,
    OpenAccessibilitySettings,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PermissionWarning {
    pub kind: PermissionKind,
    pub action: PermissionAction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SetupStatus {
    pub microphone: PermissionState,
    pub input_monitoring: PermissionState,
    pub accessibility: PermissionState,
    pub api_key: bool,
}

impl SetupStatus {
    pub fn ready(self) -> bool {
        self.microphone == PermissionState::Ready
            && self.input_monitoring == PermissionState::Ready
            && self.accessibility == PermissionState::Ready
            && self.api_key
    }
}

pub fn permission_warnings(status: SetupStatus) -> Vec<PermissionWarning> {
    let mut warnings = Vec::with_capacity(3);
    match status.microphone {
        PermissionState::Ready => {}
        PermissionState::NeedsRequest => warnings.push(PermissionWarning {
            kind: PermissionKind::Microphone,
            action: PermissionAction::RequestMicrophone,
        }),
        PermissionState::NeedsSettings => warnings.push(PermissionWarning {
            kind: PermissionKind::Microphone,
            action: PermissionAction::OpenMicrophoneSettings,
        }),
    }
    if status.input_monitoring != PermissionState::Ready {
        warnings.push(PermissionWarning {
            kind: PermissionKind::InputMonitoring,
            action: PermissionAction::OpenInputMonitoringSettings,
        });
    }
    if status.accessibility != PermissionState::Ready {
        warnings.push(PermissionWarning {
            kind: PermissionKind::Accessibility,
            action: PermissionAction::OpenAccessibilitySettings,
        });
    }
    warnings
}

pub fn completion_recorded() -> bool {
    let Ok(directory) = crate::app_paths::support_dir() else {
        return false;
    };
    completion_recorded_at(&directory)
}

pub fn record_completion() -> color_eyre::Result<()> {
    let directory = crate::app_paths::support_dir()?;
    record_completion_at(&directory)
}

pub(crate) fn completion_recorded_at(directory: &Path) -> bool {
    if directory.join("onboarding-complete").is_file() {
        return true;
    }
    if directory.join("onboarding-pending").is_file() || !directory.join("settings.json").is_file()
    {
        return false;
    }
    if let Err(error) = record_completion_at(directory) {
        tracing::warn!(%error, "could not migrate onboarding completion");
    }
    true
}

pub(crate) fn record_pending_at(directory: &Path) -> color_eyre::Result<()> {
    fs::create_dir_all(directory)?;
    let path = directory.join("onboarding-pending");
    let file = crate::platform::fs::owner_only(
        OpenOptions::new().create(true).truncate(false).write(true),
    )
    .open(&path)?;
    crate::platform::fs::restrict_to_owner(&path)?;
    file.sync_all()?;
    drop(file);
    crate::platform::fs::sync_dir(directory)?;
    Ok(())
}

pub(crate) fn record_completion_at(directory: &Path) -> color_eyre::Result<()> {
    fs::create_dir_all(directory)?;
    let destination = directory.join("onboarding-complete");
    let temporary = directory.join(".onboarding-complete.tmp");
    {
        let file = crate::platform::fs::owner_only(
            OpenOptions::new().create(true).truncate(true).write(true),
        )
        .open(&temporary)?;
        crate::platform::fs::restrict_to_owner(&temporary)?;
        file.sync_all()?;
    }
    fs::rename(temporary, destination)?;
    crate::platform::fs::sync_dir(directory)?;
    Ok(())
}

/// Permission health plus whether a selected provider key is available. The key
/// lookup may touch the Keychain, so callers poll this off the hot path.
pub fn status() -> SetupStatus {
    status_with_api_key(crate::providers::is_configured())
}

pub fn status_with_api_key(api_key: bool) -> SetupStatus {
    use crate::platform::permissions;
    SetupStatus {
        microphone: permissions::microphone(),
        input_monitoring: permissions::input_monitoring(),
        accessibility: permissions::accessibility(),
        api_key,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictation_setup_needs_every_permission_and_a_key() {
        let mut status = SetupStatus {
            microphone: PermissionState::Ready,
            input_monitoring: PermissionState::Ready,
            accessibility: PermissionState::Ready,
            api_key: true,
        };
        assert!(status.ready());
        status.api_key = false;
        assert!(!status.ready());
        status.api_key = true;
        status.microphone = PermissionState::NeedsRequest;
        assert!(!status.ready());
        status.microphone = PermissionState::Ready;
        status.input_monitoring = PermissionState::NeedsSettings;
        assert!(!status.ready());
        status.input_monitoring = PermissionState::Ready;
        status.accessibility = PermissionState::NeedsSettings;
        assert!(!status.ready());
    }

    #[test]
    fn healthy_permissions_have_no_warning_projection() {
        assert!(permission_warnings(ready_status()).is_empty());
    }

    #[test]
    fn warning_projection_preserves_permission_order_and_actions() {
        let warnings = permission_warnings(SetupStatus {
            microphone: PermissionState::NeedsRequest,
            input_monitoring: PermissionState::NeedsSettings,
            accessibility: PermissionState::NeedsSettings,
            ..ready_status()
        });
        assert_eq!(
            warnings,
            [
                PermissionWarning {
                    kind: PermissionKind::Microphone,
                    action: PermissionAction::RequestMicrophone,
                },
                PermissionWarning {
                    kind: PermissionKind::InputMonitoring,
                    action: PermissionAction::OpenInputMonitoringSettings,
                },
                PermissionWarning {
                    kind: PermissionKind::Accessibility,
                    action: PermissionAction::OpenAccessibilitySettings,
                },
            ]
        );
    }

    #[test]
    fn denied_microphone_maps_to_settings_in_warning_projection() {
        let warning = permission_warnings(SetupStatus {
            microphone: PermissionState::NeedsSettings,
            ..ready_status()
        });
        assert_eq!(warning[0].action, PermissionAction::OpenMicrophoneSettings);
    }

    #[cfg(unix)]
    #[test]
    fn existing_rust_settings_migrate_onboarding_completion() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("hex-onboarding-migration-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("settings.json"), b"{}").unwrap();

        assert!(completion_recorded_at(&directory));
        let marker = directory.join("onboarding-complete");
        assert!(marker.is_file());
        assert_eq!(
            fs::metadata(marker).unwrap().permissions().mode() & 0o777,
            0o600
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn fresh_install_does_not_skip_onboarding() {
        let directory =
            std::env::temp_dir().join(format!("hex-onboarding-fresh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();

        assert!(!completion_recorded_at(&directory));
        assert!(!directory.join("onboarding-complete").exists());

        fs::remove_dir_all(directory).unwrap();
    }

    fn ready_status() -> SetupStatus {
        SetupStatus {
            microphone: PermissionState::Ready,
            input_monitoring: PermissionState::Ready,
            accessibility: PermissionState::Ready,
            api_key: true,
        }
    }
}
