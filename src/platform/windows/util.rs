//! Small Win32 helpers the Windows modules share: UTF-16 strings, the
//! per-user registry, COM on worker threads and opening Settings pages.

use std::cell::Cell;

use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, RPC_E_CHANGED_MODE, WIN32_ERROR,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, REG_DWORD, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

/// A NUL-terminated UTF-16 copy of `text`.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The text before the first NUL of a fixed UTF-16 buffer.
pub fn from_wide(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

struct ComGuard {
    joined: Cell<bool>,
    should_uninitialize: Cell<bool>,
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninitialize.get() {
            // SAFETY: Balances the `CoInitializeEx` that succeeded on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Joins the process-wide multithreaded apartment on this thread, once, and
/// balances `CoInitializeEx` with `CoUninitialize` when the thread exits.
pub fn ensure_com() {
    thread_local! {
        static GUARD: ComGuard = const {
            ComGuard {
                joined: Cell::new(false),
                should_uninitialize: Cell::new(false),
            }
        };
    }
    GUARD.with(|guard| {
        if !guard.joined.get() {
            // SAFETY: Plain apartment initialization for the calling thread.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() {
                guard.joined.set(true);
                guard.should_uninitialize.set(true);
            } else if hr == RPC_E_CHANGED_MODE {
                // Already initialized as STA; usable without calling CoUninitialize.
                guard.joined.set(true);
            }
        }
    });
}

fn registry_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let key = wide(key);
    let value = wide(value);
    let mut bytes = 0u32;
    // SAFETY: Sizing call with valid NUL-terminated names.
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if status != ERROR_SUCCESS || bytes == 0 {
        return None;
    }
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: `buffer` holds `bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    (status == ERROR_SUCCESS).then(|| from_wide(&buffer))
}

/// A string value under HKEY_CURRENT_USER.
pub fn user_string(key: &str, value: &str) -> Option<String> {
    registry_string(HKEY_CURRENT_USER, key, value)
}

/// A string value under `root`, such as HKEY_LOCAL_MACHINE.
pub fn machine_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    registry_string(root, key, value)
}

/// A DWORD value under HKEY_CURRENT_USER.
pub fn user_dword(key: &str, value: &str) -> Option<u32> {
    let key = wide(key);
    let value = wide(value);
    let mut data = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    // SAFETY: `data` holds one DWORD.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut data).cast()),
            Some(&mut bytes),
        )
    };
    (status == ERROR_SUCCESS).then_some(data)
}

/// The raw bytes of a value under HKEY_CURRENT_USER, of any type.
pub fn user_bytes(key: &str, value: &str) -> Option<Vec<u8>> {
    use windows::Win32::System::Registry::RRF_RT_ANY;
    let key = wide(key);
    let value = wide(value);
    let mut bytes = 0u32;
    // SAFETY: Sizing call with valid NUL-terminated names.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_ANY,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let mut buffer = vec![0u8; bytes as usize];
    // SAFETY: `buffer` holds `bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_ANY,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    (status == ERROR_SUCCESS).then(|| {
        buffer.truncate(bytes as usize);
        buffer
    })
}

fn set_value(key: &str, value: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> WIN32_ERROR {
    let key = wide(key);
    let value = wide(value);
    // SAFETY: Valid names and a data slice of the given length; the key is
    // created when missing.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            kind.0,
            Some(data.as_ptr().cast()),
            data.len() as u32,
        )
    }
}

/// Writes a string value under HKEY_CURRENT_USER, creating the key.
pub fn set_user_string(key: &str, value: &str, data: &str) -> Result<(), WIN32_ERROR> {
    let data = wide(data);
    // SAFETY: Reinterprets the UTF-16 buffer as its bytes for the call.
    let bytes = unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len() * 2) };
    match set_value(key, value, REG_SZ, bytes) {
        ERROR_SUCCESS => Ok(()),
        error => Err(error),
    }
}

/// Writes a DWORD value under HKEY_CURRENT_USER, creating the key.
#[allow(dead_code)]
pub fn set_user_dword(key: &str, value: &str, data: u32) -> Result<(), WIN32_ERROR> {
    match set_value(key, value, REG_DWORD, &data.to_le_bytes()) {
        ERROR_SUCCESS => Ok(()),
        error => Err(error),
    }
}

/// Removes a value under HKEY_CURRENT_USER; a missing value is not an error.
pub fn delete_user_value(key: &str, value: &str) -> Result<(), WIN32_ERROR> {
    let key = wide(key);
    let value = wide(value);
    // SAFETY: Valid NUL-terminated names.
    match unsafe {
        RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
        )
    } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        error => Err(error),
    }
}

/// Opens a URI such as `ms-settings:privacy-microphone` with its handler
/// on a short-lived STA thread so Shell/UWP handlers always see STA COM and
/// never block the caller.
pub fn open_uri(uri: &str) {
    let uri = uri.to_owned();
    let _ = std::thread::Builder::new()
        .name("endu-open-uri".into())
        .spawn(move || {
            // SAFETY: STA COM is required by ShellExecuteW for shell/UWP URIs.
            let hr =
                unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
            // SAFETY: Valid NUL-terminated strings; no window owns the request.
            let result = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    &HSTRING::from(uri.as_str()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if hr.is_ok() {
                // SAFETY: Balances the STA CoInitializeEx above.
                unsafe { CoUninitialize() };
            }
            // ShellExecute reports success as a value above 32.
            if result.0 as usize <= 32 {
                tracing::warn!(uri, "could not open a Windows Settings page");
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_strings_round_trip() {
        assert_eq!(from_wide(&wide("Endu ✓")), "Endu ✓");
        assert_eq!(from_wide(&[0x45, 0, 0x46]), "E");
    }
}
