//! Local calendar dates. Statistics group requests by the user's local day.

/// The local calendar date `(year, month, day)` of a Unix time in seconds, or
/// `None` when the platform cannot convert it.
#[cfg(unix)]
pub fn local_date(seconds: i64) -> Option<(i32, u8, u8)> {
    let time = seconds as libc::time_t;
    // SAFETY: `tm` is plain data; both pointers reference valid stack values.
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    let converted = unsafe { !libc::localtime_r(&time, &mut parts).is_null() };
    converted.then(|| {
        (
            parts.tm_year + 1900,
            (parts.tm_mon + 1) as u8,
            parts.tm_mday as u8,
        )
    })
}

/// The Unix time of a local wall-clock time, for tests that pin calendar
/// days around daylight-saving changes.
#[cfg(all(test, unix))]
pub fn local_timestamp(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> i64 {
    // SAFETY: zero initializes every tm field before normalization by libc.
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    parts.tm_year = year - 1900;
    parts.tm_mon = month - 1;
    parts.tm_mday = day;
    parts.tm_hour = hour;
    parts.tm_min = minute;
    parts.tm_isdst = -1;
    // SAFETY: parts is a valid writable local calendar structure.
    unsafe { libc::mktime(&mut parts) as i64 }
}

#[cfg(not(unix))]
pub fn local_date(seconds: i64) -> Option<(i32, u8, u8)> {
    let date = time::OffsetDateTime::from_unix_timestamp(seconds).ok()?;
    Some((date.year(), u8::from(date.month()), date.day()))
}
