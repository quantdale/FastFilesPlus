//! Shared internal Win32 string conversion and RAII handle helpers.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NAME_NORMALIZED, FindClose, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
};

/// Encodes a Rust `&str` into a NUL-terminated UTF-16 buffer for Win32 `*W` APIs.
pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Encodes a `Path` into a NUL-terminated UTF-16 buffer for Win32 `*W` APIs.
pub(crate) fn path_to_wide_null(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Converts a NUL-terminated UTF-16 slice (or full slice up to first NUL) to `String`.
pub(crate) fn wide_null_to_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    OsString::from_wide(&slice[..len])
        .to_string_lossy()
        .into_owned()
}

// Bind CompareStringOrdinal, ReadFile, and WriteFile directly from kernel32
// so ff-setup does not require Win32_Globalization or Win32_System_IO features.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CompareStringOrdinal(
        lp_string1: *const u16,
        cch_count1: i32,
        lp_string2: *const u16,
        cch_count2: i32,
        b_ignore_case: i32,
    ) -> i32;
    pub(crate) fn ReadFile(
        h_file: HANDLE,
        lp_buffer: *mut u8,
        n_number_of_bytes_to_read: u32,
        lp_number_of_bytes_read: *mut u32,
        lp_overlapped: *mut core::ffi::c_void,
    ) -> i32;
    pub(crate) fn WriteFile(
        h_file: HANDLE,
        lp_buffer: *const u8,
        n_number_of_bytes_to_write: u32,
        lp_number_of_bytes_written: *mut u32,
        lp_overlapped: *mut core::ffi::c_void,
    ) -> i32;
}

const CSTR_LESS_THAN: i32 = 1;
const CSTR_EQUAL: i32 = 2;

/// Exact Windows ordinal case-insensitive comparison matching `_wcsicmp` for BMP/UTF-16 strings.
pub(crate) fn ordinal_cmp_ignore_case(left: &str, right: &str) -> std::cmp::Ordering {
    let w1: Vec<u16> = OsStr::new(left).encode_wide().collect();
    let w2: Vec<u16> = OsStr::new(right).encode_wide().collect();
    let cch1 = i32::try_from(w1.len()).unwrap_or(i32::MAX);
    let cch2 = i32::try_from(w2.len()).unwrap_or(i32::MAX);
    // SAFETY: `w1` and `w2` are valid UTF-16 buffers of lengths `cch1` and `cch2`
    // (or non-null pointers when empty via `.as_ptr()`, and `cch == 0` reads 0 elements).
    let res = unsafe { CompareStringOrdinal(w1.as_ptr(), cch1, w2.as_ptr(), cch2, 1) };
    match res {
        CSTR_LESS_THAN => std::cmp::Ordering::Less,
        CSTR_EQUAL => std::cmp::Ordering::Equal,
        3 => std::cmp::Ordering::Greater,
        _ => left.to_lowercase().cmp(&right.to_lowercase()),
    }
}

pub(crate) fn ordinal_eq_ignore_case(left: &str, right: &str) -> bool {
    ordinal_cmp_ignore_case(left, right) == std::cmp::Ordering::Equal
}

/// RAII wrapper for a raw Win32 `HANDLE` that may originate as `INVALID_HANDLE_VALUE` or `NULL`.
pub(crate) struct Win32Handle(HANDLE);

impl Win32Handle {
    pub(crate) fn from_raw(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    pub(crate) fn as_raw(&self) -> HANDLE {
        self.0
    }

    pub(crate) fn into_raw(self) -> HANDLE {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for Win32Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is a valid, non-null Win32 kernel handle owned solely by this guard.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// RAII guard for allocations freed by `LocalFree` (e.g., `SetEntriesInAclW`, `GetSecurityInfo`).
pub(crate) struct LocalFreeGuard(*mut core::ffi::c_void);

impl LocalFreeGuard {
    pub(crate) fn new(ptr: *mut core::ffi::c_void) -> Option<Self> {
        if ptr.is_null() { None } else { Some(Self(ptr)) }
    }
}

impl Drop for LocalFreeGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by a Win32 API documented to require `LocalFree`.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

/// RAII guard for `FindFirstFile*W` search handles closed via `FindClose`.
pub(crate) struct FindHandleGuard(HANDLE);

impl FindHandleGuard {
    pub(crate) fn from_raw(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    pub(crate) fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for FindHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is a valid find handle returned by `FindFirstFile*W`.
            unsafe {
                FindClose(self.0);
            }
        }
    }
}

/// Resolves the normalized DOS final path for an open handle.
pub(crate) fn get_final_path(handle: HANDLE) -> Option<String> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut buf = vec![0u16; 512];
    for _ in 0..4 {
        // SAFETY: `handle` is valid and `buf` has capacity `buf.len()` `u16` elements.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        };
        if len == 0 || len >= 32768 {
            return None;
        }
        let len_usize = len as usize;
        if len_usize < buf.len() {
            return Some(
                OsString::from_wide(&buf[..len_usize])
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        buf.resize(len_usize + 1, 0);
    }
    None
}
