//! Isolated Win32 I/O and ordinal comparison helpers for `ff-protocol`.
//!
//! All `unsafe` Win32 calls in `ff-protocol` are confined to this module; all
//! parsing, serialization, and protocol validation modules remain 100% safe Rust.

use std::cmp::Ordering;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_PATH_NOT_FOUND, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CSTR_LESS_THAN, CompareStringOrdinal};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, DELETE, DeleteFileW, FILE_APPEND_DATA,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers, GetDriveTypeW,
    GetFileAttributesW, GetFileInformationByHandle, GetLogicalDrives, INVALID_FILE_ATTRIBUTES,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS,
};
use windows_sys::Win32::System::Environment::GetEnvironmentVariableW;
use windows_sys::Win32::System::SystemInformation::GetTickCount64;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const core::ffi::c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: HANDLE,
    ) -> HANDLE;

    fn WriteFile(
        h_file: HANDLE,
        lp_buffer: *const u8,
        n_number_of_bytes_to_write: u32,
        lp_number_of_bytes_written: *mut u32,
        lp_overlapped: *mut core::ffi::c_void,
    ) -> i32;

    fn GetCurrentThreadId() -> u32;
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            // SAFETY: `self.0` is an open Win32 handle owned solely by this guard.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn to_wide_nul(text: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    wide
}

pub(crate) fn file_api_path(path: &str) -> String {
    let converted = path.replace('/', "\\");
    if converted.starts_with("\\\\?\\") || converted.starts_with("\\\\.\\") {
        return converted;
    }
    if let Some(rest) = converted.strip_prefix("\\\\") {
        return format!("\\\\?\\UNC\\{rest}");
    }
    let bytes = converted.as_bytes();
    if bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\' {
        return format!("\\\\?\\{converted}");
    }
    converted
}

pub(crate) fn compare_string_ordinal(left: &[u16], right: &[u16], ignore_case: bool) -> Ordering {
    let Ok(left_len) = i32::try_from(left.len()) else {
        return compare_u16_chunked(left, right, ignore_case);
    };
    let Ok(right_len) = i32::try_from(right.len()) else {
        return compare_u16_chunked(left, right, ignore_case);
    };
    // SAFETY: `left` and `right` are valid UTF-16 slices whose lengths fit in `i32`.
    // Passing `cchCount` explicitly means `CompareStringOrdinal` never reads past slice bounds.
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
    const CHUNK: usize = i32::MAX as usize / 2;
    let mut i = 0usize;
    while i < left.len() && i < right.len() {
        let l_end = (i + CHUNK).min(left.len());
        let r_end = (i + CHUNK).min(right.len());
        let l_slice = &left[i..l_end];
        let r_slice = &right[i..r_end];
        let min_len = l_slice.len().min(r_slice.len());
        let ord = compare_string_ordinal(&l_slice[..min_len], &r_slice[..min_len], ignore_case);
        if ord != Ordering::Equal {
            return ord;
        }
        i += min_len;
    }
    left.len().cmp(&right.len())
}

pub(crate) fn get_environment_variable(name: &str) -> Option<String> {
    let wide_name = to_wide_nul(name);
    let mut buf = vec![0u16; 32768];
    // SAFETY: `wide_name` is NUL-terminated and `buf` has capacity `32768` u16 elements.
    let len =
        unsafe { GetEnvironmentVariableW(wide_name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    String::from_utf16(&buf[..len as usize]).ok()
}

pub(crate) fn get_logical_drives() -> u32 {
    // SAFETY: `GetLogicalDrives` takes no pointers and returns a bitmask of mounted drive letters.
    unsafe { GetLogicalDrives() }
}

pub(crate) fn get_drive_type(root: &str) -> u32 {
    let wide = to_wide_nul(root);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 drive root string.
    unsafe { GetDriveTypeW(wide.as_ptr()) }
}

pub(crate) fn current_process_id() -> u32 {
    std::process::id()
}

pub(crate) fn current_thread_id() -> u32 {
    // SAFETY: `GetCurrentThreadId` takes no parameters and cannot fail.
    unsafe { GetCurrentThreadId() }
}

pub(crate) fn path_is_missing(path: &str) -> bool {
    let wide = to_wide_nul(&file_api_path(path));
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs != INVALID_FILE_ATTRIBUTES {
        return false;
    }
    // SAFETY: `GetLastError` reads thread-local last error set by `GetFileAttributesW`.
    let err = unsafe { GetLastError() };
    err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND
}

pub(crate) fn write_bytes_atomically(path: &str, bytes: &[u8]) -> bool {
    static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);
    let pid = current_process_id();
    // SAFETY: `GetTickCount64` takes no pointers and returns monotonic milliseconds.
    let tick = unsafe { GetTickCount64() };

    let mut chosen_handle: Option<OwnedHandle> = None;
    let mut temp_wide: Vec<u16> = Vec::new();
    for _ in 0..16 {
        let seq = NEXT_TEMPORARY.fetch_add(1, AtomicOrdering::Relaxed);
        let temp_path = file_api_path(&format!("{path}.write-{pid}-{tick}-{seq}.tmp"));
        temp_wide = to_wide_nul(&temp_path);
        // SAFETY: `temp_wide` is NUL-terminated; exclusive `CREATE_NEW` with
        // `FILE_FLAG_OPEN_REPARSE_POINT` refuses to follow or truncate existing files/links.
        let handle = unsafe {
            CreateFileW(
                temp_wide.as_ptr(),
                GENERIC_WRITE,
                0,
                ptr::null(),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            chosen_handle = Some(OwnedHandle(handle));
            break;
        }
        // SAFETY: `GetLastError` reads thread-local last error from `CreateFileW`.
        let err = unsafe { GetLastError() };
        if err != ERROR_FILE_EXISTS && err != ERROR_ALREADY_EXISTS {
            return false;
        }
    }

    let Some(handle) = chosen_handle else {
        return false;
    };

    let mut written_ok = true;
    let mut offset = 0usize;
    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        let chunk_len = remaining.min(u32::MAX as usize) as u32;
        let mut count: u32 = 0;
        // SAFETY: `handle.0` is valid and `bytes[offset..offset + chunk_len]` is readable.
        let ok = unsafe {
            WriteFile(
                handle.0,
                bytes.as_ptr().add(offset),
                chunk_len,
                &mut count,
                ptr::null_mut(),
            )
        };
        if ok == 0 || count == 0 {
            written_ok = false;
            break;
        }
        offset += count as usize;
    }

    if written_ok {
        // SAFETY: `handle.0` is a valid writable file handle.
        written_ok = unsafe { FlushFileBuffers(handle.0) } != 0;
    }
    drop(handle);

    let dest_wide = to_wide_nul(&file_api_path(path));
    if written_ok {
        // SAFETY: Both `temp_wide` and `dest_wide` are NUL-terminated UTF-16 paths.
        let moved = unsafe {
            MoveFileExW(
                temp_wide.as_ptr(),
                dest_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved != 0 {
            return true;
        }
    }

    // SAFETY: Delete only the exclusive temp file created by this call.
    unsafe {
        DeleteFileW(temp_wide.as_ptr());
    }
    false
}

fn regular_file_size(path: &str) -> Option<u64> {
    let api = file_api_path(path);
    let meta = std::fs::symlink_metadata(&api).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    Some(meta.len())
}

fn is_directory_or_reparse_point(path: &str) -> bool {
    let wide = to_wide_nul(&file_api_path(path));
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return false;
    }
    (attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) != 0
}

fn try_rotate_log_file(path: &str, incoming_bytes: u64, max_bytes: u64) {
    let lock_path = file_api_path(&format!("{path}.rotlock"));
    let lock_wide = to_wide_nul(&lock_path);

    // Coordinate multi-process rotation with an exclusive auto-deleting lock file so two
    // processes observing size >= max_bytes simultaneously never double-rotate a fresh log.
    let mut lock_guard: Option<OwnedHandle> = None;
    for attempt in 0..8u32 {
        // SAFETY: `lock_wide` is NUL-terminated; exclusive `share_mode = 0` with
        // `FILE_FLAG_DELETE_ON_CLOSE` and `FILE_FLAG_OPEN_REPARSE_POINT` prevents symlink
        // traversal and auto-cleans even on abnormal process exit.
        let raw = unsafe {
            CreateFileW(
                lock_wide.as_ptr(),
                GENERIC_WRITE | DELETE,
                0,
                ptr::null(),
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_HIDDEN | FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        if raw != INVALID_HANDLE_VALUE {
            lock_guard = Some(OwnedHandle(raw));
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(u64::from(attempt + 1) * 2));
    }
    let Some(_lock) = lock_guard else {
        return;
    };

    // Re-check size after acquiring lock in case a peer process already rotated the log.
    let Some(cur_size) = regular_file_size(path) else {
        return;
    };
    if cur_size == 0 || cur_size.saturating_add(incoming_bytes) <= max_bytes {
        return;
    }
    if is_directory_or_reparse_point(path) {
        return;
    }

    let backup_path = format!("{path}.1");
    if is_directory_or_reparse_point(&backup_path) {
        return;
    }

    let src_wide = to_wide_nul(&file_api_path(path));
    let dst_wide = to_wide_nul(&file_api_path(&backup_path));
    // SAFETY: Both `src_wide` and `dst_wide` are NUL-terminated UTF-16 paths; all log writers
    // open with `FILE_SHARE_DELETE`, allowing atomic rename while in-flight appends finish.
    unsafe {
        let _ = MoveFileExW(
            src_wide.as_ptr(),
            dst_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        );
    }
}

pub(crate) fn append_atomic_log_line_with_rotation(
    path: &str,
    bytes: &[u8],
    max_bytes: u64,
) -> bool {
    if max_bytes > 0
        && let Some(cur_size) = regular_file_size(path)
        && cur_size > 0
        && cur_size.saturating_add(bytes.len() as u64) > max_bytes
    {
        try_rotate_log_file(path, bytes.len() as u64, max_bytes);
    }
    append_atomic_log_line(path, bytes)
}

pub(crate) fn append_atomic_log_line(path: &str, bytes: &[u8]) -> bool {
    let Ok(write_len) = u32::try_from(bytes.len()) else {
        return false;
    };
    let wide_path = to_wide_nul(&file_api_path(path));
    // SAFETY: `wide_path` is NUL-terminated; `FILE_APPEND_DATA` (without `FILE_WRITE_DATA`)
    // delegates offset selection to the filesystem atomically across processes, and
    // `FILE_FLAG_OPEN_REPARSE_POINT` prevents traversing symlinks/junctions.
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            FILE_APPEND_DATA,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return false;
    }
    let guard = OwnedHandle(handle);

    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a plain Win32 POD struct of integers and handles;
    // zero-initializing before `GetFileInformationByHandle` populates it is valid.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `guard.0` is an open file handle and `info` is a stack-allocated struct.
    if unsafe { GetFileInformationByHandle(guard.0, &mut info) } == 0 {
        return false;
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return false;
    }

    let mut written: u32 = 0;
    // SAFETY: `guard.0` is valid, `bytes` is valid for `write_len` bytes, and `WriteFile`
    // writes the entire line in a single atomic append.
    let ok = unsafe {
        WriteFile(
            guard.0,
            bytes.as_ptr(),
            write_len,
            &mut written,
            ptr::null_mut(),
        )
    };
    ok != 0 && written == write_len
}
