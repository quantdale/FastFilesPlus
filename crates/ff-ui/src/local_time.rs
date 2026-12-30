//! Conversions between file times and local time, for the shell's columns and for archives.

use std::time::{Duration, SystemTime};

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FileTimeToSystemTime(lpfiletime: *const FILETIME, lpsystemtime: *mut SYSTEMTIME) -> i32;
    fn SystemTimeToTzSpecificLocalTime(
        lptimezoneinformation: *const core::ffi::c_void,
        lpuniversaltime: *const SYSTEMTIME,
        lplocaltime: *mut SYSTEMTIME,
    ) -> i32;
    fn TzSpecificLocalTimeToSystemTime(
        lptimezoneinformation: *const core::ffi::c_void,
        lplocaltime: *const SYSTEMTIME,
        lpuniversaltime: *mut SYSTEMTIME,
    ) -> i32;
    fn SystemTimeToFileTime(lpsystemtime: *const SYSTEMTIME, lpfiletime: *mut FILETIME) -> i32;
}

/// The local time of a `FILETIME`; `None` when it cannot be expressed.
#[must_use]
pub fn local_time_of_filetime(ft64: u64) -> Option<SYSTEMTIME> {
    let ft = FILETIME {
        dwLowDateTime: (ft64 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: ((ft64 >> 32) & 0xFFFF_FFFF) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    // SAFETY: `ft` and `utc` are valid stack structs.
    if unsafe { FileTimeToSystemTime(&ft, &mut utc) } == 0 {
        return None;
    }
    let mut local = SYSTEMTIME::default();
    // SAFETY: Converts UTC `SYSTEMTIME` to local timezone.
    if unsafe { SystemTimeToTzSpecificLocalTime(core::ptr::null(), &utc, &mut local) } == 0 {
        local = utc;
    }
    Some(local)
}

#[must_use]
pub fn system_time_of_local_time(local: SYSTEMTIME) -> Option<SystemTime> {
    // Between 1601-01-01, where `FILETIME` starts, and 1970-01-01.
    const UNIX_EPOCH_SECONDS: u64 = 11_644_473_600;
    let mut utc = SYSTEMTIME::default();
    let mut ft = FILETIME::default();
    // SAFETY: Both calls read and write valid stack structs.
    let converted = unsafe {
        TzSpecificLocalTimeToSystemTime(core::ptr::null(), &local, &mut utc) != 0
            && SystemTimeToFileTime(&utc, &mut ft) != 0
    };
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    let since_1601 =
        Duration::from_secs(ticks / 10_000_000) + Duration::from_nanos(ticks % 10_000_000 * 100);
    let since_1970 = since_1601.checked_sub(Duration::from_secs(UNIX_EPOCH_SECONDS))?;
    converted.then(|| SystemTime::UNIX_EPOCH + since_1970)
}
