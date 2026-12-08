//! Launch at Login via XDG Autostart (`~/.config/autostart/endu.desktop`).

use std::fs;
use std::path::PathBuf;

use color_eyre::eyre::{Result, eyre};

use super::parsers::{autostart_desktop_enabled, format_autostart_desktop, strip_deleted_suffix};
use crate::login_item::LoginItemStatus;

fn autostart_path() -> Result<PathBuf> {
    let config_dir = dirs::config_dir()
        .ok_or_else(|| eyre!("could not locate the user's XDG config directory"))?;
    Ok(config_dir.join("autostart").join("endu.desktop"))
}

fn current_executable() -> Result<String> {
    let raw = std::env::current_exe()?.to_string_lossy().into_owned();
    Ok(strip_deleted_suffix(&raw).to_owned())
}

pub fn status() -> Result<LoginItemStatus> {
    let path = autostart_path()?;
    let Ok(content) = fs::read_to_string(&path) else {
        return Ok(LoginItemStatus::Disabled);
    };
    let executable = current_executable()?;
    if autostart_desktop_enabled(&content, &executable) {
        Ok(LoginItemStatus::Enabled)
    } else {
        Ok(LoginItemStatus::Disabled)
    }
}

pub fn set_enabled(enabled: bool) -> Result<LoginItemStatus> {
    let path = autostart_path()?;
    if enabled {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let executable = current_executable()?;
        let content = format_autostart_desktop(&executable);
        crate::app_paths::write_private_file_atomic(&path, content.as_bytes())?;
    } else if path.exists() {
        fs::remove_file(&path)?;
    }
    status()
}

pub fn open_settings() {}
