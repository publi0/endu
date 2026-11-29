//! Launch at Login through the per-user Run key, which Settings ▸ Apps ▸
//! Startup lists and can switch off.

use color_eyre::eyre::{Result, eyre};

use super::util;
use crate::login_item::LoginItemStatus;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Settings and Task Manager record a startup entry switched off.
const APPROVED_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const VALUE: &str = "Endu";

fn command() -> Result<String> {
    let executable = std::env::current_exe()?;
    Ok(format!("\"{}\"", executable.display()))
}

/// Settings marks a disabled entry with an odd first byte.
fn switched_off(approval: Option<&[u8]>) -> bool {
    approval
        .and_then(|bytes| bytes.first())
        .is_some_and(|flag| flag & 1 != 0)
}

pub fn status() -> Result<LoginItemStatus> {
    let Some(registered) = util::user_string(RUN_KEY, VALUE) else {
        return Ok(LoginItemStatus::Disabled);
    };
    if !registered.eq_ignore_ascii_case(&command()?) {
        // Another copy of Endu registered itself; this one is not.
        return Ok(LoginItemStatus::Disabled);
    }
    if switched_off(util::user_bytes(APPROVED_KEY, VALUE).as_deref()) {
        return Ok(LoginItemStatus::RequiresApproval);
    }
    Ok(LoginItemStatus::Enabled)
}

pub fn set_enabled(enabled: bool) -> Result<LoginItemStatus> {
    if enabled {
        util::set_user_string(RUN_KEY, VALUE, &command()?)
            .map_err(|error| eyre!("could not register Endu to start with Windows ({error:?})"))?;
    } else {
        util::delete_user_value(RUN_KEY, VALUE)
            .map_err(|error| eyre!("could not stop Endu starting with Windows ({error:?})"))?;
    }
    status()
}

pub fn open_settings() {
    util::open_uri("ms-settings:startupapps");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_odd_approval_flag_means_switched_off_in_settings() {
        assert!(!switched_off(None));
        assert!(!switched_off(Some(&[])));
        assert!(!switched_off(Some(&[2, 0, 0])));
        assert!(switched_off(Some(&[3, 0, 0])));
    }
}
