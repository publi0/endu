//! API keys in the Linux Secret Service (GNOME Keyring / KWallet / KeePassXC).
//!
//! Existence checks query `org.freedesktop.Secret.Service.SearchItems` via
//! `gdbus` so they read only attributes and never decrypt or trigger a keyring
//! unlock prompt. Secrets travel only through stdin/stdout of `secret-tool`,
//! never argv, logs or temporary files.

use color_eyre::Result;
use color_eyre::eyre::bail;

use super::parsers::{SecretSearchResult, parse_secret_search_items};
use super::util::{IPC_TIMEOUT, run_output, run_status};
use crate::openrouter::KEYCHAIN_SERVICE;

/// Writes may make the Secret Service daemon show an unlock prompt (for
/// example a login keyring left locked by autologin or a password change),
/// so store/delete get human time to answer it instead of the 1.5s IPC
/// bound used for non-interactive attribute lookups. Key operations run on
/// a background thread, so this never freezes the interface.
const KEYRING_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Outcome of reading one secret. Only `Found` ever involved decrypting it.
pub enum SecretRead {
    Found(String),
    Missing,
    /// The keyring is locked or unavailable.
    Unavailable,
}

fn validate_account(account: &str) -> Result<()> {
    let plain = !account.is_empty()
        && account
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if !plain {
        bail!("Invalid credential account.");
    }
    Ok(())
}

fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: `byte` is a valid writable reference inside `bytes`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Queries Secret Service attributes via `SearchItems` without unlocking or
/// decrypting any item.
fn search_items(account: &str) -> Option<SecretSearchResult> {
    let attrs = format!("{{'service': '{KEYCHAIN_SERVICE}', 'account': '{account}'}}");
    let output = run_output(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.freedesktop.secrets",
            "--object-path",
            "/org/freedesktop/secrets",
            "--method",
            "org.freedesktop.Secret.Service.SearchItems",
            &attrs,
        ],
        None,
        IPC_TIMEOUT,
    )?;
    if !output.status.success() {
        return None;
    }
    parse_secret_search_items(&String::from_utf8_lossy(&output.stdout))
}

pub fn read_secret(account: &str) -> SecretRead {
    if cfg!(test) || validate_account(account).is_err() {
        return SecretRead::Missing;
    }
    // Check lock/presence state first so a locked keyring reports Unavailable
    // instead of silently looking like Missing.
    if let Some(found) = search_items(account) {
        if !found.has_unlocked && !found.has_locked {
            return SecretRead::Missing;
        }
        if !found.has_unlocked && found.has_locked {
            return SecretRead::Unavailable;
        }
    }
    let Some(output) = run_output(
        "secret-tool",
        &["lookup", "service", KEYCHAIN_SERVICE, "account", account],
        None,
        IPC_TIMEOUT,
    ) else {
        return SecretRead::Unavailable;
    };
    if !output.status.success() {
        return if output.status.code() == Some(1) {
            SecretRead::Missing
        } else {
            SecretRead::Unavailable
        };
    }
    let mut bytes = output.stdout;
    let result = std::str::from_utf8(&bytes)
        .ok()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .map_or(SecretRead::Missing, SecretRead::Found);
    wipe(&mut bytes);
    result
}

pub fn item_exists(account: &str) -> bool {
    if cfg!(test) || validate_account(account).is_err() {
        return false;
    }
    search_items(account).is_some_and(|found| found.has_unlocked || found.has_locked)
}

pub fn store_secret(account: &str, secret: &str) -> Result<()> {
    if cfg!(test) {
        bail!("System keyring writes are disabled in tests.");
    }
    validate_account(account)?;
    let label = format!("Endu ({account})");
    let mut bytes = secret.as_bytes().to_vec();
    let ok = run_status(
        "secret-tool",
        &[
            "store",
            "--label",
            &label,
            "service",
            KEYCHAIN_SERVICE,
            "account",
            account,
        ],
        Some(&bytes),
        KEYRING_WRITE_TIMEOUT,
    );
    wipe(&mut bytes);
    if !ok {
        bail!(
            "Could not save the key in the system keyring. Make sure `secret-tool` (`libsecret`) is installed and your keyring is unlocked."
        );
    }
    Ok(())
}

pub fn delete_secret(account: &str) -> Result<()> {
    if cfg!(test) {
        bail!("System keyring deletes are disabled in tests.");
    }
    validate_account(account)?;
    if !run_status(
        "secret-tool",
        &["clear", "service", KEYCHAIN_SERVICE, "account", account],
        None,
        KEYRING_WRITE_TIMEOUT,
    ) {
        bail!("Could not remove the key from the system keyring.");
    }
    Ok(())
}
