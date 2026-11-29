//! The user's preferred interface languages, most preferred first, as BCP 47
//! tags such as `pt-BR`. An empty list means "unknown" and selects English.

#[cfg(target_os = "macos")]
pub fn preferred_languages() -> Vec<String> {
    objc2_foundation::NSLocale::preferredLanguages()
        .iter()
        .map(|language| language.to_string())
        .collect()
}

#[cfg(target_os = "windows")]
pub fn preferred_languages() -> Vec<String> {
    use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    use windows::core::PWSTR;

    let mut count = 0u32;
    let mut len = 0u32;
    // SAFETY: Sizing call for the double-NUL-terminated UTF-16 language list.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, None, &mut len) }
        .is_err()
        || len == 0
    {
        return Vec::new();
    }
    let mut buffer = vec![0u16; len as usize];
    // SAFETY: `buffer` holds `len` UTF-16 units as reported above.
    if unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            Some(PWSTR(buffer.as_mut_ptr())),
            &mut len,
        )
    }
    .is_err()
    {
        return Vec::new();
    }
    parse_multi_sz(&buffer[..len.min(buffer.len() as u32) as usize])
}

#[cfg(any(target_os = "windows", test))]
fn parse_multi_sz(units: &[u16]) -> Vec<String> {
    units
        .split(|&unit| unit == 0)
        .take_while(|slice| !slice.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn preferred_languages() -> Vec<String> {
    // POSIX locale variables use `pt_BR.UTF-8`; only the language prefix
    // matters to `Language::from_preferred`.
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .filter(|value| !value.is_empty() && value != "C" && value != "POSIX")
        .take(1)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_multi_sz;

    #[test]
    fn parses_windows_preferred_ui_language_multi_sz() {
        let units: Vec<u16> = "pt-BR\0en-US\0\0".encode_utf16().collect();
        assert_eq!(parse_multi_sz(&units), vec!["pt-BR", "en-US"]);
        assert!(parse_multi_sz(&[0, 0]).is_empty());
        assert!(parse_multi_sz(&[]).is_empty());
    }
}
