//! The user's preferred interface languages, most preferred first, as BCP 47
//! tags such as `pt-BR`. An empty list means "unknown" and selects English.

#[cfg(target_os = "macos")]
pub fn preferred_languages() -> Vec<String> {
    objc2_foundation::NSLocale::preferredLanguages()
        .iter()
        .map(|language| language.to_string())
        .collect()
}

#[cfg(not(target_os = "macos"))]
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
