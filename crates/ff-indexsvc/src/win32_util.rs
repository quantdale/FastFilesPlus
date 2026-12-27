//! Shared internal Win32 handle guards and string/path helpers for `ff-indexsvc`.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::core::GUID;

// FOLDERID_ProgramData = {62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}
const FOLDERID_PROGRAM_DATA: GUID = GUID {
    data1: 0x62AB_5D82,
    data2: 0xFDC1,
    data3: 0x4DC3,
    data4: [0xA9, 0xDD, 0x07, 0x0D, 0x1D, 0x49, 0x5D, 0x97],
};

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHGetKnownFolderPath(
        rfid: *const GUID,
        dw_flags: u32,
        h_token: HANDLE,
        ppsz_path: *mut *mut u16,
    ) -> i32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemFree(pv: *mut core::ffi::c_void);
}

pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub(crate) fn wide_null_to_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    OsString::from_wide(&slice[..len])
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn get_own_module_path() -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    // SAFETY: `GetModuleFileNameW` writes up to `buf.len()` UTF-16 code units.
    let len =
        unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

pub(crate) fn get_program_data_fastfiles_dir() -> Option<PathBuf> {
    let mut raw_ptr: *mut u16 = std::ptr::null_mut();
    // SAFETY: `FOLDERID_PROGRAM_DATA` is a valid GUID and `raw_ptr` is freed via `CoTaskMemFree`.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_PROGRAM_DATA,
            0,
            std::ptr::null_mut(),
            &mut raw_ptr,
        )
    };
    if hr < 0 || raw_ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: `SHGetKnownFolderPath` succeeded and returned a NUL-terminated UTF-16 string.
    unsafe {
        while *raw_ptr.add(len) != 0 {
            len += 1;
        }
    }
    // SAFETY: `raw_ptr` points to `len` valid `u16` units.
    let path_str = unsafe {
        let slice = std::slice::from_raw_parts(raw_ptr, len);
        OsString::from_wide(slice)
    };
    // SAFETY: `raw_ptr` was allocated by `SHGetKnownFolderPath`.
    unsafe {
        CoTaskMemFree(raw_ptr as *mut core::ffi::c_void);
    }
    Some(PathBuf::from(path_str).join("FastFiles"))
}

pub(crate) struct Win32Handle(HANDLE);

// SAFETY: Win32 kernel handles wrapped here are process-global tokens safely owned by one guard.
unsafe impl Send for Win32Handle {}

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
}

impl Drop for Win32Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an open Win32 handle solely owned by this guard.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}
