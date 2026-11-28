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

#[cfg(windows)]
mod windows_time {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    /// 100 ns intervals between 1601-01-01 and the Unix epoch.
    const EPOCH_DIFFERENCE: i64 = 116_444_736_000_000_000;

    pub(super) fn to_file_time(seconds: i64) -> Option<FILETIME> {
        let ticks = seconds
            .checked_mul(10_000_000)?
            .checked_add(EPOCH_DIFFERENCE)?;
        let ticks = u64::try_from(ticks).ok()?;
        Some(FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        })
    }

    pub(super) fn local(seconds: i64) -> Option<SYSTEMTIME> {
        let file_time = to_file_time(seconds)?;
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        // SAFETY: Plain conversions between caller-owned structures; the
        // current time zone's rules for that date apply.
        unsafe {
            FileTimeToSystemTime(&file_time, &mut utc).ok()?;
            SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
        }
        Some(local)
    }

    #[cfg(test)]
    pub(super) fn from_local(local: SYSTEMTIME) -> Option<i64> {
        use windows::Win32::System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};
        let mut utc = SYSTEMTIME::default();
        let mut file_time = FILETIME::default();
        // SAFETY: As above.
        unsafe {
            TzSpecificLocalTimeToSystemTime(None, &local, &mut utc).ok()?;
            SystemTimeToFileTime(&utc, &mut file_time).ok()?;
        }
        let ticks =
            (u64::from(file_time.dwHighDateTime) << 32) | u64::from(file_time.dwLowDateTime);
        Some((i64::try_from(ticks).ok()? - EPOCH_DIFFERENCE) / 10_000_000)
    }
}

#[cfg(windows)]
pub fn local_date(seconds: i64) -> Option<(i32, u8, u8)> {
    let local = windows_time::local(seconds)?;
    Some((i32::from(local.wYear), local.wMonth as u8, local.wDay as u8))
}

#[cfg(all(test, windows))]
pub fn local_timestamp(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> i64 {
    windows_time::from_local(windows::Win32::Foundation::SYSTEMTIME {
        wYear: year as u16,
        wMonth: month as u16,
        wDay: day as u16,
        wHour: hour as u16,
        wMinute: minute as u16,
        ..Default::default()
    })
    .unwrap_or_default()
}

#[cfg(not(any(unix, windows)))]
pub fn local_date(seconds: i64) -> Option<(i32, u8, u8)> {
    let date = time::OffsetDateTime::from_unix_timestamp(seconds).ok()?;
    Some((date.year(), u8::from(date.month()), date.day()))
}
