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

#[cfg(not(unix))]
pub fn local_date(seconds: i64) -> Option<(i32, u8, u8)> {
    // Until the Windows port reads the time-zone database, count days in UTC.
    let date = time::OffsetDateTime::from_unix_timestamp(seconds).ok()?;
    Some((date.year(), u8::from(date.month()), date.day()))
}
