//! Handle-bound, reparse-safe directory hardening, confined log-file opening,
//! and safe recursive tree deletion.

use std::mem::size_of;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, GetLastError,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, EqualSid, IsValidSid, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, DELETE, FILE_APPEND_DATA,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo,
    FileDispositionInfoEx, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    GetFileInformationByHandle, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL,
    SetFileInformationByHandle, WIN32_FIND_DATAW, WRITE_DAC, WRITE_OWNER,
};

use crate::security_descriptors::{
    OwnedSid, build_admin_or_system_security_descriptor, get_builtin_administrators_sid,
    get_local_system_sid,
};
use crate::win32_util::{
    FindHandleGuard, LocalFreeGuard, Win32Handle, get_final_path, ordinal_eq_ignore_case,
    path_to_wide_null, wide_null_to_string,
};

/// Safe wrapper over `is_trusted_admin_sid` for an `OwnedSid`.
pub fn is_trusted_admin_owned_sid(sid: &OwnedSid) -> bool {
    if !sid.is_valid() {
        return false;
    }
    // SAFETY: `sid` owns a valid Win32 SID buffer for the duration of this call.
    unsafe { is_trusted_admin_sid(sid.as_psid()) }
}

/// Returns `true` iff `sid` is `LocalSystem` (`S-1-5-18`) or `BUILTIN\Administrators` (`S-1-5-32-544`).
///
/// # Safety
/// If non-null, `sid` must point to a valid, readable Win32 `SID` structure.
pub unsafe fn is_trusted_admin_sid(sid: PSID) -> bool {
    // SAFETY: Caller passes a candidate `PSID`; `IsValidSid` validates structure before `EqualSid`.
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return false;
    }
    if let Some(sys) = get_local_system_sid() {
        // SAFETY: Both SIDs are valid.
        if unsafe { EqualSid(sid, sys.as_psid()) } != 0 {
            return true;
        }
    }
    if let Some(adm) = get_builtin_administrators_sid() {
        // SAFETY: Both SIDs are valid.
        if unsafe { EqualSid(sid, adm.as_psid()) } != 0 {
            return true;
        }
    }
    false
}

fn check_handle_owner_trusted(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    let mut owner_sid: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `handle` is open with `READ_CONTROL`; `sd` is freed via `LocalFreeGuard`.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    let _sd_guard = LocalFreeGuard::new(sd);
    if status != ERROR_SUCCESS {
        return false;
    }
    // SAFETY: `GetSecurityInfo` populated `owner_sid` inside `sd`, which is held alive by `_sd_guard`.
    unsafe { is_trusted_admin_sid(owner_sid) }
}

fn is_direct_child_path(canonical_dir: &str, canonical_file: &str) -> bool {
    if canonical_dir.is_empty() {
        return false;
    }
    let dir_trimmed = canonical_dir.strip_suffix('\\').unwrap_or(canonical_dir);
    let dir_len = dir_trimmed.len();
    if canonical_file.len() <= dir_len + 1 {
        return false;
    }
    let bytes = canonical_file.as_bytes();
    if bytes[dir_len] != b'\\' {
        return false;
    }
    if !ordinal_eq_ignore_case(&canonical_file[..dir_len], dir_trimmed) {
        return false;
    }
    !canonical_file[dir_len + 1..].contains('\\')
}

fn delete_by_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: `handle` is open with `DELETE` and `disposition` matches `FileDispositionInfoEx`.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfoEx,
            (&raw const disposition) as *const core::ffi::c_void,
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return true;
    }
    let legacy = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: Fallback to `FileDispositionInfo` on older filesystems.
    unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfo,
            (&raw const legacy) as *const core::ffi::c_void,
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        ) != 0
    }
}

fn delete_open_directory_tree(
    dir_handle: windows_sys::Win32::Foundation::HANDLE,
    path: &Path,
) -> bool {
    let mut all_removed = true;
    let pattern_path = path.join("*");
    let wide_pattern = path_to_wide_null(&pattern_path);
    let mut find_data = WIN32_FIND_DATAW::default();

    // SAFETY: `wide_pattern` is NUL-terminated; `find_guard` closes the handle via `FindClose`.
    let raw_find = unsafe {
        FindFirstFileExW(
            wide_pattern.as_ptr(),
            FindExInfoBasic,
            (&raw mut find_data) as *mut core::ffi::c_void,
            FindExSearchNameMatch,
            std::ptr::null(),
            0,
        )
    };
    if let Some(find_guard) = FindHandleGuard::from_raw(raw_find) {
        loop {
            let name = wide_null_to_string(&find_data.cFileName);
            if name != "." && name != ".." {
                let child = path.join(&name);
                let wide_child = path_to_wide_null(&child);
                if (find_data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    // SAFETY: Opening child directory without following reparse points.
                    let raw_child = unsafe {
                        CreateFileW(
                            wide_child.as_ptr(),
                            FILE_READ_ATTRIBUTES | DELETE,
                            FILE_SHARE_READ | FILE_SHARE_WRITE,
                            std::ptr::null(),
                            OPEN_EXISTING,
                            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                            std::ptr::null_mut(),
                        )
                    };
                    if let Some(child_dir) = Win32Handle::from_raw(raw_child) {
                        let mut child_info = BY_HANDLE_FILE_INFORMATION::default();
                        // SAFETY: `child_dir` is a valid open handle.
                        let got_info = unsafe {
                            GetFileInformationByHandle(child_dir.as_raw(), &mut child_info) != 0
                        };
                        if !got_info
                            || (child_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
                        {
                            all_removed = false;
                        } else if (child_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                        {
                            // Delete the reparse point itself; NEVER traverse into its target.
                            if !delete_by_handle(child_dir.as_raw()) {
                                all_removed = false;
                            }
                        } else if !delete_open_directory_tree(child_dir.as_raw(), &child) {
                            all_removed = false;
                        }
                    } else {
                        // SAFETY: Thread-local `GetLastError` read.
                        let err = unsafe { GetLastError() };
                        if err != ERROR_FILE_NOT_FOUND && err != ERROR_PATH_NOT_FOUND {
                            all_removed = false;
                        }
                    }
                } else {
                    // SAFETY: Opening child file without following reparse points.
                    let raw_file = unsafe {
                        CreateFileW(
                            wide_child.as_ptr(),
                            FILE_READ_ATTRIBUTES | DELETE,
                            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                            std::ptr::null(),
                            OPEN_EXISTING,
                            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                            std::ptr::null_mut(),
                        )
                    };
                    if let Some(file_handle) = Win32Handle::from_raw(raw_file) {
                        if !delete_by_handle(file_handle.as_raw()) {
                            all_removed = false;
                        }
                    } else {
                        // SAFETY: Thread-local `GetLastError` read.
                        let err = unsafe { GetLastError() };
                        if err != ERROR_FILE_NOT_FOUND && err != ERROR_PATH_NOT_FOUND {
                            all_removed = false;
                        }
                    }
                }
            }
            // SAFETY: `find_guard` is valid and `find_data` is writable.
            if unsafe { FindNextFileW(find_guard.as_raw(), &mut find_data) } == 0 {
                break;
            }
        }
    }

    let dir_deleted = delete_by_handle(dir_handle);
    all_removed && dir_deleted
}

/// Creates (if absent) and hardens `path` as a non-reparse directory using
/// handle-based security verification.
pub fn ensure_hardened_directory(path: &Path, enforce_admin_owner: bool) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }

    let descriptor = if enforce_admin_owner {
        match build_admin_or_system_security_descriptor() {
            Some(d) => Some(d),
            None => return false,
        }
    } else {
        None
    };

    let sa = descriptor.as_ref().map(|d| d.as_security_attributes());
    let sa_ptr = sa.as_ref().map_or(std::ptr::null(), |s| s as *const _);

    let wide_path = path_to_wide_null(path);
    // SAFETY: `wide_path` is NUL-terminated and `sa_ptr` (if non-null) points to valid `SECURITY_ATTRIBUTES`.
    let created = unsafe { CreateDirectoryW(wide_path.as_ptr(), sa_ptr) };
    if created == 0 {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        if err != ERROR_ALREADY_EXISTS {
            return false;
        }
    }

    let desired_access = if enforce_admin_owner {
        FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | WRITE_OWNER
    } else {
        FILE_READ_ATTRIBUTES | READ_CONTROL
    };
    // SAFETY: Opening directory handle without following reparse points.
    let raw_handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let Some(handle) = Win32Handle::from_raw(raw_handle) else {
        return false;
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is valid.
    let got_info = unsafe { GetFileInformationByHandle(handle.as_raw(), &mut info) != 0 };
    let is_safe_dir = got_info
        && (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0
        && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) == 0;
    if !is_safe_dir {
        return false;
    }

    if !enforce_admin_owner {
        return true;
    }

    let Some(ref desc) = descriptor else {
        return false;
    };
    let Some(dacl) = desc.dacl_ptr() else {
        return false;
    };
    let Some(admin_sid) = get_builtin_administrators_sid() else {
        return false;
    };

    let mut sec_info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    let mut new_owner = std::ptr::null_mut();
    if !check_handle_owner_trusted(handle.as_raw()) {
        sec_info |= OWNER_SECURITY_INFORMATION;
        new_owner = admin_sid.as_psid();
    }

    // SAFETY: `handle` is open with `WRITE_DAC | WRITE_OWNER` and `dacl` / `new_owner` outlive the call.
    let set_result = unsafe {
        SetSecurityInfo(
            handle.as_raw(),
            SE_FILE_OBJECT,
            sec_info,
            new_owner,
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    set_result == ERROR_SUCCESS && check_handle_owner_trusted(handle.as_raw())
}

/// Opens `dir_path\file_name` for atomic append (`FILE_APPEND_DATA`) with
/// `FILE_FLAG_OPEN_REPARSE_POINT` after verifying `dir_path` via
/// `ensure_hardened_directory` and confirming via `GetFinalPathNameByHandleW`
/// that the opened file is non-reparse and strictly a direct child of `dir_path`.
pub fn open_confined_log_file(
    dir_path: &Path,
    file_name: &str,
    enforce_admin_owner: bool,
) -> Option<OwnedHandle> {
    if dir_path.as_os_str().is_empty()
        || file_name.is_empty()
        || file_name.contains(['\\', '/', ':'])
    {
        return None;
    }
    if !ensure_hardened_directory(dir_path, enforce_admin_owner) {
        return None;
    }

    let wide_dir = path_to_wide_null(dir_path);
    // SAFETY: Opening directory handle without following reparse points.
    let raw_dir = unsafe {
        CreateFileW(
            wide_dir.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let dir_handle = Win32Handle::from_raw(raw_dir)?;

    let mut dir_info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `dir_handle` is valid.
    let got_dir = unsafe { GetFileInformationByHandle(dir_handle.as_raw(), &mut dir_info) != 0 };
    if !got_dir
        || (dir_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
        || (dir_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return None;
    }
    let canonical_dir = get_final_path(dir_handle.as_raw())?;
    drop(dir_handle);

    let full_path = dir_path.join(file_name);
    let wide_full = path_to_wide_null(&full_path);
    let descriptor = if enforce_admin_owner {
        Some(build_admin_or_system_security_descriptor()?)
    } else {
        None
    };
    let sa = descriptor.as_ref().map(|d| d.as_security_attributes());
    let sa_ptr = sa.as_ref().map_or(std::ptr::null(), |s| s as *const _);

    let desired_access = if enforce_admin_owner {
        FILE_APPEND_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | WRITE_OWNER
    } else {
        FILE_APPEND_DATA | FILE_READ_ATTRIBUTES
    };
    // SAFETY: `wide_full` is NUL-terminated and `FILE_FLAG_OPEN_REPARSE_POINT` prevents symlink traversal.
    let raw_file = unsafe {
        CreateFileW(
            wide_full.as_ptr(),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            sa_ptr,
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let file_handle = Win32Handle::from_raw(raw_file)?;

    let mut file_info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file_handle` is valid.
    let got_file = unsafe { GetFileInformationByHandle(file_handle.as_raw(), &mut file_info) != 0 };
    if !got_file
        || (file_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0
        || (file_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return None;
    }
    let canonical_file = get_final_path(file_handle.as_raw())?;
    if !is_direct_child_path(&canonical_dir, &canonical_file) {
        return None;
    }

    if enforce_admin_owner {
        let desc = descriptor.as_ref()?;
        let dacl = desc.dacl_ptr()?;
        let admin_sid = get_builtin_administrators_sid()?;
        let mut sec_info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        let mut new_owner = std::ptr::null_mut();
        if !check_handle_owner_trusted(file_handle.as_raw()) {
            sec_info |= OWNER_SECURITY_INFORMATION;
            new_owner = admin_sid.as_psid();
        }
        // SAFETY: `file_handle` has `WRITE_DAC | WRITE_OWNER` and `dacl` / `new_owner` outlive call.
        let set_result = unsafe {
            SetSecurityInfo(
                file_handle.as_raw(),
                SE_FILE_OBJECT,
                sec_info,
                new_owner,
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        };
        if set_result != ERROR_SUCCESS || !check_handle_owner_trusted(file_handle.as_raw()) {
            return None;
        }
    }

    let raw = file_handle.into_raw();
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `raw` is a valid, non-null, non-`INVALID_HANDLE_VALUE` file handle solely owned here.
    Some(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// Deletes `root_path` and its contents using handle-bound reparse-safe
/// `FileDispositionInfoEx` deletion (never following child junctions/symlinks).
pub fn delete_directory_tree_safe(root_path: &Path, require_admin_owner: bool) -> bool {
    if root_path.as_os_str().is_empty() {
        return false;
    }
    let wide_root = path_to_wide_null(root_path);
    // SAFETY: Opening directory handle without following reparse points.
    let raw_root = unsafe {
        CreateFileW(
            wide_root.as_ptr(),
            FILE_READ_ATTRIBUTES | READ_CONTROL | DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let Some(root_handle) = Win32Handle::from_raw(raw_root) else {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        return err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND;
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `root_handle` is valid.
    let got_info = unsafe { GetFileInformationByHandle(root_handle.as_raw(), &mut info) != 0 };
    let valid_root = got_info
        && (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0
        && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) == 0
        && (!require_admin_owner || check_handle_owner_trusted(root_handle.as_raw()));
    if !valid_root {
        return false;
    }

    delete_open_directory_tree(root_handle.as_raw(), root_path)
}
