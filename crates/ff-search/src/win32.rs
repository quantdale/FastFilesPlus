//! Isolated Win32 globalization, time, and atomic file-move helpers.

use std::cmp::Ordering;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CSTR_LESS_THAN, CompareStringOrdinal};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemTimeAsFileTime(lp_system_time_as_file_time: *mut FILETIME);
    fn SystemTimeToFileTime(lp_system_time: *const SYSTEMTIME, lp_file_time: *mut FILETIME) -> i32;
    fn FileTimeToSystemTime(lp_file_time: *const FILETIME, lp_system_time: *mut SYSTEMTIME) -> i32;
    fn TzSpecificLocalTimeToSystemTime(
        lp_time_zone_information: *const core::ffi::c_void,
        lp_local_time: *const SYSTEMTIME,
        lp_universal_time: *mut SYSTEMTIME,
    ) -> i32;
    fn SystemTimeToTzSpecificLocalTime(
        lp_time_zone_information: *const core::ffi::c_void,
        lp_universal_time: *const SYSTEMTIME,
        lp_local_time: *mut SYSTEMTIME,
    ) -> i32;
}

pub(crate) fn compare_string_ordinal(left: &[u16], right: &[u16], ignore_case: bool) -> Ordering {
    let Ok(left_len) = i32::try_from(left.len()) else {
        return compare_u16_chunked(left, right, ignore_case);
    };
    let Ok(right_len) = i32::try_from(right.len()) else {
        return compare_u16_chunked(left, right, ignore_case);
    };
    // SAFETY: `left` and `right` are valid UTF-16 slices whose lengths fit in `i32`.
    // Passing explicit `cchCount` prevents `CompareStringOrdinal` from reading past slice bounds.
    let cmp = unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left_len,
            right.as_ptr(),
            right_len,
            i32::from(ignore_case),
        )
    };
    if cmp == CSTR_EQUAL {
        Ordering::Equal
    } else if cmp == CSTR_LESS_THAN {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn compare_u16_chunked(left: &[u16], right: &[u16], ignore_case: bool) -> Ordering {
    const CHUNK: usize = (i32::MAX as usize) / 2;
    let mut i = 0usize;
    while i < left.len() && i < right.len() {
        let min_len = (left.len() - i).min(right.len() - i).min(CHUNK);
        let ord =
            compare_string_ordinal(&left[i..i + min_len], &right[i..i + min_len], ignore_case);
        if ord != Ordering::Equal {
            return ord;
        }
        i += min_len;
    }
    left.len().cmp(&right.len())
}

pub(crate) const fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

pub(crate) const fn u64_to_filetime(ticks: u64) -> FILETIME {
    FILETIME {
        dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    }
}

pub(crate) fn current_filetime() -> u64 {
    let mut ft = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: `ft` is a stack-allocated `FILETIME` struct passed by valid mutable pointer.
    unsafe {
        GetSystemTimeAsFileTime(&mut ft);
    }
    filetime_to_u64(ft)
}

pub(crate) fn system_time_to_filetime(st: &SYSTEMTIME) -> Option<u64> {
    let mut ft = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: `st` and `ft` are valid stack-allocated Win32 structs.
    let ok = unsafe { SystemTimeToFileTime(st, &mut ft) };
    if ok == 0 {
        None
    } else {
        Some(filetime_to_u64(ft))
    }
}

pub(crate) fn filetime_to_system_time(ticks: u64) -> Option<SYSTEMTIME> {
    let ft = u64_to_filetime(ticks);
    // SAFETY: `SYSTEMTIME` is a POD struct of `u16` fields; zero-initialization is valid.
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: `ft` and `st` are valid pointers to `FILETIME` and `SYSTEMTIME`.
    let ok = unsafe { FileTimeToSystemTime(&ft, &mut st) };
    if ok == 0 { None } else { Some(st) }
}

pub(crate) fn local_system_time_to_utc_filetime(local_time: &SYSTEMTIME) -> Option<u64> {
    // SAFETY: `SYSTEMTIME` is a POD struct of `u16` fields; zero-initialization is valid.
    let mut utc_time: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: `local_time` and `utc_time` are valid `SYSTEMTIME` pointers; null TZ uses current local TZ.
    if unsafe { TzSpecificLocalTimeToSystemTime(ptr::null(), local_time, &mut utc_time) } == 0 {
        return None;
    }
    system_time_to_filetime(&utc_time)
}

pub(crate) fn utc_filetime_to_local_system_time(utc_ticks: u64) -> Option<SYSTEMTIME> {
    let utc_time = filetime_to_system_time(utc_ticks)?;
    // SAFETY: `SYSTEMTIME` is a POD struct of `u16` fields; zero-initialization is valid.
    let mut local_time: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: `utc_time` and `local_time` are valid `SYSTEMTIME` pointers; null TZ uses current local TZ.
    if unsafe { SystemTimeToTzSpecificLocalTime(ptr::null(), &utc_time, &mut local_time) } == 0 {
        return None;
    }
    Some(local_time)
}

pub(crate) fn move_file_replace_write_through(src: &Path, dst: &Path) -> bool {
    let mut src_wide: Vec<u16> = src.as_os_str().encode_wide().collect();
    src_wide.push(0);
    let mut dst_wide: Vec<u16> = dst.as_os_str().encode_wide().collect();
    dst_wide.push(0);
    // SAFETY: Both `src_wide` and `dst_wide` are NUL-terminated UTF-16 Windows paths.
    unsafe {
        MoveFileExW(
            src_wide.as_ptr(),
            dst_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        ) != 0
    }
}
