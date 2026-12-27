//! Shared internal Win32 handle guards and path/string helpers for `ff-installer`.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_ProgramData, FOLDERID_ProgramFiles, SHGetKnownFolderPath,
};
use windows_sys::core::GUID;

pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub(crate) fn path_to_wide_null(p: &Path) -> Vec<u16> {
    p.as_os_str()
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

fn known_folder_path(folder_id: &GUID) -> Option<PathBuf> {
    let mut raw_ptr: *mut u16 = std::ptr::null_mut();
    // SAFETY: `folder_id` is a valid `KNOWNFOLDERID` and `raw_ptr` is freed via `CoTaskMemFree`.
    let hr = unsafe { SHGetKnownFolderPath(folder_id, 0, std::ptr::null_mut(), &mut raw_ptr) };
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
    // SAFETY: `raw_ptr` points to `len` valid UTF-16 code units.
    let path_str = unsafe { OsString::from_wide(std::slice::from_raw_parts(raw_ptr, len)) };
    // SAFETY: `raw_ptr` was allocated by `SHGetKnownFolderPath`.
    unsafe {
        CoTaskMemFree(raw_ptr as *mut core::ffi::c_void);
    }
    Some(PathBuf::from(path_str))
}

pub(crate) fn program_data_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_ProgramData)
}

pub(crate) fn program_files_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_ProgramFiles)
}

pub(crate) fn common_programs_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_CommonPrograms)
}

pub(crate) fn ordinal_eq_ignore_case(left: &str, right: &str) -> bool {
    // Compare UTF-16/ASCII paths case-insensitively on Windows.
    left.eq_ignore_ascii_case(right) || left.to_lowercase() == right.to_lowercase()
}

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
        let raw = self.0;
        std::mem::forget(self);
        raw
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
