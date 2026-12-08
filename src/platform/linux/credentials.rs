//! API keys in the Linux Secret Service (GNOME Keyring / KWallet / KeePassXC)
//! via `secret-tool`. Secrets travel only through stdin/stdout, never argv,
//! logs or temporary files.

use std::io::Write;
use std::process::{Command, Stdio};

use color_eyre::Result;
use color_eyre::eyre::bail;

use crate::openrouter::KEYCHAIN_SERVICE;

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

pub fn read_secret(account: &str) -> SecretRead {
    if cfg!(test) || validate_account(account).is_err() {
        return SecretRead::Missing;
    }
    let output = match Command::new("secret-tool")
        .args(["lookup", "service", KEYCHAIN_SERVICE, "account", account])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(_) => return SecretRead::Missing,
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
    // `secret-tool search` checks attributes and exits 0 when a matching item
    // exists without printing the secret value.
    Command::new("secret-tool")
        .args(["search", "service", KEYCHAIN_SERVICE, "account", account])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn store_secret(account: &str, secret: &str) -> Result<()> {
    if cfg!(test) {
        bail!("System keyring writes are disabled in tests.");
    }
    validate_account(account)?;
    let label = format!("Endu ({account})");
    let mut child = Command::new("secret-tool")
        .args([
            "store",
            "--label",
            &label,
            "service",
            KEYCHAIN_SERVICE,
            "account",
            account,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| {
            color_eyre::eyre::eyre!(
                "Could not run `secret-tool`. Install `libsecret-tools` or use an API key environment variable."
            )
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut bytes = secret.as_bytes().to_vec();
        let write_result = stdin.write_all(&bytes);
        wipe(&mut bytes);
        write_result?;
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("Could not save the key in the system keyring.");
    }
    Ok(())
}

pub fn delete_secret(account: &str) -> Result<()> {
    if cfg!(test) {
        bail!("System keyring deletes are disabled in tests.");
    }
    validate_account(account)?;
    let status = Command::new("secret-tool")
        .args(["clear", "service", KEYCHAIN_SERVICE, "account", account])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| color_eyre::eyre::eyre!("Could not run `secret-tool`."))?;
    if !status.success() {
        bail!("Could not remove the key from the system keyring.");
    }
    Ok(())
}
