//! API keys in the login Keychain, through `/usr/bin/security`.

use color_eyre::Result;
use color_eyre::eyre::bail;

use crate::openrouter::KEYCHAIN_SERVICE;

/// Outcome of reading one secret. Only `Found` ever involved decrypting it.
pub enum SecretRead {
    Found(String),
    Missing,
    /// The item exists but macOS refused it (Deny, Cancel, or no reply).
    Unavailable,
}

// Hex is self-signed without a Team ID, so macOS binds Keychain items that Hex
// itself creates or reads to the exact build and asks for the login password
// after every update. Items are therefore owned and read by Apple's
// `/usr/bin/security`, whose identity never changes. Secrets only travel
// through its stdin and stdout pipes, never argv, files or diagnostics. Any
// process of this user can ask the same tool for the item; that trade-off was
// chosen deliberately to stop the prompts.
const SECURITY_TOOL: &str = "/usr/bin/security";
/// `security` exits with this status when no matching item exists.
const SECURITY_NOT_FOUND: i32 = 44;

/// One `security -i` command. Accounts are fixed provider ids and secrets are
/// already validated, but both are checked again so nothing can break out of
/// the quoted argument the tool parses from stdin.
fn security_command(action: &str, account: &str, secret: Option<&str>) -> Result<String> {
    let plain = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    if !plain(account) || !plain(KEYCHAIN_SERVICE) {
        bail!("Invalid Keychain account.");
    }
    let mut command = format!("{action} -s {} -a {account}", KEYCHAIN_SERVICE);
    if let Some(secret) = secret {
        if secret.is_empty()
            || !secret.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'|')
            })
        {
            bail!("The key has an invalid format.");
        }
        command.push_str(&format!(" -w \"{secret}\""));
    }
    command.push('\n');
    Ok(command)
}

fn run_security(command: &str) -> Option<std::process::Output> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    if cfg!(test) {
        return None;
    }
    let mut child = Command::new(SECURITY_TOOL)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    // Dropping stdin after the one command ends the interactive session.
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(command.as_bytes()).is_ok());
    let output = child.wait_with_output().ok()?;
    written.then_some(output)
}

/// Saves or replaces one secret in an item owned by `/usr/bin/security`.
pub fn store_secret(account: &str, secret: &str) -> Result<()> {
    let command = security_command("add-generic-password -U", account, Some(secret))?;
    match run_security(&command) {
        Some(output) if output.status.success() => Ok(()),
        _ => bail!("The Keychain did not accept the key."),
    }
}

pub fn delete_secret(account: &str) -> Result<()> {
    let command = security_command("delete-generic-password", account, None)?;
    match run_security(&command) {
        Some(output)
            if output.status.success() || output.status.code() == Some(SECURITY_NOT_FOUND) =>
        {
            Ok(())
        }
        _ => bail!("Could not remove the key from the Keychain."),
    }
}

/// Decrypts one secret through `/usr/bin/security`. The first read of an item
/// that an older Hex created asks once; "Always Allow" lets the tool read it
/// across every later update. Call only when the key is needed for a request
/// or an explicit user action.
pub fn read_secret(account: &str) -> SecretRead {
    let Ok(command) = security_command("find-generic-password -w", account, None) else {
        return SecretRead::Missing;
    };
    match run_security(&command) {
        Some(output) if output.status.success() => String::from_utf8(output.stdout)
            .ok()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
            .map_or(SecretRead::Missing, SecretRead::Found),
        Some(output) if output.status.code() == Some(SECURITY_NOT_FOUND) => SecretRead::Missing,
        _ => SecretRead::Unavailable,
    }
}

/// Whether an item exists, from its attributes alone. Attributes are not
/// protected by the item's access list, so this never shows a prompt.
pub fn item_exists(account: &str) -> bool {
    if cfg!(test) {
        return false;
    }
    use security_framework::item::{ItemClass, ItemSearchOptions};
    ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(KEYCHAIN_SERVICE)
        .account(account)
        .load_attributes(true)
        .limit(1)
        .search()
        .is_ok_and(|results| !results.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_tool_commands_quote_only_validated_values() {
        assert_eq!(
            security_command("find-generic-password -w", "openrouter", None).unwrap(),
            "find-generic-password -w -s hex-openrouter -a openrouter\n"
        );
        assert_eq!(
            security_command("add-generic-password -U", "meta", Some("LLM|abc+/=._-9")).unwrap(),
            "add-generic-password -U -s hex-openrouter -a meta -w \"LLM|abc+/=._-9\"\n"
        );
        for secret in [
            "",
            "with space",
            "quote\"break",
            "back\\slash",
            "new\nline",
            "semi;colon",
        ] {
            assert!(
                security_command("add-generic-password -U", "openai", Some(secret)).is_err(),
                "{secret:?}"
            );
        }
        for account in ["", "open router", "a;b", "a\"b"] {
            assert!(security_command("delete-generic-password", account, None).is_err());
        }
    }
}
