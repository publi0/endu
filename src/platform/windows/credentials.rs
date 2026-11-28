//! API keys in Windows Credential Manager, as generic credentials named
//! `hex-openrouter:<provider>` and kept on this machine only.
//!
//! Credential Manager has no attribute-only read: `item_exists` reads the
//! credential, which decrypts it in this process. Only the user's own
//! processes can read these credentials, as with the macOS Keychain tool.

use color_eyre::Result;
use color_eyre::eyre::bail;
use windows::Win32::Foundation::{ERROR_NOT_FOUND, FILETIME};
use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
    CredReadW, CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

use super::util::wide;
use crate::openrouter::KEYCHAIN_SERVICE;

/// Outcome of reading one secret. Only `Found` ever involved decrypting it.
pub enum SecretRead {
    Found(String),
    Missing,
    /// The credential exists but Windows refused it.
    Unavailable,
}

/// Generic credentials hold at most 5 × 512 bytes.
const MAX_SECRET_BYTES: usize = 5 * 512;

fn target(account: &str) -> Result<Vec<u16>> {
    let plain = !account.is_empty()
        && account
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if !plain {
        bail!("Invalid credential account.");
    }
    Ok(wide(&format!("{KEYCHAIN_SERVICE}:{account}")))
}

/// The credential's bytes, freed before returning.
fn read(account: &str) -> Result<Option<Vec<u8>>, windows::core::Error> {
    let Ok(target) = target(account) else {
        return Ok(None);
    };
    let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: Valid target name; Windows allocates the credential.
    match unsafe {
        CredReadW(
            PCWSTR(target.as_ptr()),
            CRED_TYPE_GENERIC,
            None,
            &mut credential,
        )
    } {
        Ok(()) => {}
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(None),
        Err(error) => return Err(error),
    }
    // SAFETY: CredReadW succeeded, so `credential` points to a valid
    // credential whose blob holds `CredentialBlobSize` bytes until CredFree.
    let bytes = unsafe {
        let value = &*credential;
        let bytes = if value.CredentialBlob.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(value.CredentialBlob, value.CredentialBlobSize as usize)
                .to_vec()
        };
        CredFree(credential.cast());
        bytes
    };
    Ok(Some(bytes))
}

pub fn read_secret(account: &str) -> SecretRead {
    if cfg!(test) {
        return SecretRead::Missing;
    }
    match read(account) {
        Ok(Some(bytes)) => String::from_utf8(bytes)
            .ok()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
            .map_or(SecretRead::Missing, SecretRead::Found),
        Ok(None) => SecretRead::Missing,
        Err(error) => {
            tracing::warn!(code = ?error.code(), "Credential Manager refused a read");
            SecretRead::Unavailable
        }
    }
}

pub fn item_exists(account: &str) -> bool {
    !cfg!(test) && matches!(read(account), Ok(Some(_)))
}

/// Writes the credential in place: Credential Manager replaces an existing
/// one with the same name, so nothing is deleted first.
pub fn store_secret(account: &str, secret: &str) -> Result<()> {
    let target = target(account)?;
    if secret.len() > MAX_SECRET_BYTES {
        bail!("The key is too long for Windows Credential Manager.");
    }
    let user = wide(account);
    let mut blob = secret.as_bytes().to_vec();
    let credential = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_ptr().cast_mut()),
        Comment: PWSTR::null(),
        LastWritten: FILETIME::default(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: PWSTR::null(),
        UserName: PWSTR(user.as_ptr().cast_mut()),
    };
    // SAFETY: Every pointer in `credential` outlives the call.
    let result = unsafe { CredWriteW(&credential, 0) };
    blob.fill(0);
    if result.is_err() {
        bail!("Could not save the key in Windows Credential Manager.");
    }
    Ok(())
}

pub fn delete_secret(account: &str) -> Result<()> {
    let target = target(account)?;
    // SAFETY: Valid target name.
    match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) } {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
        Err(_) => bail!("Could not remove the key from Windows Credential Manager."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_use_the_keychain_service_and_reject_other_accounts() {
        assert_eq!(
            String::from_utf16_lossy(&target("openrouter").unwrap()),
            "hex-openrouter:openrouter\0"
        );
        for account in ["", "open router", "a;b", "a:b", "a\\b"] {
            assert!(target(account).is_err(), "{account:?}");
        }
    }
}
