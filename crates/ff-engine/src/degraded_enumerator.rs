//! Unprivileged, cloud-placeholder-safe directory enumerator
//! (`FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL`, `FileFullDirectoryInfo`
//! with `FindFirstFileExW` fallback).

use std::cell::RefCell;
use std::mem::offset_of;
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BAD_NET_NAME, ERROR_BAD_NETPATH, ERROR_CANT_ACCESS_FILE,
    ERROR_DEVICE_NOT_CONNECTED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION, ERROR_INVALID_NAME,
    ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED,
    ERROR_PATH_NOT_FOUND, ERROR_PRIVILEGE_NOT_HELD, ERROR_SHARING_VIOLATION, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL,
    FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_LARGE_FETCH, FileFullDirectoryInfo, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileInformationByHandleEx,
    OPEN_EXISTING, WIN32_FIND_DATAW,
};

use crate::win32_util::{RawHandleGuard, extended_api_path_u16};

const K_ENUM_BUFFER_SIZE: usize = 64 * 1024;

#[repr(C, align(8))]
struct AlignedDirBuffer {
    bytes: [u8; K_ENUM_BUFFER_SIZE],
}

thread_local! {
    static ENUM_BUFFER: RefCell<Box<AlignedDirBuffer>> = RefCell::new(Box::new(AlignedDirBuffer {
        bytes: [0u8; K_ENUM_BUFFER_SIZE],
    }));
}

fn build_entry_prefix(dir_api_path: &[u16]) -> Vec<u16> {
    let mut entry_prefix = Vec::with_capacity(dir_api_path.len() + 1);
    entry_prefix.extend_from_slice(dir_api_path);
    if !entry_prefix.is_empty()
        && entry_prefix.last().copied() != Some(b'\\' as u16)
        && entry_prefix.last().copied() != Some(b'/' as u16)
    {
        entry_prefix.push(b'\\' as u16);
    }
    entry_prefix
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirectoryEntry {
    pub name: Vec<u16>,
    pub is_directory: bool,
    pub accessible: bool,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub attributes: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnumerationStatus {
    Success = 0,
    AccessDenied = 1,
    #[default]
    NotFound = 2,
    IoError = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnumerationResult {
    pub status: EnumerationStatus,
    pub entries: Vec<DirectoryEntry>,
}

const fn is_fallback_enumeration_error(error: u32) -> bool {
    error == ERROR_INVALID_PARAMETER
        || error == ERROR_NOT_SUPPORTED
        || error == ERROR_INVALID_FUNCTION
}

const fn classify_open_error(error: u32) -> EnumerationStatus {
    match error {
        ERROR_ACCESS_DENIED | ERROR_PRIVILEGE_NOT_HELD => EnumerationStatus::AccessDenied,
        ERROR_FILE_NOT_FOUND
        | ERROR_PATH_NOT_FOUND
        | ERROR_INVALID_NAME
        | ERROR_BAD_NETPATH
        | ERROR_BAD_NET_NAME
        | ERROR_DEVICE_NOT_CONNECTED => EnumerationStatus::NotFound,
        ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION | ERROR_CANT_ACCESS_FILE => {
            EnumerationStatus::IoError
        }
        _ => EnumerationStatus::IoError,
    }
}

/// Classifies a failed listing call on a folder that is known to exist.
const fn classify_listing_error(error: u32) -> EnumerationStatus {
    match error {
        // The root of an empty FAT drive has no entries at all, not even `.`.
        ERROR_NO_MORE_FILES | ERROR_FILE_NOT_FOUND => EnumerationStatus::Success,
        _ => classify_open_error(error),
    }
}

fn is_dot_or_dotdot(name: &[u16]) -> bool {
    (name.len() == 1 && name[0] == b'.' as u16)
        || (name.len() == 2 && name[0] == b'.' as u16 && name[1] == b'.' as u16)
}

struct FindHandleGuard(HANDLE);

impl Drop for FindHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an open search handle returned by `FindFirstFileExW`.
            unsafe {
                let _ = FindClose(self.0);
            }
        }
    }
}

fn enumerate_with_find_first(entry_prefix: &[u16], folder_exists: bool) -> EnumerationResult {
    let mut result = EnumerationResult::default();
    let mut search_path = Vec::with_capacity(entry_prefix.len() + 2);
    search_path.extend_from_slice(entry_prefix);
    search_path.push(b'*' as u16);
    search_path.push(0);

    let mut find_data = WIN32_FIND_DATAW::default();
    // SAFETY: `search_path` is NUL-terminated UTF-16 and `find_data` is stack-allocated.
    let raw_handle = unsafe {
        FindFirstFileExW(
            search_path.as_ptr(),
            FindExInfoBasic,
            (&raw mut find_data).cast(),
            FindExSearchNameMatch,
            ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if raw_handle == INVALID_HANDLE_VALUE {
        // SAFETY: `GetLastError` reads thread-local last error from `FindFirstFileExW`.
        let error = unsafe { GetLastError() };
        result.status = if folder_exists {
            classify_listing_error(error)
        } else {
            classify_open_error(error)
        };
        return result;
    }
    let find_guard = FindHandleGuard(raw_handle);

    loop {
        let name_len = find_data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(find_data.cFileName.len());
        let name = &find_data.cFileName[..name_len];
        if !is_dot_or_dotdot(name) {
            let is_directory = (find_data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
            let size_bytes = if is_directory {
                0
            } else {
                (u64::from(find_data.nFileSizeHigh) << 32) | u64::from(find_data.nFileSizeLow)
            };
            let creation_time = (u64::from(find_data.ftCreationTime.dwHighDateTime) << 32)
                | u64::from(find_data.ftCreationTime.dwLowDateTime);
            let last_modified_time = (u64::from(find_data.ftLastWriteTime.dwHighDateTime) << 32)
                | u64::from(find_data.ftLastWriteTime.dwLowDateTime);

            result.entries.push(DirectoryEntry {
                name: name.to_vec(),
                is_directory,
                accessible: true,
                size_bytes,
                allocated_size_bytes: 0,
                allocated_size_known: false,
                creation_time,
                last_modified_time,
                attributes: find_data.dwFileAttributes,
            });
        }

        // SAFETY: `find_guard.0` is an open search handle and `find_data` is writable.
        if unsafe { FindNextFileW(find_guard.0, &raw mut find_data) } == 0 {
            break;
        }
    }

    // SAFETY: `GetLastError` reads thread-local last error from `FindNextFileW`.
    let final_error = unsafe { GetLastError() };
    result.status = if final_error == ERROR_NO_MORE_FILES {
        EnumerationStatus::Success
    } else {
        classify_open_error(final_error)
    };
    result
}

/// Enumerates a directory using `FileFullDirectoryInfo` (capturing `AllocationSize`)
/// with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL`, falling back to
/// `FindFirstFileExW` on unsupported filesystems.
#[must_use]
pub fn enumerate_directory_degraded(directory_path: &[u16]) -> EnumerationResult {
    let mut result = EnumerationResult::default();
    let mut wide_dir = extended_api_path_u16(directory_path);
    wide_dir.push(0);

    // SAFETY: `wide_dir` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_NO_RECALL` prevents
    // hydrating cloud placeholder files.
    let raw_handle = unsafe {
        CreateFileW(
            wide_dir.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
            ptr::null_mut(),
        )
    };
    let Some(dir_handle) = RawHandleGuard::from_raw(raw_handle) else {
        // SAFETY: `GetLastError` reads thread-local last error from `CreateFileW`.
        let open_error = unsafe { GetLastError() };
        if is_fallback_enumeration_error(open_error) {
            let entry_prefix = build_entry_prefix(&wide_dir[..wide_dir.len() - 1]);
            return enumerate_with_find_first(&entry_prefix, false);
        }
        result.status = classify_open_error(open_error);
        return result;
    };

    let min_record_bytes = offset_of!(FILE_FULL_DIR_INFO, FileName);
    let record_align = align_of::<FILE_FULL_DIR_INFO>();
    let mut needs_fallback = false;

    ENUM_BUFFER.with(|cell| {
        let mut buffer = cell.borrow_mut();
        loop {
            // SAFETY: `dir_handle` is a valid directory handle and `buffer.bytes` is aligned
            // to `FILE_FULL_DIR_INFO` with size `K_ENUM_BUFFER_SIZE`.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    dir_handle.as_raw(),
                    FileFullDirectoryInfo,
                    buffer.bytes.as_mut_ptr().cast(),
                    K_ENUM_BUFFER_SIZE as u32,
                )
            };
            if ok == 0 {
                // SAFETY: `GetLastError` reads thread-local last error from `GetFileInformationByHandleEx`.
                let enum_error = unsafe { GetLastError() };
                if is_fallback_enumeration_error(enum_error) {
                    needs_fallback = true;
                    break;
                }
                result.status = classify_listing_error(enum_error);
                if result.status != EnumerationStatus::Success {
                    result.entries.clear();
                }
                break;
            }

            if result.entries.is_empty() {
                result.entries.reserve(32);
            }

            let mut offset = 0usize;
            loop {
                if offset > K_ENUM_BUFFER_SIZE || K_ENUM_BUFFER_SIZE - offset < min_record_bytes {
                    result.entries.clear();
                    result.status = EnumerationStatus::IoError;
                    return;
                }
                // SAFETY: `offset` is bounded within `buffer.bytes` and aligned to `record_align`.
                let info = unsafe {
                    &*(buffer
                        .bytes
                        .as_ptr()
                        .add(offset)
                        .cast::<FILE_FULL_DIR_INFO>())
                };
                let remaining_bytes = K_ENUM_BUFFER_SIZE - offset;
                let record_limit = if info.NextEntryOffset != 0 {
                    let next = info.NextEntryOffset as usize;
                    if next < min_record_bytes
                        || !next.is_multiple_of(record_align)
                        || next > remaining_bytes
                    {
                        result.entries.clear();
                        result.status = EnumerationStatus::IoError;
                        return;
                    }
                    next
                } else {
                    remaining_bytes
                };

                let name_bytes = info.FileNameLength as usize;
                if name_bytes == 0
                    || !name_bytes.is_multiple_of(2)
                    || name_bytes > record_limit - min_record_bytes
                {
                    result.entries.clear();
                    result.status = EnumerationStatus::IoError;
                    return;
                }

                let name_chars = name_bytes / 2;
                // SAFETY: `info.FileName` has `name_chars` UTF-16 code units inside `record_limit`.
                let name_slice =
                    unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_chars) };
                if !is_dot_or_dotdot(name_slice) {
                    let is_directory = (info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
                    let (size_bytes, allocated_size_bytes, allocated_size_known) = if is_directory {
                        (0, 0, false)
                    } else {
                        let sz = if info.EndOfFile >= 0 {
                            info.EndOfFile as u64
                        } else {
                            0
                        };
                        let alloc_known = info.AllocationSize >= 0;
                        let alloc = if alloc_known {
                            info.AllocationSize as u64
                        } else {
                            0
                        };
                        (sz, alloc, alloc_known)
                    };

                    result.entries.push(DirectoryEntry {
                        name: name_slice.to_vec(),
                        is_directory,
                        accessible: true,
                        size_bytes,
                        allocated_size_bytes,
                        allocated_size_known,
                        creation_time: info.CreationTime as u64,
                        last_modified_time: info.LastWriteTime as u64,
                        attributes: info.FileAttributes,
                    });
                }

                if info.NextEntryOffset == 0 {
                    break;
                }
                offset += info.NextEntryOffset as usize;
            }
        }
    });

    if needs_fallback {
        drop(dir_handle);
        let entry_prefix = build_entry_prefix(&wide_dir[..wide_dir.len() - 1]);
        return enumerate_with_find_first(&entry_prefix, true);
    }

    result
}

/// Convenience wrapper accepting a UTF-8 path string.
#[must_use]
pub fn enumerate_directory_degraded_str(directory_path: &str) -> EnumerationResult {
    let units: Vec<u16> = directory_path.encode_utf16().collect();
    enumerate_directory_degraded(&units)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn an_empty_drive_root_is_a_listing_without_entries() {
        let empty = classify_listing_error(ERROR_FILE_NOT_FOUND);
        assert_eq!(empty, EnumerationStatus::Success);
        let unplugged = classify_listing_error(ERROR_DEVICE_NOT_CONNECTED);
        assert_eq!(unplugged, EnumerationStatus::NotFound);
        let missing = classify_open_error(ERROR_FILE_NOT_FOUND);
        assert_eq!(missing, EnumerationStatus::NotFound);
    }

    #[test]
    fn enumerates_temp_directory_files_and_dirs_and_reports_not_found() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root =
            std::env::temp_dir().join(format!("ff_degraded_enum_{}_{nanos}", std::process::id()));
        let sub = root.join("sub_dir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("alpha.txt"), b"hello").unwrap();

        let res = enumerate_directory_degraded_str(&root.to_string_lossy());
        assert_eq!(res.status, EnumerationStatus::Success);
        let names: Vec<String> = res
            .entries
            .iter()
            .map(|e| String::from_utf16_lossy(&e.name))
            .collect();
        assert!(names.contains(&"sub_dir".to_owned()));
        assert!(names.contains(&"alpha.txt".to_owned()));

        let missing =
            enumerate_directory_degraded_str(&root.join("does_not_exist").to_string_lossy());
        assert_eq!(missing.status, EnumerationStatus::NotFound);

        let _ = std::fs::remove_dir_all(&root);
    }
}
