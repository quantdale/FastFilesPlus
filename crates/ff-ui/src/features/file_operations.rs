//! Dedicated STA COM `FileOperations` worker (`CLSID_FileOperation` +
//! `IFileOperationProgressSink`), `PreMutationHook`, two-phase replacement
//! safety, long-path fallbacks, `MoveFileExW(..., 0)` non-replacing rename,
//! two-phase `.ff_batch_<pid>_<seq>.tmp` `BatchRename` with swap/chain
//! rollback, `RestartManagerAttribution`, and `OperationHistory` Undo/Redo
//! (`FileOperations.*`).

use std::collections::{BTreeSet, VecDeque};
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ff_protocol::windows_path::{case_insensitive_path_less, windows_path_equal};
use ff_ui_core::file_ops::{
    ConflictChoice, ConflictDecision, OperationHistory, ReplacementSafety, ReplacementTarget,
    RestorePlanItem, ReversibleOperation, ReversibleOperationKind, ReversiblePath,
    TransferPlanItem, UndoRedoReconciler, build_link_plan, build_restore_plan, build_transfer_plan,
    evaluate_replacement_safety, is_requested_cancellation_failure, is_valid_file_name,
};
use ff_ui_win32::extended_path::{
    extended_length_path, extended_length_path_wide, strip_extended_length_prefix,
};
use ff_ui_win32::guards::CoInitGuard;
use ff_ui_win32::owned_message_drain::drain_owned_messages_on_destroy;
use ff_ui_win32::util::{from_wide_null, to_wide_null};
use parking_lot::Mutex;
use windows::Win32::Foundation::{
    E_ACCESSDENIED, E_FAIL, ERROR_ALREADY_EXISTS, ERROR_CANCELLED, ERROR_CANNOT_MAKE,
    ERROR_DISK_FULL, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_FILENAME_EXCED_RANGE,
    ERROR_HANDLE_DISK_FULL, ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION,
    ERROR_NO_MORE_FILES, ERROR_NOT_SAME_DEVICE, ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND,
    ERROR_SHARING_VIOLATION, GetLastError, HGLOBAL, HWND, INVALID_HANDLE_VALUE, LPARAM, MAX_PATH,
    S_OK, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    CopyFileW, CreateDirectoryW, DeleteFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileAttributesW,
    INVALID_FILE_ATTRIBUTES, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
    RemoveDirectoryW, WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistStream, IStream,
};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};

const K_FORMAT_MESSAGE_FROM_SYSTEM: u32 = 0x0000_1000;
const K_FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x0000_0200;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FormatMessageW(
        dwflags: u32,
        lpsource: *const c_void,
        dwmessageid: u32,
        dwlanguageid: u32,
        lpbuffer: *mut u16,
        nsize: u32,
        arguments: *const c_void,
    ) -> u32;
}
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_RENAMEONCOLLISION, FOF_SILENT,
    FOF_WANTNUKEWARNING, FOFX_ADDUNDORECORD, FOFX_RECYCLEONDELETE, FileOperation, GPFIDL_DEFAULT,
    IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
    IShellLinkW, SHCreateItemFromIDList, SHCreateItemFromParsingName, SHGetIDListFromObject,
    SHGetPathFromIDListEx, SICHINT_CANONICAL, SIGDN_FILESYSPATH, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW, WM_APP, WM_QUIT,
    WM_USER,
};
use windows_core::{BOOL, HRESULT, Interface, PCWSTR, Ref, Result, implement};

use crate::features::conflict_dialog::FileOperationConflictQuestion;
use crate::features::new_file_writer::write_new_file_stream;
use crate::features::restart_manager::{
    format_lock_attribution_message, is_lock_sharing_error_code, query_locking_processes,
};
use crate::shell_bridge::{
    BridgeFileOpEvent, BridgeFileOpEventKind, BridgeFileOpFailure, BridgeFileOpKind,
    BridgeFileOpRequest, BridgeHwnd, BridgePreMutationHook, FileOpsHost,
};

pub const K_WM_APP_FILE_OPERATION_EVENT: u32 = WM_APP + 2;
pub const K_WM_APP_FILE_OPERATION_CONFLICT: u32 = WM_APP + 8;
pub const K_WM_APP_FILE_OPERATION_AVAILABILITY: u32 = WM_APP + 14;
const K_WM_APP_FILE_OPERATION_REQUEST: u32 = WM_APP + 41;
const K_PROGRESS_POST_INTERVAL: Duration = Duration::from_millis(34);

const K_COPYENGINE_E_SHARING_VIOLATION_SRC: i32 = 0x8027_0001u32 as i32;
const K_COPYENGINE_E_SHARING_VIOLATION_DEST: i32 = 0x8027_0002u32 as i32;

const fn hresult_from_win32(err: u32) -> i32 {
    if err == 0 {
        0
    } else {
        ((err & 0x0000_FFFF) | (7 << 16) | 0x8000_0000) as i32
    }
}

/// Full event payload posted (`Box::into_raw`) to `event_window` on
/// `K_WM_APP_FILE_OPERATION_EVENT` (includes `reversible_operation` for Undo/Redo).
#[derive(Debug, Clone, PartialEq)]
pub struct FileOpPostedEvent {
    pub bridge: BridgeFileOpEvent,
    pub reversible_operation: Option<ReversibleOperation>,
}

/// Internal request queued onto the STA worker.
#[derive(Debug, Clone)]
struct QueuedRequest {
    bridge: BridgeFileOpRequest,
    transfer_plan: Vec<TransferPlanItem>,
    restore_paths: Vec<ReversiblePath>,
    cancelled_before_start: bool,
}

impl From<BridgeFileOpRequest> for QueuedRequest {
    fn from(bridge: BridgeFileOpRequest) -> Self {
        Self {
            bridge,
            transfer_plan: Vec::new(),
            restore_paths: Vec::new(),
            cancelled_before_start: false,
        }
    }
}

/// Native same-volume non-replacing rename (`MoveFileExW(..., 0)`).
pub fn rename_without_replacement(source: &str, destination: &str) -> i32 {
    let src_w = extended_length_path_wide(source);
    let dst_w = extended_length_path_wide(destination);
    // SAFETY: `dwFlags = 0` forbids replacement (`MOVEFILE_REPLACE_EXISTING`) and cross-volume copy (`MOVEFILE_COPY_ALLOWED`).
    if unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            Default::default(),
        )
        .is_ok()
    } {
        S_OK.0
    } else {
        // SAFETY: Capturing immediate Win32 error from `MoveFileExW`.
        hresult_from_win32(unsafe { GetLastError().0 })
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct PathKey(String);

impl Ord for PathKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if windows_path_equal(&self.0, &other.0) {
            std::cmp::Ordering::Equal
        } else if case_insensitive_path_less(&self.0, &other.0) {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        }
    }
}

impl PartialOrd for PathKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Preserves an unreported phase error before recording unexecuted replacements.
pub fn complete_operation_failures(
    failures: &mut Vec<BridgeFileOpFailure>,
    result_hr: i32,
    cancellation_requested: bool,
    sources: &[String],
    destination: &str,
    completed_paths: &[ReversiblePath],
    unexecuted_replacements: &[ReplacementTarget],
) {
    let phase_error_missing = result_hr < 0
        && !is_requested_cancellation_failure(result_hr, cancellation_requested)
        && !failures.iter().any(|f| f.hresult == result_hr);

    if phase_error_missing && !failures.is_empty() {
        failures.push(BridgeFileOpFailure {
            path: destination.to_owned(),
            hresult: result_hr,
            cleanup_hresult: S_OK.0,
            details: String::new(),
        });
    } else if phase_error_missing {
        let source_set: BTreeSet<PathKey> = sources.iter().map(|s| PathKey(s.clone())).collect();
        let completed_set: BTreeSet<PathKey> = completed_paths
            .iter()
            .map(|p| PathKey(p.original_path.clone()))
            .collect();
        let unexecuted_set: BTreeSet<PathKey> = unexecuted_replacements
            .iter()
            .map(|t| PathKey(t.source.clone()))
            .collect();
        let unidentifiable = completed_paths.iter().any(|p| {
            p.original_path.is_empty() || !source_set.contains(&PathKey(p.original_path.clone()))
        });
        if !unidentifiable {
            for src in sources {
                let k = PathKey(src.clone());
                if !unexecuted_set.contains(&k) && !completed_set.contains(&k) {
                    failures.push(BridgeFileOpFailure {
                        path: src.clone(),
                        hresult: result_hr,
                        cleanup_hresult: S_OK.0,
                        details: String::new(),
                    });
                }
            }
        }
        if failures.is_empty() {
            failures.push(BridgeFileOpFailure {
                path: destination.to_owned(),
                hresult: result_hr,
                cleanup_hresult: S_OK.0,
                details: String::new(),
            });
        }
    }

    for target in unexecuted_replacements {
        failures.push(BridgeFileOpFailure {
            path: target.source.clone(),
            hresult: hresult_from_win32(ERROR_OPERATION_ABORTED.0),
            cleanup_hresult: S_OK.0,
            details: String::new(),
        });
    }
}

/// Retains authoritative terminal failure lists while preventing progress ticks
/// from wiping recorded failures.
pub fn retain_last_operation_failures(
    retained: &mut Vec<BridgeFileOpFailure>,
    event: &BridgeFileOpEvent,
    aggregate_with_existing: bool,
) {
    if !matches!(
        event.kind,
        BridgeFileOpEventKind::Completed | BridgeFileOpEventKind::Cancelled
    ) {
        return;
    }
    if aggregate_with_existing {
        retained.extend(event.failures.iter().cloned());
    } else {
        *retained = event.failures.clone();
    }
}

/// Formats human-readable recovery guidance + hex HRESULT code.
#[must_use]
pub fn describe_file_operation_failure(error: i32) -> String {
    let description = if error == K_COPYENGINE_E_SHARING_VIOLATION_SRC {
        "The source file is in use. Close the app using it, then try the operation again."
            .to_owned()
    } else if error == K_COPYENGINE_E_SHARING_VIOLATION_DEST {
        "The destination file is in use. Close the app using it, then try the operation again."
            .to_owned()
    } else if error == hresult_from_win32(ERROR_SHARING_VIOLATION.0)
        || error == hresult_from_win32(ERROR_LOCK_VIOLATION.0)
    {
        "A file is in use. Close the app using it, then try the operation again.".to_owned()
    } else if error == E_ACCESSDENIED.0 {
        "Access was denied. Check the file's permissions and read-only setting, or choose another destination.".to_owned()
    } else if error == hresult_from_win32(ERROR_DISK_FULL.0)
        || error == hresult_from_win32(ERROR_HANDLE_DISK_FULL.0)
    {
        "There is not enough free space. Free space on the destination drive or choose another destination.".to_owned()
    } else if error == hresult_from_win32(ERROR_FILE_NOT_FOUND.0)
        || error == hresult_from_win32(ERROR_PATH_NOT_FOUND.0)
    {
        "A file or folder is no longer available. Check its location and connected drives, then try again.".to_owned()
    } else {
        let mut msg = [0u16; 1024];
        // SAFETY: Querying system error message string into fixed UTF-16 stack buffer.
        let len = unsafe {
            FormatMessageW(
                K_FORMAT_MESSAGE_FROM_SYSTEM | K_FORMAT_MESSAGE_IGNORE_INSERTS,
                std::ptr::null(),
                error as u32,
                0,
                msg.as_mut_ptr(),
                msg.len() as u32,
                std::ptr::null(),
            )
        };
        let s = if len > 0 {
            from_wide_null(&msg[..len as usize]).trim().to_owned()
        } else {
            String::new()
        };
        if s.is_empty() {
            "Windows could not complete this file operation.".to_owned()
        } else {
            s
        }
    };
    format!("{description} (0x{:08X})", error as u32)
}

fn join_win32_path(directory: &str, leaf: &str) -> String {
    if directory.is_empty() {
        return leaf.to_owned();
    }
    if directory.ends_with('\\') || directory.ends_with('/') {
        format!("{directory}{leaf}")
    } else {
        format!("{directory}\\{leaf}")
    }
}

fn leaf_name_of(path: &str) -> String {
    let clean = strip_extended_length_prefix(path);
    match clean.rfind(['\\', '/']) {
        Some(pos) => clean[pos + 1..].to_owned(),
        None => clean,
    }
}

fn parent_path_with_sep(path: &str) -> String {
    match path.rfind(['\\', '/']) {
        Some(pos) => path[..=pos].to_owned(),
        None => String::new(),
    }
}

fn parent_dir_trimmed(path: &str) -> String {
    let clean = strip_extended_length_prefix(path);
    Path::new(&clean)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn normalized_dir(path: &str) -> String {
    let replaced = strip_extended_length_prefix(path).replace('/', "\\");
    let mut trimmed = replaced.trim_end_matches('\\').to_owned();
    if trimmed.len() == 2 && trimmed.as_bytes().get(1) == Some(&b':') {
        trimmed.push('\\');
    }
    trimmed
}

fn is_folder_into_self_or_descendant(source: &str, destination_folder: &str) -> bool {
    if source.is_empty() || destination_folder.is_empty() {
        return false;
    }
    let norm_src = normalized_dir(source);
    let norm_dst = normalized_dir(destination_folder);
    if windows_path_equal(&norm_src, &norm_dst) {
        return true;
    }
    let prefix = if norm_src.ends_with('\\') {
        norm_src
    } else {
        format!("{norm_src}\\")
    };
    norm_dst.len() > prefix.len() && windows_path_equal(&norm_dst[..prefix.len()], &prefix)
}

fn is_same_folder_transfer(source: &str, destination_folder: &str) -> bool {
    if source.is_empty() || destination_folder.is_empty() {
        return false;
    }
    let src_parent = normalized_dir(&parent_path_with_sep(source));
    let dst = normalized_dir(destination_folder);
    windows_path_equal(&src_parent, &dst)
}

fn is_long_win32_path(path: &str) -> bool {
    strip_extended_length_prefix(path).encode_utf16().count() >= MAX_PATH as usize
}

fn path_exists_win32(path: &str) -> bool {
    let ext_w = extended_length_path_wide(path);
    // SAFETY: `GetFileAttributesW` honors `\\?\` extended-length paths.
    unsafe { GetFileAttributesW(PCWSTR(ext_w.as_ptr())) != INVALID_FILE_ATTRIBUTES }
}

fn make_shell_item(path: &str) -> Option<IShellItem> {
    if path.is_empty() {
        return None;
    }
    let clean = strip_extended_length_prefix(path);
    let clean_w = to_wide_null(&clean);
    // SAFETY: `SHCreateItemFromParsingName` parses clean filesystem paths into `IShellItem`.
    let parsed_clean =
        unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(clean_w.as_ptr()), None) };
    if let Ok(item) = parsed_clean {
        return Some(item);
    }
    let ext = extended_length_path(path);
    if ext != clean {
        let ext_w = to_wide_null(&ext);
        // SAFETY: Fallback attempt with extended-length path.
        let parsed_ext = unsafe {
            SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(ext_w.as_ptr()), None)
        };
        if let Ok(item) = parsed_ext {
            return Some(item);
        }
    }
    None
}

fn make_shell_item_from_idlist(pidl_bytes: &[u8]) -> Option<IShellItem> {
    if pidl_bytes.is_empty() {
        return None;
    }
    // SAFETY: `pidl_bytes` holds a serialized `ITEMIDLIST` captured via `SHGetIDListFromObject`.
    unsafe { SHCreateItemFromIDList(pidl_bytes.as_ptr().cast::<ITEMIDLIST>()).ok() }
}

fn get_path_from_idlist_bytes(pidl_bytes: &[u8]) -> String {
    if pidl_bytes.is_empty() {
        return String::new();
    }
    let mut cap = (MAX_PATH as usize) * 4;
    while cap <= 32_768 {
        let mut buf = vec![0u16; cap];
        // SAFETY: `pidl_bytes` is a valid PIDL and `buf` holds `cap` UTF-16 code units.
        let ok = unsafe {
            SHGetPathFromIDListEx(
                pidl_bytes.as_ptr().cast::<ITEMIDLIST>(),
                &mut buf,
                GPFIDL_DEFAULT,
            )
            .as_bool()
        };
        if ok {
            let s = from_wide_null(&buf);
            if s.len() + 1 < cap || cap == 32_768 {
                return s;
            }
        } else if cap == 32_768 {
            break;
        }
        cap = (cap * 2).min(32_768);
    }
    String::new()
}

fn pidl_to_bytes(pidl: *const ITEMIDLIST) -> Vec<u8> {
    if pidl.is_null() {
        return Vec::new();
    }
    // Walk ITEMIDLIST cb sizes until zero terminator + 2-byte null terminator.
    let mut total = 0usize;
    // SAFETY: `pidl` is a valid `ITEMIDLIST` returned by `SHGetIDListFromObject`.
    unsafe {
        let mut cur = pidl.cast::<u8>();
        loop {
            let cb = u16::from_le_bytes([*cur, *cur.add(1)]) as usize;
            total += 2;
            if cb == 0 {
                break;
            }
            if cb < 2 || total + cb > 64 * 1024 {
                return Vec::new();
            }
            total += cb - 2;
            cur = cur.add(cb);
        }
        std::slice::from_raw_parts(pidl.cast::<u8>(), total).to_vec()
    }
}

fn delete_tree_extended(path: &str, cancelled: &AtomicBool) -> i32 {
    if cancelled.load(Ordering::Acquire) {
        return hresult_from_win32(ERROR_CANCELLED.0);
    }
    let ext = extended_length_path(path);
    let ext_w = to_wide_null(&ext);
    // SAFETY: Querying attributes on extended-length path.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(ext_w.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: Capturing immediate Win32 error.
        return hresult_from_win32(unsafe { GetLastError().0 });
    }
    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        // SAFETY: Deleting extended-length file path.
        return if unsafe { DeleteFileW(PCWSTR(ext_w.as_ptr())).is_ok() } {
            S_OK.0
        } else {
            // SAFETY: Capturing immediate Win32 error.
            hresult_from_win32(unsafe { GetLastError().0 })
        };
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        // SAFETY: Removing directory junction/symlink without recursing into target.
        return if unsafe { RemoveDirectoryW(PCWSTR(ext_w.as_ptr())).is_ok() } {
            S_OK.0
        } else {
            // SAFETY: Capturing immediate Win32 error.
            hresult_from_win32(unsafe { GetLastError().0 })
        };
    }

    let pattern = to_wide_null(&join_win32_path(&ext, "*"));
    let mut ffd = WIN32_FIND_DATAW::default();
    // SAFETY: Enumerating directory entries via `FindFirstFileExW`.
    let find_handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&raw mut ffd).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if let Ok(fh) = find_handle
        && fh != INVALID_HANDLE_VALUE
    {
        let mut child_err = S_OK.0;
        loop {
            let name = from_wide_null(&ffd.cFileName);
            if name != "." && name != ".." {
                let child_path = join_win32_path(&ext, &name);
                let hr = delete_tree_extended(&child_path, cancelled);
                if hr < 0 {
                    child_err = hr;
                    break;
                }
            }
            // SAFETY: Advancing `FindNextFileW`.
            if unsafe { FindNextFileW(fh, &raw mut ffd).is_err() } {
                // SAFETY: Checking enumeration termination status.
                let err = unsafe { GetLastError() };
                if err != ERROR_NO_MORE_FILES {
                    child_err = hresult_from_win32(err.0);
                }
                break;
            }
        }
        // SAFETY: Closing `FindFirstFileExW` handle.
        unsafe {
            let _ = FindClose(fh);
        }
        if child_err < 0 {
            return child_err;
        }
    }

    // SAFETY: Removing emptied directory.
    if unsafe { RemoveDirectoryW(PCWSTR(ext_w.as_ptr())).is_ok() } {
        S_OK.0
    } else {
        // SAFETY: Capturing immediate Win32 error.
        hresult_from_win32(unsafe { GetLastError().0 })
    }
}

fn create_dir_all_extended(dir_ext: &str) -> i32 {
    let clean = strip_extended_length_prefix(dir_ext);
    if clean.is_empty() {
        return S_OK.0;
    }
    let w = to_wide_null(dir_ext);
    // SAFETY: Creating extended-length directory.
    if unsafe { CreateDirectoryW(PCWSTR(w.as_ptr()), None).is_ok() } {
        return S_OK.0;
    }
    // SAFETY: Querying Win32 error code immediately after `CreateDirectoryW`.
    let err = unsafe { GetLastError() };
    if err == ERROR_ALREADY_EXISTS {
        return S_OK.0;
    }
    if err == ERROR_PATH_NOT_FOUND
        && let Some(pos) = clean.rfind(['\\', '/'])
        && pos > 2
    {
        let parent = &clean[..pos];
        let is_unc_share_root =
            clean.starts_with(r"\\") && parent.trim_start_matches('\\').matches('\\').count() == 0;
        if !parent.ends_with(':') && !is_unc_share_root {
            let parent_hr = create_dir_all_extended(&extended_length_path(parent));
            if parent_hr < 0 {
                return parent_hr;
            }
            // SAFETY: Retrying `CreateDirectoryW` after parent directory creation.
            if unsafe { CreateDirectoryW(PCWSTR(w.as_ptr()), None).is_ok() } {
                return S_OK.0;
            }
            // SAFETY: Capturing retry error.
            let retry_err = unsafe { GetLastError() };
            if retry_err == ERROR_ALREADY_EXISTS {
                return S_OK.0;
            }
            return hresult_from_win32(retry_err.0);
        }
    }
    hresult_from_win32(err.0)
}

fn copy_tree_extended(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
) -> i32 {
    if cancelled.load(Ordering::Acquire) {
        return hresult_from_win32(ERROR_CANCELLED.0);
    }
    let src_ext = extended_length_path(src_path);
    let dst_ext = extended_length_path(dst_path);
    let src_w = to_wide_null(&src_ext);
    let dst_w = to_wide_null(&dst_ext);
    // SAFETY: Querying source file attributes.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(src_w.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: Capturing Win32 error.
        return hresult_from_win32(unsafe { GetLastError().0 });
    }
    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        if let Some(pos) = strip_extended_length_prefix(&dst_ext).rfind(['\\', '/'])
            && pos > 2
        {
            let parent = &strip_extended_length_prefix(&dst_ext)[..pos];
            if !parent.ends_with(':') {
                let parent_hr = create_dir_all_extended(&extended_length_path(parent));
                if parent_hr < 0 {
                    return parent_hr;
                }
            }
        }
        // SAFETY: Copying extended-length file path.
        return if unsafe {
            CopyFileW(
                PCWSTR(src_w.as_ptr()),
                PCWSTR(dst_w.as_ptr()),
                !replace_existing,
            )
            .is_ok()
        } {
            S_OK.0
        } else {
            // SAFETY: Capturing Win32 error.
            hresult_from_win32(unsafe { GetLastError().0 })
        };
    }
    let dir_hr = create_dir_all_extended(&dst_ext);
    if dir_hr < 0 {
        return dir_hr;
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return S_OK.0;
    }

    let pattern = to_wide_null(&join_win32_path(&src_ext, "*"));
    let mut ffd = WIN32_FIND_DATAW::default();
    // SAFETY: Enumerating source directory via `FindFirstFileExW`.
    let find_handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&raw mut ffd).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if let Ok(fh) = find_handle
        && fh != INVALID_HANDLE_VALUE
    {
        let mut child_err = S_OK.0;
        loop {
            let name = from_wide_null(&ffd.cFileName);
            if name != "." && name != ".." {
                let hr = copy_tree_extended(
                    &join_win32_path(&src_ext, &name),
                    &join_win32_path(&dst_ext, &name),
                    replace_existing,
                    cancelled,
                );
                if hr < 0 {
                    child_err = hr;
                    break;
                }
            }
            // SAFETY: Advancing enumeration.
            if unsafe { FindNextFileW(fh, &raw mut ffd).is_err() } {
                // SAFETY: Checking enumeration termination status.
                let err = unsafe { GetLastError() };
                if err != ERROR_NO_MORE_FILES {
                    child_err = hresult_from_win32(err.0);
                }
                break;
            }
        }
        // SAFETY: Closing find handle.
        unsafe {
            let _ = FindClose(fh);
        }
        if child_err < 0 {
            return child_err;
        }
    }
    S_OK.0
}

fn move_extended(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
) -> i32 {
    if cancelled.load(Ordering::Acquire) {
        return hresult_from_win32(ERROR_CANCELLED.0);
    }
    let src_ext = extended_length_path(src_path);
    let dst_ext = extended_length_path(dst_path);
    let src_w = to_wide_null(&src_ext);
    let dst_w = to_wide_null(&dst_ext);
    let flags = if replace_existing {
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_COPY_ALLOWED
    } else {
        MOVEFILE_COPY_ALLOWED
    };
    // SAFETY: Attempting atomic/copy-allowed move on extended-length paths.
    if unsafe { MoveFileExW(PCWSTR(src_w.as_ptr()), PCWSTR(dst_w.as_ptr()), flags).is_ok() } {
        return S_OK.0;
    }
    // SAFETY: Checking `ERROR_NOT_SAME_DEVICE` for directory cross-volume fallback.
    let err = unsafe { GetLastError() };
    if err == ERROR_NOT_SAME_DEVICE {
        let copy_hr = copy_tree_extended(&src_ext, &dst_ext, replace_existing, cancelled);
        if copy_hr < 0 {
            return copy_hr;
        }
        return delete_tree_extended(&src_ext, cancelled);
    }
    hresult_from_win32(err.0)
}

fn populate_lock_attribution(failures: &mut [BridgeFileOpFailure], extra_candidates: &[String]) {
    let mut candidates = Vec::new();
    let mut has_lock = false;
    for f in failures.iter() {
        if is_lock_sharing_error_code(f.hresult) {
            has_lock = true;
            if !f.path.is_empty() {
                candidates.push(f.path.clone());
            }
        }
    }
    if !has_lock {
        return;
    }
    for extra in extra_candidates {
        if !extra.is_empty() {
            candidates.push(extra.clone());
        }
    }
    let attr = query_locking_processes(&candidates);
    let msg = format_lock_attribution_message(&attr);
    if msg.is_empty() {
        return;
    }
    for f in failures.iter_mut() {
        if is_lock_sharing_error_code(f.hresult) {
            f.details = msg.clone();
        }
    }
}

struct StaShellItem(IShellItem);

// SAFETY: `StaShellItem` is only created, cloned, and dereferenced on the STA `IFileOperation` worker thread.
unsafe impl Send for StaShellItem {}
// SAFETY: `StaShellItem` is guarded by `Mutex<SinkState>` and only dereferenced on the STA thread.
unsafe impl Sync for StaShellItem {}

struct SinkState {
    root_paths: BTreeSet<PathKey>,
    root_items: Vec<StaShellItem>,
    current_item: String,
    failures: Vec<BridgeFileOpFailure>,
    completed_paths: Vec<ReversiblePath>,
    completed: u32,
}

#[implement(IFileOperationProgressSink)]
struct ProgressSink {
    event_poster: Arc<EventPoster>,
    operation: BridgeFileOpKind,
    cancelled: Arc<AtomicBool>,
    recycle: bool,
    state: Mutex<SinkState>,
}

impl ProgressSink {
    fn new(
        event_poster: Arc<EventPoster>,
        operation: BridgeFileOpKind,
        cancelled: Arc<AtomicBool>,
        recycle: bool,
    ) -> Self {
        Self {
            event_poster,
            operation,
            cancelled,
            recycle,
            state: Mutex::new(SinkState {
                root_paths: BTreeSet::new(),
                root_items: Vec::new(),
                current_item: String::new(),
                failures: Vec::new(),
                completed_paths: Vec::new(),
                completed: 0,
            }),
        }
    }

    fn register_root(&self, item: &IShellItem) {
        let p = item_path(Some(item));
        let mut st = self.state.lock();
        if !p.is_empty() {
            st.root_paths.insert(PathKey(p));
        } else {
            st.root_items.push(StaShellItem(item.clone()));
        }
    }

    fn cancelled_result(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(windows_core::Error::from_hresult(HRESULT(
                hresult_from_win32(ERROR_CANCELLED.0),
            )))
        } else {
            Ok(())
        }
    }

    fn pre_item(&self, item: Ref<'_, IShellItem>) -> Result<()> {
        let path = item_path(item.as_ref());
        let completed = {
            let mut st = self.state.lock();
            if !path.is_empty() {
                st.current_item = path.clone();
            }
            st.completed
        };
        self.event_poster.post(
            BridgeFileOpEvent {
                kind: BridgeFileOpEventKind::Progress,
                operation: self.operation,
                current_item: path,
                completed,
                total: 0,
                percent: 0,
                skipped: 0,
                failures: Vec::new(),
                affected_paths: Vec::new(),
                created_paths: Vec::new(),
                clears_cut_clipboard: false,
                cut_clipboard_sequence: 0,
                undo_token: 0,
                destination_directory: String::new(),
                preserve_prior_failures: false,
            },
            None,
        );
        self.cancelled_result()
    }

    fn post_item(
        &self,
        item: Option<&IShellItem>,
        hr: HRESULT,
        created: Option<&IShellItem>,
    ) -> Result<()> {
        if hr.is_err() {
            if !is_requested_cancellation_failure(hr.0, self.cancelled.load(Ordering::Acquire)) {
                let p = item_path(item);
                self.state.lock().failures.push(BridgeFileOpFailure {
                    path: p,
                    hresult: hr.0,
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            }
        } else if let Some(item_ref) = item {
            let mut st = self.state.lock();
            if is_root_item(&st, item_ref) {
                st.completed += 1;
                st.completed_paths.push(ReversiblePath {
                    original_path: item_path(Some(item_ref)),
                    resulting_path: item_path(created),
                    shell_item_id: Vec::new(),
                });
            }
        }
        self.cancelled_result()
    }
}

fn item_path(item: Option<&IShellItem>) -> String {
    let Some(it) = item else {
        return String::new();
    };
    // SAFETY: Querying `SIGDN_FILESYSPATH` and freeing via `CoTaskMemFree`.
    unsafe {
        if let Ok(pwstr) = it.GetDisplayName(SIGDN_FILESYSPATH)
            && !pwstr.is_null()
        {
            let s = pwstr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pwstr.0.cast::<c_void>()));
            return s;
        }
    }
    String::new()
}

fn is_root_item(st: &SinkState, item: &IShellItem) -> bool {
    let path = item_path(Some(item));
    if !path.is_empty() && st.root_paths.contains(&PathKey(path)) {
        return true;
    }
    for root in &st.root_items {
        // SAFETY: Comparing COM `IShellItem` identity via `SICHINT_CANONICAL`.
        if let Ok(order) = unsafe { root.0.Compare(item, SICHINT_CANONICAL.0 as u32) }
            && order == 0
        {
            return true;
        }
    }
    false
}

impl IFileOperationProgressSink_Impl for ProgressSink_Impl {
    fn StartOperations(&self) -> Result<()> {
        Ok(())
    }

    fn FinishOperations(&self, _hrresult: HRESULT) -> Result<()> {
        Ok(())
    }

    fn PreRenameItem(
        &self,
        _dwflags: u32,
        psiitem: Ref<'_, IShellItem>,
        _psznewname: &PCWSTR,
    ) -> Result<()> {
        self.pre_item(psiitem)
    }

    fn PostRenameItem(
        &self,
        _dwflags: u32,
        psiitem: Ref<'_, IShellItem>,
        _psznewname: &PCWSTR,
        hrrename: HRESULT,
        psinewlycreated: Ref<'_, IShellItem>,
    ) -> Result<()> {
        self.post_item(psiitem.as_ref(), hrrename, psinewlycreated.as_ref())
    }

    fn PreMoveItem(
        &self,
        _dwflags: u32,
        psiitem: Ref<'_, IShellItem>,
        _psidestinationfolder: Ref<'_, IShellItem>,
        _psznewname: &PCWSTR,
    ) -> Result<()> {
        self.pre_item(psiitem)
    }

    fn PostMoveItem(
        &self,
        _dwflags: u32,
        psiitem: Ref<'_, IShellItem>,
        _psidestinationfolder: Ref<'_, IShellItem>,
        _psznewname: &PCWSTR,
        hrmove: HRESULT,
        psinewlycreated: Ref<'_, IShellItem>,
    ) -> Result<()> {
        self.post_item(psiitem.as_ref(), hrmove, psinewlycreated.as_ref())
    }

    fn PreCopyItem(
        &self,
        _dwflags: u32,
        psiitem: Ref<'_, IShellItem>,
        _psidestinationfolder: Ref<'_, IShellItem>,
        _psznewname: &PCWSTR,
    ) -> Result<()> {
        self.pre_item(psiitem)
    }

    fn PostCopyItem(
        &self,
        _dwflags: u32,
        psiitem: Ref<'_, IShellItem>,
        _psidestinationfolder: Ref<'_, IShellItem>,
        _psznewname: &PCWSTR,
        hrcopy: HRESULT,
        psinewlycreated: Ref<'_, IShellItem>,
    ) -> Result<()> {
        self.post_item(psiitem.as_ref(), hrcopy, psinewlycreated.as_ref())
    }

    fn PreDeleteItem(&self, _dwflags: u32, psiitem: Ref<'_, IShellItem>) -> Result<()> {
        self.pre_item(psiitem)
    }

    fn PostDeleteItem(
        &self,
        _dwflags: u32,
        psiitem: Ref<'_, IShellItem>,
        hrdelete: HRESULT,
        psinewlycreated: Ref<'_, IShellItem>,
    ) -> Result<()> {
        let prior_len = self.state.lock().completed_paths.len();
        let cb_res = self.post_item(psiitem.as_ref(), hrdelete, None);
        if hrdelete.is_ok() {
            let mut st = self.state.lock();
            if st.completed_paths.len() > prior_len {
                if let Some(recycled) = psinewlycreated.as_ref() {
                    // SAFETY: Capturing recycled item PIDL for Undo Restore; freeing raw PIDL after copy.
                    unsafe {
                        if let Ok(pidl) = SHGetIDListFromObject(recycled)
                            && !pidl.is_null()
                        {
                            let bytes = pidl_to_bytes(pidl);
                            CoTaskMemFree(Some(pidl.cast::<c_void>()));
                            if let Some(last) = st.completed_paths.last_mut() {
                                last.shell_item_id = bytes;
                            }
                        }
                    }
                } else if self.recycle {
                    // Never silently drop permanent deletion when Recycle Bin was requested.
                    let p = item_path(psiitem.as_ref());
                    st.failures.push(BridgeFileOpFailure {
                        path: p,
                        hresult: hresult_from_win32(ERROR_CANNOT_MAKE.0),
                        cleanup_hresult: S_OK.0,
                        details: String::new(),
                    });
                }
            }
        }
        cb_res
    }

    fn PreNewItem(
        &self,
        _dwflags: u32,
        _psidestinationfolder: Ref<'_, IShellItem>,
        _psznewname: &PCWSTR,
    ) -> Result<()> {
        self.cancelled_result()
    }

    fn PostNewItem(
        &self,
        _dwflags: u32,
        _psidestinationfolder: Ref<'_, IShellItem>,
        psznewname: &PCWSTR,
        _psztemplatename: &PCWSTR,
        _dwfileattributes: u32,
        hrnew: HRESULT,
        psinewitem: Ref<'_, IShellItem>,
    ) -> Result<()> {
        if hrnew.is_err() {
            if !is_requested_cancellation_failure(hrnew.0, self.cancelled.load(Ordering::Acquire)) {
                // SAFETY: `psznewname` is a COM-supplied PCWSTR.
                let name = unsafe { psznewname.to_string().unwrap_or_default() };
                self.state.lock().failures.push(BridgeFileOpFailure {
                    path: name,
                    hresult: hrnew.0,
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            }
        } else {
            let mut st = self.state.lock();
            st.completed += 1;
            st.completed_paths.push(ReversiblePath {
                original_path: String::new(),
                resulting_path: item_path(psinewitem.as_ref()),
                shell_item_id: Vec::new(),
            });
        }
        self.cancelled_result()
    }

    fn UpdateProgress(&self, iworktotal: u32, iworksofar: u32) -> Result<()> {
        let (current_item, completed) = {
            let st = self.state.lock();
            (st.current_item.clone(), st.completed)
        };
        let percent = if iworktotal == 0 {
            0
        } else {
            ((100u64 * u64::from(iworksofar)) / u64::from(iworktotal)) as u32
        };
        self.event_poster.post(
            BridgeFileOpEvent {
                kind: BridgeFileOpEventKind::Progress,
                operation: self.operation,
                current_item,
                completed,
                total: iworktotal,
                percent,
                skipped: 0,
                failures: Vec::new(),
                affected_paths: Vec::new(),
                created_paths: Vec::new(),
                clears_cut_clipboard: false,
                cut_clipboard_sequence: 0,
                undo_token: 0,
                destination_directory: String::new(),
                preserve_prior_failures: false,
            },
            None,
        );
        self.cancelled_result()
    }

    fn ResetTimer(&self) -> Result<()> {
        Ok(())
    }

    fn PauseTimer(&self) -> Result<()> {
        Ok(())
    }

    fn ResumeTimer(&self) -> Result<()> {
        Ok(())
    }
}

struct ProgressThrottle {
    last_post: Option<Instant>,
    posted: bool,
    quantified_posted: bool,
}

struct EventPoster {
    event_window: Mutex<BridgeHwnd>,
    throttle: Mutex<ProgressThrottle>,
}

impl EventPoster {
    fn new() -> Self {
        Self {
            event_window: Mutex::new(BridgeHwnd(0)),
            throttle: Mutex::new(ProgressThrottle {
                last_post: None,
                posted: false,
                quantified_posted: false,
            }),
        }
    }

    fn set_hwnd(&self, hwnd: BridgeHwnd) {
        *self.event_window.lock() = hwnd;
    }

    fn hwnd(&self) -> HWND {
        HWND(self.event_window.lock().0 as *mut c_void)
    }

    fn post(&self, event: BridgeFileOpEvent, reversible: Option<ReversibleOperation>) {
        let target = self.hwnd();
        if target.0.is_null() {
            return;
        }
        match event.kind {
            BridgeFileOpEventKind::Started => {
                let mut th = self.throttle.lock();
                th.posted = false;
                th.quantified_posted = false;
            }
            BridgeFileOpEventKind::Progress => {
                let mut th = self.throttle.lock();
                let now = Instant::now();
                let first_quantified = event.total > 0 && !th.quantified_posted;
                if th.posted
                    && !first_quantified
                    && th
                        .last_post
                        .is_some_and(|t| now.duration_since(t) < K_PROGRESS_POST_INTERVAL)
                {
                    return;
                }
                th.last_post = Some(now);
                th.posted = true;
                th.quantified_posted |= event.total > 0;
            }
            _ => {}
        }

        let payload = Box::new(FileOpPostedEvent {
            bridge: event,
            reversible_operation: reversible,
        });
        let raw = Box::into_raw(payload);
        // SAFETY: `raw` ownership transfers to the `target` window handler on success; reclaimed if `PostMessageW` fails.
        if unsafe {
            PostMessageW(
                Some(target),
                K_WM_APP_FILE_OPERATION_EVENT,
                WPARAM(0),
                LPARAM(raw as isize),
            )
            .is_err()
        } {
            // SAFETY: `PostMessageW` failed so we still own `raw`.
            unsafe {
                drop(Box::from_raw(raw));
            }
        }
    }
}

struct QueueState {
    queue: VecDeque<QueuedRequest>,
    executing: bool,
}

/// STA COM file operations controller with Undo/Redo history reconciliation.
pub struct FileOperations {
    poster: Arc<EventPoster>,
    worker_thread_id: Arc<AtomicU32>,
    worker: Mutex<Option<JoinHandle<()>>>,
    pre_mutation_hook: Arc<Mutex<Option<BridgePreMutationHook>>>,
    queue_state: Arc<Mutex<QueueState>>,
    stopping: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
    history: Mutex<UndoRedoReconciler>,
}

impl Default for FileOperations {
    fn default() -> Self {
        Self::new()
    }
}

impl FileOperations {
    #[must_use]
    pub fn new() -> Self {
        Self {
            poster: Arc::new(EventPoster::new()),
            worker_thread_id: Arc::new(AtomicU32::new(0)),
            worker: Mutex::new(None),
            pre_mutation_hook: Arc::new(Mutex::new(None)),
            queue_state: Arc::new(Mutex::new(QueueState {
                queue: VecDeque::new(),
                executing: false,
            })),
            stopping: Arc::new(AtomicBool::new(false)),
            cancel_requested: Arc::new(AtomicBool::new(false)),
            history: Mutex::new(UndoRedoReconciler::new()),
        }
    }

    pub fn record_completed_event(&self, event: &FileOpPostedEvent) {
        let mut hist = self.history.lock();
        if event.bridge.undo_token != 0 {
            let ok = event.bridge.kind == BridgeFileOpEventKind::Completed
                && event.bridge.failures.is_empty();
            let _ = hist.reconcile_terminal(event.bridge.undo_token, ok);
            return;
        }
        if event.bridge.kind == BridgeFileOpEventKind::Completed
            && let Some(op) = &event.reversible_operation
        {
            hist.record_completed_normal(op.clone());
        }
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.history.lock().can_undo()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.history.lock().can_redo()
    }

    pub fn execute_undo(&self) -> bool {
        let Some((token, op)) = self.history.lock().begin_undo() else {
            return false;
        };
        match op.kind {
            ReversibleOperationKind::Rename => {
                if op.paths.len() == 1 {
                    let item = &op.paths[0];
                    let orig_name = leaf_name_of(&item.original_path);
                    self.enqueue(BridgeFileOpRequest {
                        kind: BridgeFileOpKind::Rename,
                        sources: vec![item.resulting_path.clone()],
                        destination: String::new(),
                        new_name: orig_name,
                        recycle: true,
                        record_history: false,
                        clears_cut_clipboard: false,
                        cut_clipboard_sequence: 0,
                        undo_token: token,
                        batch_rename_pairs: Vec::new(),
                    });
                } else {
                    let pairs = op
                        .paths
                        .iter()
                        .map(|p| (p.resulting_path.clone(), leaf_name_of(&p.original_path)))
                        .collect();
                    self.enqueue_batch_rename(pairs, false, token);
                }
                true
            }
            ReversibleOperationKind::Move => {
                let mut req = QueuedRequest::from(BridgeFileOpRequest {
                    kind: BridgeFileOpKind::Move,
                    sources: Vec::new(),
                    destination: String::new(),
                    new_name: String::new(),
                    recycle: true,
                    record_history: false,
                    clears_cut_clipboard: false,
                    cut_clipboard_sequence: 0,
                    undo_token: token,
                    batch_rename_pairs: Vec::new(),
                });
                req.restore_paths = op.paths;
                self.enqueue_internal(req);
                true
            }
            ReversibleOperationKind::RecycleDelete => {
                let mut req = QueuedRequest::from(BridgeFileOpRequest {
                    kind: BridgeFileOpKind::Restore,
                    sources: Vec::new(),
                    destination: String::new(),
                    new_name: String::new(),
                    recycle: true,
                    record_history: false,
                    clears_cut_clipboard: false,
                    cut_clipboard_sequence: 0,
                    undo_token: token,
                    batch_rename_pairs: Vec::new(),
                });
                req.restore_paths = op.paths;
                self.enqueue_internal(req);
                true
            }
        }
    }

    pub fn execute_redo(&self) -> bool {
        let Some((token, op)) = self.history.lock().begin_redo() else {
            return false;
        };
        match op.kind {
            ReversibleOperationKind::Rename => {
                if op.paths.len() == 1 {
                    let item = &op.paths[0];
                    let target_name = leaf_name_of(&item.resulting_path);
                    self.enqueue(BridgeFileOpRequest {
                        kind: BridgeFileOpKind::Rename,
                        sources: vec![item.original_path.clone()],
                        destination: String::new(),
                        new_name: target_name,
                        recycle: true,
                        record_history: false,
                        clears_cut_clipboard: false,
                        cut_clipboard_sequence: 0,
                        undo_token: token,
                        batch_rename_pairs: Vec::new(),
                    });
                } else {
                    let pairs = op
                        .paths
                        .iter()
                        .map(|p| (p.original_path.clone(), leaf_name_of(&p.resulting_path)))
                        .collect();
                    self.enqueue_batch_rename(pairs, false, token);
                }
                true
            }
            ReversibleOperationKind::Move => {
                let mut req = QueuedRequest::from(BridgeFileOpRequest {
                    kind: BridgeFileOpKind::Move,
                    sources: Vec::new(),
                    destination: String::new(),
                    new_name: String::new(),
                    recycle: true,
                    record_history: false,
                    clears_cut_clipboard: false,
                    cut_clipboard_sequence: 0,
                    undo_token: token,
                    batch_rename_pairs: Vec::new(),
                });
                // Swap original/resulting so the batched move pipeline moves `original_path` back to `resulting_path`.
                req.restore_paths = op
                    .paths
                    .into_iter()
                    .map(|p| ReversiblePath {
                        original_path: p.resulting_path,
                        resulting_path: p.original_path,
                        shell_item_id: Vec::new(),
                    })
                    .collect();
                self.enqueue_internal(req);
                true
            }
            ReversibleOperationKind::RecycleDelete => {
                let sources = op
                    .paths
                    .into_iter()
                    .map(|p| p.original_path)
                    .filter(|s| !s.is_empty())
                    .collect();
                self.enqueue(BridgeFileOpRequest {
                    kind: BridgeFileOpKind::Delete,
                    sources,
                    destination: String::new(),
                    new_name: String::new(),
                    recycle: true,
                    record_history: false,
                    clears_cut_clipboard: false,
                    cut_clipboard_sequence: 0,
                    undo_token: token,
                    batch_rename_pairs: Vec::new(),
                });
                true
            }
        }
    }

    pub fn undo_history_snapshot(&self) -> OperationHistory {
        self.history.lock().undo.clone()
    }

    fn enqueue_internal(&self, req: QueuedRequest) {
        let op_kind = req.bridge.kind;
        {
            let mut qs = self.queue_state.lock();
            qs.queue.push_back(req);
        }
        self.poster.post(
            BridgeFileOpEvent {
                kind: BridgeFileOpEventKind::Queued,
                operation: op_kind,
                current_item: String::new(),
                completed: 0,
                total: 0,
                percent: 0,
                skipped: 0,
                failures: Vec::new(),
                affected_paths: Vec::new(),
                created_paths: Vec::new(),
                clears_cut_clipboard: false,
                cut_clipboard_sequence: 0,
                undo_token: 0,
                destination_directory: String::new(),
                preserve_prior_failures: false,
            },
            None,
        );
        let tid = self.worker_thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: Waking the STA worker thread's message loop with our custom request ID.
            unsafe {
                let _ =
                    PostThreadMessageW(tid, K_WM_APP_FILE_OPERATION_REQUEST, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl FileOpsHost for FileOperations {
    fn start(&self, event_window: BridgeHwnd) -> bool {
        if event_window.0 == 0 {
            return false;
        }
        let mut worker_slot = self.worker.lock();
        if worker_slot.is_some() {
            return false;
        }
        self.poster.set_hwnd(event_window);
        self.stopping.store(false, Ordering::Release);
        self.cancel_requested.store(false, Ordering::Release);

        let poster = Arc::clone(&self.poster);
        let worker_tid = Arc::clone(&self.worker_thread_id);
        let hook = Arc::clone(&self.pre_mutation_hook);
        let queue_state = Arc::clone(&self.queue_state);
        let stopping = Arc::clone(&self.stopping);
        let cancel_requested = Arc::clone(&self.cancel_requested);

        let handle = thread::spawn(move || {
            worker_main(
                poster,
                worker_tid,
                hook,
                queue_state,
                stopping,
                cancel_requested,
            );
        });
        *worker_slot = Some(handle);
        true
    }

    fn stop(&self) {
        self.cancel_requested.store(true, Ordering::Release);
        {
            let mut qs = self.queue_state.lock();
            for item in &mut qs.queue {
                item.cancelled_before_start = true;
            }
        }
        self.stopping.store(true, Ordering::Release);

        let hwnd = self.poster.hwnd();
        if !hwnd.0.is_null() {
            drain_owned_messages_on_destroy(hwnd, K_WM_APP_FILE_OPERATION_CONFLICT, |pending| {
                // SAFETY: `pending.lParam` holds a `Box<Arc<FileOperationConflictQuestion>>` posted by worker.
                let question_box = unsafe {
                    Box::from_raw(pending.lParam.0 as *mut Arc<FileOperationConflictQuestion>)
                };
                question_box.answer(ConflictDecision::default());
            });
        }

        let tid = self.worker_thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: Posting `WM_QUIT` to terminate the STA worker message loop cleanly.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }

        let handle = self.worker.lock().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        self.worker_thread_id.store(0, Ordering::Release);
    }

    fn set_pre_mutation_hook(&self, hook: Option<BridgePreMutationHook>) {
        *self.pre_mutation_hook.lock() = hook;
    }

    fn enqueue(&self, request: BridgeFileOpRequest) {
        self.enqueue_internal(QueuedRequest::from(request));
    }

    fn enqueue_batch_rename(
        &self,
        pairs: Vec<(String, String)>,
        record_history: bool,
        undo_token: u64,
    ) {
        let sources = pairs.iter().map(|(s, _)| s.clone()).collect();
        self.enqueue_internal(QueuedRequest::from(BridgeFileOpRequest {
            kind: BridgeFileOpKind::BatchRename,
            sources,
            destination: String::new(),
            new_name: String::new(),
            recycle: true,
            record_history,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token,
            batch_rename_pairs: pairs,
        }));
    }

    fn cancel_current(&self) {
        let mut qs = self.queue_state.lock();
        if !qs.executing && qs.queue.is_empty() {
            return;
        }
        self.cancel_requested.store(true, Ordering::Release);
        for item in &mut qs.queue {
            item.cancelled_before_start = true;
        }
    }

    fn has_outstanding_work(&self) -> bool {
        let qs = self.queue_state.lock();
        qs.executing || !qs.queue.is_empty()
    }
}

impl Drop for FileOperations {
    fn drop(&mut self) {
        self.stop();
    }
}

struct WorkerCtx {
    poster: Arc<EventPoster>,
    pre_mutation_hook: Arc<Mutex<Option<BridgePreMutationHook>>>,
    stopping: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
}

impl WorkerCtx {
    fn invoke_pre_mutation_hook(&self, paths: &[String]) {
        if paths.is_empty()
            || self.cancel_requested.load(Ordering::Acquire)
            || self.stopping.load(Ordering::Acquire)
        {
            return;
        }
        let hook = self.pre_mutation_hook.lock().clone();
        if let Some(h) = hook {
            h(paths);
        }
    }

    fn request_conflict_decision(&self, source: &str, destination: &str) -> ConflictDecision {
        let target = self.poster.hwnd();
        if target.0.is_null() {
            return ConflictDecision::default();
        }
        let question =
            FileOperationConflictQuestion::new(source.to_owned(), destination.to_owned());
        let posted = Box::into_raw(Box::new(Arc::clone(&question)));
        // SAFETY: Posting heap-allocated `Arc` clone to UI HWND; reclaimed on `PostMessageW` failure.
        if unsafe {
            PostMessageW(
                Some(target),
                K_WM_APP_FILE_OPERATION_CONFLICT,
                WPARAM(0),
                LPARAM(posted as isize),
            )
            .is_err()
        } {
            // SAFETY: `PostMessageW` failed so UI never saw `posted`.
            unsafe {
                drop(Box::from_raw(posted));
            }
            return ConflictDecision::default();
        }
        question.wait_for_answer(&self.stopping)
    }
}

fn worker_main(
    poster: Arc<EventPoster>,
    worker_tid: Arc<AtomicU32>,
    pre_mutation_hook: Arc<Mutex<Option<BridgePreMutationHook>>>,
    queue_state: Arc<Mutex<QueueState>>,
    stopping: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
) {
    let co_guard = CoInitGuard::sta();
    if !co_guard.is_valid() {
        let hr = co_guard.hr().0;
        loop {
            let req = queue_state.lock().queue.pop_front();
            let Some(req) = req else {
                break;
            };
            let failures = if req.bridge.sources.is_empty() {
                vec![BridgeFileOpFailure {
                    path: req.bridge.destination.clone(),
                    hresult: hr,
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                }]
            } else {
                req.bridge
                    .sources
                    .iter()
                    .map(|s| BridgeFileOpFailure {
                        path: s.clone(),
                        hresult: hr,
                        cleanup_hresult: S_OK.0,
                        details: String::new(),
                    })
                    .collect()
            };
            poster.post(
                BridgeFileOpEvent {
                    kind: BridgeFileOpEventKind::Completed,
                    operation: req.bridge.kind,
                    current_item: String::new(),
                    completed: 0,
                    total: req.bridge.sources.len() as u32,
                    percent: 0,
                    skipped: 0,
                    failures,
                    affected_paths: Vec::new(),
                    created_paths: Vec::new(),
                    clears_cut_clipboard: false,
                    cut_clipboard_sequence: 0,
                    undo_token: req.bridge.undo_token,
                    destination_directory: String::new(),
                    preserve_prior_failures: false,
                },
                None,
            );
        }
        return;
    }

    // SAFETY: Querying current OS thread ID and creating its Win32 message queue.
    let tid = unsafe { GetCurrentThreadId() };
    worker_tid.store(tid, Ordering::Release);
    // SAFETY: Ensuring the message queue exists before posting initial request wake.
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let _ = PostThreadMessageW(tid, K_WM_APP_FILE_OPERATION_REQUEST, WPARAM(0), LPARAM(0));
    }

    let ctx = WorkerCtx {
        poster: Arc::clone(&poster),
        pre_mutation_hook,
        stopping: Arc::clone(&stopping),
        cancel_requested: Arc::clone(&cancel_requested),
    };

    let mut msg = MSG::default();
    // SAFETY: Running STA message loop on dedicated worker thread.
    while unsafe { GetMessageW(&mut msg, None, 0, 0).as_bool() }
        && !stopping.load(Ordering::Acquire)
    {
        if msg.message != K_WM_APP_FILE_OPERATION_REQUEST {
            continue;
        }
        loop {
            let next_req = {
                let mut qs = queue_state.lock();
                let Some(req) = qs.queue.pop_front() else {
                    cancel_requested.store(false, Ordering::Release);
                    break;
                };
                qs.executing = true;
                req
            };
            execute_request(&ctx, next_req);
            {
                queue_state.lock().executing = false;
            }
            let target = poster.hwnd();
            if !target.0.is_null() {
                // SAFETY: Notifying UI window of idle availability transition.
                unsafe {
                    let _ = PostMessageW(
                        Some(target),
                        K_WM_APP_FILE_OPERATION_AVAILABILITY,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            if !stopping.load(Ordering::Acquire) {
                cancel_requested.store(false, Ordering::Release);
            }
        }
    }
}

fn empty_event(kind: BridgeFileOpEventKind, op: BridgeFileOpKind) -> BridgeFileOpEvent {
    BridgeFileOpEvent {
        kind,
        operation: op,
        current_item: String::new(),
        completed: 0,
        total: 0,
        percent: 0,
        skipped: 0,
        failures: Vec::new(),
        affected_paths: Vec::new(),
        created_paths: Vec::new(),
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        destination_directory: String::new(),
        preserve_prior_failures: false,
    }
}

fn execute_request(ctx: &WorkerCtx, mut req: QueuedRequest) {
    if req.cancelled_before_start {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = req.bridge.sources.len().max(1) as u32;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster.post(ev, None);
        return;
    }

    let mut rejected_sources: Vec<BridgeFileOpFailure> = Vec::new();
    let mut restore_plan: Vec<RestorePlanItem> = Vec::new();
    let mut skipped: u32 = 0;
    let mut same_folder_move_noops: u32 = 0;

    if matches!(
        req.bridge.kind,
        BridgeFileOpKind::Copy | BridgeFileOpKind::Move
    ) && req.restore_paths.is_empty()
    {
        let mut valid_sources = Vec::new();
        for src in &req.bridge.sources {
            if is_folder_into_self_or_descendant(src, &req.bridge.destination) {
                rejected_sources.push(BridgeFileOpFailure {
                    path: src.clone(),
                    hresult: hresult_from_win32(ERROR_INVALID_PARAMETER.0),
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            } else if is_same_folder_transfer(src, &req.bridge.destination) {
                if req.bridge.kind == BridgeFileOpKind::Move {
                    same_folder_move_noops += 1;
                } else {
                    valid_sources.push(src.clone());
                }
            } else {
                valid_sources.push(src.clone());
            }
        }
        if valid_sources.is_empty() {
            let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
            ev.total = (rejected_sources.len() + same_folder_move_noops as usize).max(1) as u32;
            ev.percent = if rejected_sources.is_empty() { 100 } else { 0 };
            ev.failures = rejected_sources;
            ev.skipped = same_folder_move_noops;
            ev.undo_token = req.bridge.undo_token;
            ctx.poster.post(ev, None);
            return;
        }
        req.bridge.sources = valid_sources;
    }

    let is_batched_move_undo =
        req.bridge.kind == BridgeFileOpKind::Move && !req.restore_paths.is_empty();

    if is_batched_move_undo {
        let resolve_move_undo_src = |orig: &str| -> String {
            for rp in &req.restore_paths {
                if windows_path_equal(&rp.original_path, orig) && !rp.resulting_path.is_empty() {
                    return rp.resulting_path.clone();
                }
            }
            orig.to_owned()
        };
        let Some(plan) = build_restore_plan(&req.restore_paths, path_exists_win32, |src, dst| {
            ctx.request_conflict_decision(&resolve_move_undo_src(src), dst)
        }) else {
            let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
            ev.total = req.restore_paths.len().max(1) as u32;
            ev.undo_token = req.bridge.undo_token;
            ctx.poster.post(ev, None);
            return;
        };
        skipped = (req.restore_paths.len() - plan.len()) as u32;
        req.bridge.sources = plan
            .iter()
            .map(|p| req.restore_paths[p.restore_index].resulting_path.clone())
            .collect();
        restore_plan = plan;
        if restore_plan.is_empty() {
            let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
            ev.total = req.restore_paths.len() as u32;
            ev.percent = 100;
            ev.skipped = skipped;
            ev.undo_token = req.bridge.undo_token;
            ctx.poster.post(ev, None);
            return;
        }
    } else if matches!(
        req.bridge.kind,
        BridgeFileOpKind::Copy | BridgeFileOpKind::Move
    ) {
        let planned_src_count = req.bridge.sources.len();
        let dest_dir = req.bridge.destination.clone();
        let op_kind = req.bridge.kind;
        let Some(plan) = build_transfer_plan(
            &req.bridge.sources,
            &dest_dir,
            path_exists_win32,
            |src, dst| {
                if op_kind == BridgeFileOpKind::Copy && is_same_folder_transfer(src, &dest_dir) {
                    ConflictDecision {
                        choice: ConflictChoice::KeepBoth,
                        apply_to_all_remaining: false,
                    }
                } else {
                    ctx.request_conflict_decision(src, dst)
                }
            },
        ) else {
            let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
            ev.total = planned_src_count.max(1) as u32;
            ctx.poster.post(ev, None);
            return;
        };
        req.bridge.sources = plan.iter().map(|i| i.source.clone()).collect();
        req.transfer_plan = plan;
        skipped = (planned_src_count - req.bridge.sources.len()) as u32 + same_folder_move_noops;
        if req.bridge.sources.is_empty() {
            let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
            ev.total = (planned_src_count + same_folder_move_noops as usize) as u32;
            ev.percent = 100;
            ev.skipped = skipped;
            ctx.poster.post(ev, None);
            return;
        }
    } else if req.bridge.kind == BridgeFileOpKind::Restore {
        let resolve_restore_src = |orig: &str| -> String {
            for rp in &req.restore_paths {
                if windows_path_equal(&rp.original_path, orig) {
                    if !rp.shell_item_id.is_empty() {
                        let recycled = get_path_from_idlist_bytes(&rp.shell_item_id);
                        if !recycled.is_empty() {
                            return recycled;
                        }
                    }
                    if !rp.resulting_path.is_empty() {
                        return rp.resulting_path.clone();
                    }
                    break;
                }
            }
            orig.to_owned()
        };
        let Some(plan) = build_restore_plan(&req.restore_paths, path_exists_win32, |src, dst| {
            ctx.request_conflict_decision(&resolve_restore_src(src), dst)
        }) else {
            let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
            ev.total = req.restore_paths.len().max(1) as u32;
            ev.undo_token = req.bridge.undo_token;
            ctx.poster.post(ev, None);
            return;
        };
        skipped = (req.restore_paths.len() - plan.len()) as u32;
        req.bridge.sources = plan
            .iter()
            .map(|p| req.restore_paths[p.restore_index].original_path.clone())
            .collect();
        restore_plan = plan;
        if restore_plan.is_empty() {
            let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
            ev.total = req.restore_paths.len() as u32;
            ev.percent = 100;
            ev.skipped = skipped;
            ev.undo_token = req.bridge.undo_token;
            ctx.poster.post(ev, None);
            return;
        }
    } else if req.bridge.kind == BridgeFileOpKind::Link {
        req.transfer_plan = build_link_plan(
            &req.bridge.sources,
            &req.bridge.destination,
            path_exists_win32,
        );
    }

    let started_total = if req.bridge.kind == BridgeFileOpKind::BatchRename {
        req.bridge
            .sources
            .len()
            .max(req.bridge.batch_rename_pairs.len()) as u32
    } else {
        req.bridge.sources.len() as u32
    };
    let mut start_ev = empty_event(BridgeFileOpEventKind::Started, req.bridge.kind);
    start_ev.total = started_total;
    ctx.poster.post(start_ev, None);

    match req.bridge.kind {
        BridgeFileOpKind::BatchRename => execute_batch_rename(ctx, &req),
        BridgeFileOpKind::Rename => execute_single_rename(ctx, &req),
        BridgeFileOpKind::CreateFile | BridgeFileOpKind::CreateFolder => {
            execute_create_item(ctx, &req)
        }
        BridgeFileOpKind::Link => execute_link(ctx, &req),
        BridgeFileOpKind::Copy
        | BridgeFileOpKind::Move
        | BridgeFileOpKind::Delete
        | BridgeFileOpKind::Restore => execute_shell_file_op(
            ctx,
            &req,
            &restore_plan,
            is_batched_move_undo,
            skipped,
            rejected_sources,
        ),
    }
}

fn execute_batch_rename(ctx: &WorkerCtx, req: &QueuedRequest) {
    let pairs: Vec<(String, String)> = if !req.bridge.batch_rename_pairs.is_empty() {
        req.bridge.batch_rename_pairs.clone()
    } else if req.bridge.sources.len() == req.transfer_plan.len() {
        req.bridge
            .sources
            .iter()
            .zip(req.transfer_plan.iter())
            .map(|(s, t)| (s.clone(), t.destination_name.clone()))
            .collect()
    } else {
        Vec::new()
    };

    let total = pairs.len().max(1) as u32;
    if pairs.is_empty() {
        let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
        ev.percent = 100;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster.post(ev, None);
        return;
    }

    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = total;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster.post(ev, None);
        return;
    }

    {
        let mut pre_paths = Vec::with_capacity(pairs.len() * 2);
        for (src, new_name) in &pairs {
            if src.is_empty() || is_valid_file_name(new_name).is_err() {
                continue;
            }
            let target = join_win32_path(&parent_dir_trimmed(src), new_name);
            if src == &target {
                continue;
            }
            pre_paths.push(src.clone());
            pre_paths.push(target);
        }
        ctx.invoke_pre_mutation_hook(&pre_paths);
        if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
            let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
            ev.total = total;
            ev.undo_token = req.bridge.undo_token;
            ctx.poster.post(ev, None);
            return;
        }
    }

    struct StagedRename {
        source: String,
        staging: String,
        target: String,
        staged: bool,
        committed: bool,
    }

    let mut items: Vec<StagedRename> = Vec::with_capacity(pairs.len());
    let mut failures: Vec<BridgeFileOpFailure> = Vec::new();
    let mut extra_locked_paths: Vec<String> = Vec::new();
    let mut staging_seq: u64 = 0;
    // SAFETY: Querying process ID for `.ff_batch_<pid>_<seq>.tmp`.
    let pid = unsafe { GetCurrentProcessId() };

    // Phase 1: Stage each valid source to `.ff_batch_<pid>_<seq>.tmp`.
    for (src, new_name) in &pairs {
        if ctx.cancel_requested.load(Ordering::Acquire) {
            break;
        }
        if src.is_empty() || is_valid_file_name(new_name).is_err() {
            failures.push(BridgeFileOpFailure {
                path: if new_name.is_empty() {
                    src.clone()
                } else {
                    new_name.clone()
                },
                hresult: hresult_from_win32(ERROR_INVALID_NAME.0),
                cleanup_hresult: S_OK.0,
                details: String::new(),
            });
            continue;
        }
        let parent_dir = parent_dir_trimmed(src);
        let target = join_win32_path(&parent_dir, new_name);
        if src == &target {
            continue;
        }

        let mut item = StagedRename {
            source: src.clone(),
            staging: String::new(),
            target,
            staged: false,
            committed: false,
        };
        let mut phase1_hr = E_FAIL.0;
        for _ in 0..64 {
            staging_seq += 1;
            let temp_name = format!(".ff_batch_{pid}_{staging_seq}.tmp");
            let candidate = join_win32_path(&parent_dir, &temp_name);
            phase1_hr = rename_without_replacement(src, &candidate);
            if phase1_hr >= 0 {
                item.staging = candidate;
                item.staged = true;
                break;
            }
            if phase1_hr != hresult_from_win32(ERROR_ALREADY_EXISTS.0)
                && phase1_hr != hresult_from_win32(ERROR_FILE_EXISTS.0)
            {
                break;
            }
        }
        if !item.staged {
            failures.push(BridgeFileOpFailure {
                path: src.clone(),
                hresult: phase1_hr,
                cleanup_hresult: S_OK.0,
                details: String::new(),
            });
            continue;
        }
        items.push(item);
    }

    if ctx.cancel_requested.load(Ordering::Acquire) {
        for item in items.iter().rev() {
            if item.staged && !item.committed {
                let _ = rename_without_replacement(&item.staging, &item.source);
            }
        }
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = total;
        ev.failures = failures;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster.post(ev, None);
        return;
    }

    // Phase 2: Move each staged item to its final target.
    let mut aborted_phase2 = false;
    for (i, item) in items.iter_mut().enumerate() {
        if ctx.cancel_requested.load(Ordering::Acquire) {
            aborted_phase2 = true;
            break;
        }
        let phase2_hr = rename_without_replacement(&item.staging, &item.target);
        if phase2_hr >= 0 {
            item.committed = true;
            let mut prog = empty_event(BridgeFileOpEventKind::Progress, req.bridge.kind);
            prog.current_item = item.target.clone();
            prog.completed = (i + 1) as u32;
            prog.total = total;
            prog.percent = ((100u64 * (i as u64 + 1)) / u64::from(total)) as u32;
            ctx.poster.post(prog, None);
        } else {
            failures.push(BridgeFileOpFailure {
                path: item.target.clone(),
                hresult: phase2_hr,
                cleanup_hresult: S_OK.0,
                details: String::new(),
            });
            if is_lock_sharing_error_code(phase2_hr) {
                extra_locked_paths.push(item.staging.clone());
                extra_locked_paths.push(item.source.clone());
            }
            aborted_phase2 = true;
            break;
        }
    }

    if aborted_phase2 {
        let mut blocked = Vec::new();
        for (i, item) in items.iter_mut().enumerate() {
            if item.staged && !item.committed {
                let rb_hr = rename_without_replacement(&item.staging, &item.source);
                if rb_hr >= 0 {
                    item.staged = false;
                } else {
                    blocked.push(i);
                }
            }
        }
        if !blocked.is_empty() {
            for item in items.iter_mut().rev() {
                if item.committed && rename_without_replacement(&item.target, &item.staging) >= 0 {
                    item.committed = false;
                }
            }
            for &idx in &blocked {
                let retry_hr = rename_without_replacement(&items[idx].staging, &items[idx].source);
                if retry_hr >= 0 {
                    items[idx].staged = false;
                } else {
                    failures.push(BridgeFileOpFailure {
                        path: items[idx].source.clone(),
                        hresult: retry_hr,
                        cleanup_hresult: S_OK.0,
                        details: String::new(),
                    });
                }
            }
            for item in items.iter_mut().rev() {
                if item.staged && !item.committed {
                    let restore_hr = rename_without_replacement(&item.staging, &item.source);
                    if restore_hr >= 0 {
                        item.staged = false;
                    } else {
                        failures.push(BridgeFileOpFailure {
                            path: item.source.clone(),
                            hresult: restore_hr,
                            cleanup_hresult: S_OK.0,
                            details: String::new(),
                        });
                    }
                }
            }
        }
    }

    let mut committed_paths = Vec::new();
    let mut affected = Vec::new();
    for item in &items {
        if item.committed {
            committed_paths.push(ReversiblePath {
                original_path: item.source.clone(),
                resulting_path: item.target.clone(),
                shell_item_id: Vec::new(),
            });
            affected.push(item.source.clone());
            affected.push(item.target.clone());
        }
    }
    populate_lock_attribution(&mut failures, &extra_locked_paths);
    let completed = committed_paths.len() as u32;
    let cancelled = ctx.cancel_requested.load(Ordering::Acquire);
    let percent = if !cancelled && failures.is_empty() && completed == total {
        100
    } else {
        ((100u64 * u64::from(completed)) / u64::from(total)) as u32
    };
    let mut ev = empty_event(
        if cancelled {
            BridgeFileOpEventKind::Cancelled
        } else {
            BridgeFileOpEventKind::Completed
        },
        req.bridge.kind,
    );
    ev.completed = completed;
    ev.total = total;
    ev.percent = percent;
    ev.failures = failures;
    ev.affected_paths = affected;
    ev.undo_token = req.bridge.undo_token;
    let reversible = if req.bridge.record_history && !committed_paths.is_empty() {
        Some(ReversibleOperation {
            kind: ReversibleOperationKind::Rename,
            paths: committed_paths,
        })
    } else {
        None
    };
    ctx.poster.post(ev, reversible);
}

fn execute_single_rename(ctx: &WorkerCtx, req: &QueuedRequest) {
    if req.bridge.sources.len() != 1 || is_valid_file_name(&req.bridge.new_name).is_err() {
        let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
        ev.total = 1;
        ev.failures.push(BridgeFileOpFailure {
            path: req.bridge.new_name.clone(),
            hresult: hresult_from_win32(ERROR_INVALID_NAME.0),
            cleanup_hresult: S_OK.0,
            details: String::new(),
        });
        ev.undo_token = req.bridge.undo_token;
        ctx.poster.post(ev, None);
        return;
    }

    let src = &req.bridge.sources[0];
    let sibling = format!("{}{}", parent_path_with_sep(src), req.bridge.new_name);
    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = 1;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster.post(ev, None);
        return;
    }
    ctx.invoke_pre_mutation_hook(&[src.clone(), sibling.clone()]);
    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = 1;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster.post(ev, None);
        return;
    }

    let hr = rename_without_replacement(src, &sibling);
    let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
    ev.total = 1;
    ev.undo_token = req.bridge.undo_token;
    let reversible = if hr < 0 {
        ev.failures.push(BridgeFileOpFailure {
            path: sibling,
            hresult: hr,
            cleanup_hresult: S_OK.0,
            details: String::new(),
        });
        populate_lock_attribution(&mut ev.failures, std::slice::from_ref(src));
        None
    } else {
        ev.completed = 1;
        ev.percent = 100;
        ev.affected_paths = vec![src.clone(), sibling.clone()];
        if req.bridge.record_history {
            Some(ReversibleOperation {
                kind: ReversibleOperationKind::Rename,
                paths: vec![ReversiblePath {
                    original_path: src.clone(),
                    resulting_path: sibling,
                    shell_item_id: Vec::new(),
                }],
            })
        } else {
            None
        }
    };
    ctx.poster.post(ev, reversible);
}

fn execute_create_item(ctx: &WorkerCtx, req: &QueuedRequest) {
    if req.bridge.destination.is_empty() || is_valid_file_name(&req.bridge.new_name).is_err() {
        let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
        ev.total = 1;
        ev.failures.push(BridgeFileOpFailure {
            path: req.bridge.new_name.clone(),
            hresult: hresult_from_win32(ERROR_INVALID_NAME.0),
            cleanup_hresult: S_OK.0,
            details: String::new(),
        });
        ctx.poster.post(ev, None);
        return;
    }
    if ctx.cancel_requested.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = 1;
        ctx.poster.post(ev, None);
        return;
    }

    let output = join_win32_path(&req.bridge.destination, &req.bridge.new_name);
    let (err, cleanup) = if req.bridge.kind == BridgeFileOpKind::CreateFolder {
        let ext_w = extended_length_path_wide(&output);
        // SAFETY: Creating new directory via Win32 `CreateDirectoryW`.
        if unsafe { CreateDirectoryW(PCWSTR(ext_w.as_ptr()), None).is_ok() } {
            (S_OK.0, S_OK.0)
        } else {
            // SAFETY: Capturing immediate Win32 error.
            (hresult_from_win32(unsafe { GetLastError().0 }), S_OK.0)
        }
    } else {
        // SAFETY: Creating an empty in-memory `IStream` and writing via `CREATE_NEW` (`NewFileWriter`).
        match unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) } {
            Ok(stream) => {
                let wr = write_new_file_stream(&output, Some(&stream));
                (wr.error, wr.cleanup_error)
            }
            Err(e) => (e.code().0, S_OK.0),
        }
    };

    let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
    ev.total = 1;
    if err < 0 {
        ev.failures.push(BridgeFileOpFailure {
            path: output,
            hresult: err,
            cleanup_hresult: cleanup,
            details: String::new(),
        });
    } else {
        ev.completed = 1;
        ev.percent = 100;
        ev.affected_paths = vec![req.bridge.destination.clone(), output.clone()];
        ev.created_paths = vec![output];
        ev.destination_directory = req.bridge.destination.clone();
    }
    ctx.poster.post(ev, None);
}

fn execute_link(ctx: &WorkerCtx, req: &QueuedRequest) {
    let mut failures = Vec::new();
    let mut completed = 0u32;
    let mut affected = Vec::new();
    let total = req.bridge.sources.len() as u32;

    for (index, src) in req.bridge.sources.iter().enumerate() {
        if ctx.cancel_requested.load(Ordering::Acquire) {
            break;
        }
        let Some(plan_item) = req.transfer_plan.get(index) else {
            failures.push(BridgeFileOpFailure {
                path: src.clone(),
                hresult: hresult_from_win32(ERROR_FILENAME_EXCED_RANGE.0),
                cleanup_hresult: S_OK.0,
                details: String::new(),
            });
            continue;
        };
        if plan_item.destination_name.is_empty() {
            failures.push(BridgeFileOpFailure {
                path: src.clone(),
                hresult: hresult_from_win32(ERROR_FILENAME_EXCED_RANGE.0),
                cleanup_hresult: S_OK.0,
                details: String::new(),
            });
            continue;
        }
        let output = join_win32_path(&req.bridge.destination, &plan_item.destination_name);
        let src_w = to_wide_null(src);
        let write_res = (|| -> std::result::Result<(), (i32, i32)> {
            // SAFETY: Creating `CLSID_ShellLink`, configuring target path, saving to memory stream, and writing via `CREATE_NEW`.
            unsafe {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| (e.code().0, S_OK.0))?;
                link.SetPath(PCWSTR(src_w.as_ptr()))
                    .map_err(|e| (e.code().0, S_OK.0))?;
                let persist: IPersistStream = link.cast().map_err(|e| (e.code().0, S_OK.0))?;
                let stream: IStream = CreateStreamOnHGlobal(HGLOBAL::default(), true)
                    .map_err(|e| (e.code().0, S_OK.0))?;
                persist
                    .Save(&stream, true)
                    .map_err(|e| (e.code().0, S_OK.0))?;
                let wr = write_new_file_stream(&output, Some(&stream));
                if wr.error < 0 {
                    return Err((wr.error, wr.cleanup_error));
                }
                Ok(())
            }
        })();

        match write_res {
            Ok(()) => {
                completed += 1;
                affected.push(output);
            }
            Err((err, cleanup)) => {
                failures.push(BridgeFileOpFailure {
                    path: output,
                    hresult: err,
                    cleanup_hresult: cleanup,
                    details: String::new(),
                });
            }
        }
        let mut prog = empty_event(BridgeFileOpEventKind::Progress, req.bridge.kind);
        prog.current_item = src.clone();
        prog.completed = completed;
        prog.total = total;
        prog.percent = if total == 0 {
            0
        } else {
            ((100u64 * (index as u64 + 1)) / u64::from(total)) as u32
        };
        ctx.poster.post(prog, None);
    }

    let cancelled = ctx.cancel_requested.load(Ordering::Acquire);
    let mut ev = empty_event(
        if cancelled {
            BridgeFileOpEventKind::Cancelled
        } else {
            BridgeFileOpEventKind::Completed
        },
        req.bridge.kind,
    );
    ev.completed = completed;
    ev.total = total;
    ev.percent = if total == 0 {
        0
    } else {
        ((100u64 * u64::from(completed)) / u64::from(total)) as u32
    };
    ev.failures = failures;
    ev.affected_paths = affected;
    ctx.poster.post(ev, None);
}

fn execute_shell_file_op(
    ctx: &WorkerCtx,
    req: &QueuedRequest,
    restore_plan: &[RestorePlanItem],
    is_batched_move_undo: bool,
    skipped: u32,
    rejected_sources: Vec<BridgeFileOpFailure>,
) {
    let transfer = matches!(
        req.bridge.kind,
        BridgeFileOpKind::Copy | BridgeFileOpKind::Move | BridgeFileOpKind::Restore
    );
    let has_replacement = req.transfer_plan.iter().any(|i| i.replaces_existing)
        || restore_plan.iter().any(|i| i.replaces_existing);

    let base_flags = FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOERRORUI;
    let mut op_flags = base_flags;
    if transfer {
        op_flags |= FOF_RENAMEONCOLLISION;
    }
    if req.bridge.kind == BridgeFileOpKind::Delete && req.bridge.recycle {
        op_flags |= FOF_ALLOWUNDO | FOF_WANTNUKEWARNING | FOFX_RECYCLEONDELETE | FOFX_ADDUNDORECORD;
    }

    // SAFETY: Creating `CLSID_FileOperation` on the STA COM thread.
    let operation_res: Result<IFileOperation> =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) };
    let Ok(operation) = operation_res else {
        let err = operation_res.err().map_or(E_FAIL.0, |e| e.code().0);
        post_setup_failure(ctx, req, skipped, err);
        return;
    };
    // SAFETY: Setting Shell operation flags.
    if let Err(e) = unsafe { operation.SetOperationFlags(op_flags) } {
        post_setup_failure(ctx, req, skipped, e.code().0);
        return;
    }

    let replacement_operation = if transfer && has_replacement {
        // SAFETY: Creating second `IFileOperation` for approved replacements only.
        let Ok(rep_op): Result<IFileOperation> =
            (unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) })
        else {
            post_setup_failure(ctx, req, skipped, E_FAIL.0);
            return;
        };
        // SAFETY: Setting non-colliding replacement flags.
        if let Err(e) = unsafe { rep_op.SetOperationFlags(base_flags) } {
            post_setup_failure(ctx, req, skipped, e.code().0);
            return;
        }
        Some(rep_op)
    } else {
        None
    };

    let sink_impl = ProgressSink::new(
        Arc::clone(&ctx.poster),
        req.bridge.kind,
        Arc::clone(&ctx.cancel_requested),
        req.bridge.recycle,
    );
    let sink_com: IFileOperationProgressSink = sink_impl.into();
    // SAFETY: `sink_com` was created from `ProgressSink`; retrieving typed impl reference.
    let sink_ref = unsafe { windows_core::AsImpl::<ProgressSink>::as_impl(&sink_com) };

    // SAFETY: Advising progress sink on primary and optional replacement `IFileOperation`.
    let cookie = match unsafe { operation.Advise(&sink_com) } {
        Ok(c) => c,
        Err(e) => {
            post_setup_failure(ctx, req, skipped, e.code().0);
            return;
        }
    };
    let mut replacement_cookie = 0u32;
    let mut submit_hr = S_OK.0;
    if let Some(rep_op) = replacement_operation.as_ref() {
        // SAFETY: Advising progress sink on `replacement_operation`.
        match unsafe { rep_op.Advise(&sink_com) } {
            Ok(c) => replacement_cookie = c,
            Err(e) => submit_hr = e.code().0,
        }
    }

    let mut ordinary_submitted = false;
    let mut ordinary_submitted_count = 0usize;
    let mut replacement_submitted = false;
    let mut replacement_targets: Vec<ReplacementTarget> = Vec::new();
    let mut submission_failures: Vec<BridgeFileOpFailure> = Vec::new();

    let destination = if is_batched_move_undo {
        None
    } else {
        make_shell_item(&req.bridge.destination)
    };

    struct LongPathFallbackItem {
        source_path: String,
        destination_path: String,
        replace_existing: bool,
    }
    let mut long_path_fallbacks: Vec<LongPathFallbackItem> = Vec::new();
    let long_dest_fallback = !is_batched_move_undo
        && destination.is_none()
        && matches!(
            req.bridge.kind,
            BridgeFileOpKind::Copy | BridgeFileOpKind::Move
        )
        && is_long_win32_path(&req.bridge.destination)
        && path_exists_win32(&req.bridge.destination);

    if submit_hr >= 0
        && !is_batched_move_undo
        && destination.is_none()
        && !long_dest_fallback
        && matches!(
            req.bridge.kind,
            BridgeFileOpKind::Copy | BridgeFileOpKind::Move
        )
    {
        submit_hr = hresult_from_win32(ERROR_INVALID_NAME.0);
        if req.bridge.sources.is_empty() {
            submission_failures.push(BridgeFileOpFailure {
                path: req.bridge.destination.clone(),
                hresult: submit_hr,
                cleanup_hresult: S_OK.0,
                details: String::new(),
            });
        } else {
            for src in &req.bridge.sources {
                submission_failures.push(BridgeFileOpFailure {
                    path: src.clone(),
                    hresult: submit_hr,
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            }
        }
    }

    if submit_hr >= 0 && is_batched_move_undo {
        for planned in restore_plan {
            let restore = &req.restore_paths[planned.restore_index];
            let source = make_shell_item(&restore.resulting_path);
            let orig_name = leaf_name_of(&restore.original_path);
            let restore_folder_path = parent_dir_trimmed(&restore.original_path);
            let restore_folder = make_shell_item(&restore_folder_path);
            let (Some(src_item), Some(dst_item)) = (source, restore_folder) else {
                submission_failures.push(BridgeFileOpFailure {
                    path: restore.resulting_path.clone(),
                    hresult: hresult_from_win32(ERROR_FILE_NOT_FOUND.0),
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
                continue;
            };
            let name = if planned.destination_name.is_empty() {
                &orig_name
            } else {
                &planned.destination_name
            };
            sink_ref.register_root(&src_item);
            let target_op = if planned.replaces_existing {
                replacement_operation.as_ref().unwrap_or(&operation)
            } else {
                &operation
            };
            let name_w = to_wide_null(name);
            // SAFETY: Enqueuing `MoveItem` into `IFileOperation`.
            let item_res =
                unsafe { target_op.MoveItem(&src_item, &dst_item, PCWSTR(name_w.as_ptr()), None) };
            if let Err(e) = item_res {
                submission_failures.push(BridgeFileOpFailure {
                    path: restore.resulting_path.clone(),
                    hresult: e.code().0,
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            } else if planned.replaces_existing {
                replacement_submitted = true;
                replacement_targets.push(ReplacementTarget {
                    source: restore.resulting_path.clone(),
                    destination: join_win32_path(&restore_folder_path, name),
                });
            } else {
                ordinary_submitted = true;
                ordinary_submitted_count += 1;
            }
        }
    } else if submit_hr >= 0
        && matches!(
            req.bridge.kind,
            BridgeFileOpKind::Copy | BridgeFileOpKind::Move | BridgeFileOpKind::Delete
        )
    {
        for (source_idx, source_path) in req.bridge.sources.iter().enumerate() {
            let dest_name = req
                .transfer_plan
                .get(source_idx)
                .filter(|p| !p.destination_name.is_empty())
                .map(|p| p.destination_name.as_str());
            let replace = transfer
                && req
                    .transfer_plan
                    .get(source_idx)
                    .is_some_and(|p| p.replaces_existing);

            let source_item = if req.bridge.kind != BridgeFileOpKind::Delete && long_dest_fallback {
                None
            } else {
                make_shell_item(source_path)
            };

            let Some(src_item) = source_item else {
                let eligible_long = (matches!(
                    req.bridge.kind,
                    BridgeFileOpKind::Copy | BridgeFileOpKind::Move
                ) || (req.bridge.kind == BridgeFileOpKind::Delete
                    && !req.bridge.recycle))
                    && (long_dest_fallback
                        || is_long_win32_path(source_path)
                        || is_long_win32_path(&req.bridge.destination));
                if eligible_long {
                    let leaf = dest_name
                        .map(str::to_owned)
                        .unwrap_or_else(|| leaf_name_of(source_path));
                    let target_path = if req.bridge.kind == BridgeFileOpKind::Delete {
                        String::new()
                    } else {
                        join_win32_path(
                            &strip_extended_length_prefix(&req.bridge.destination),
                            &leaf,
                        )
                    };
                    long_path_fallbacks.push(LongPathFallbackItem {
                        source_path: source_path.clone(),
                        destination_path: target_path,
                        replace_existing: replace,
                    });
                    continue;
                }
                submission_failures.push(BridgeFileOpFailure {
                    path: source_path.clone(),
                    hresult: hresult_from_win32(ERROR_FILE_NOT_FOUND.0),
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
                continue;
            };

            sink_ref.register_root(&src_item);
            let target_op = if replace {
                replacement_operation.as_ref().unwrap_or(&operation)
            } else {
                &operation
            };
            let dest_name_w = dest_name.map(to_wide_null);
            let dest_name_ptr = dest_name_w
                .as_ref()
                .map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
            // SAFETY: Enqueuing Copy/Move/Delete item on `IFileOperation`.
            let item_res = unsafe {
                match req.bridge.kind {
                    BridgeFileOpKind::Copy => {
                        let dst_ref = destination.as_ref().expect("destination checked");
                        target_op.CopyItem(&src_item, dst_ref, dest_name_ptr, None)
                    }
                    BridgeFileOpKind::Move => {
                        let dst_ref = destination.as_ref().expect("destination checked");
                        target_op.MoveItem(&src_item, dst_ref, dest_name_ptr, None)
                    }
                    BridgeFileOpKind::Delete => operation.DeleteItem(&src_item, None),
                    _ => Ok(()),
                }
            };
            match item_res {
                Ok(()) => {
                    if replace {
                        replacement_submitted = true;
                        let name = dest_name
                            .map(str::to_owned)
                            .unwrap_or_else(|| leaf_name_of(source_path));
                        replacement_targets.push(ReplacementTarget {
                            source: source_path.clone(),
                            destination: join_win32_path(&req.bridge.destination, &name),
                        });
                    } else {
                        ordinary_submitted = true;
                        ordinary_submitted_count += 1;
                    }
                }
                Err(e) => submission_failures.push(BridgeFileOpFailure {
                    path: source_path.clone(),
                    hresult: e.code().0,
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                }),
            }
        }
    } else if submit_hr >= 0 && req.bridge.kind == BridgeFileOpKind::Restore {
        for planned in restore_plan {
            let restore = &req.restore_paths[planned.restore_index];
            let recycled = make_shell_item_from_idlist(&restore.shell_item_id);
            let orig_name = leaf_name_of(&restore.original_path);
            let restore_folder_path = parent_dir_trimmed(&restore.original_path);
            let restore_folder = make_shell_item(&restore_folder_path);
            let (Some(rec_item), Some(dst_item)) = (recycled, restore_folder) else {
                submission_failures.push(BridgeFileOpFailure {
                    path: restore.original_path.clone(),
                    hresult: hresult_from_win32(ERROR_FILE_NOT_FOUND.0),
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
                continue;
            };
            let name = if planned.destination_name.is_empty() {
                &orig_name
            } else {
                &planned.destination_name
            };
            sink_ref.register_root(&rec_item);
            let target_op = if planned.replaces_existing {
                replacement_operation.as_ref().unwrap_or(&operation)
            } else {
                &operation
            };
            let name_w = to_wide_null(name);
            // SAFETY: Enqueuing `MoveItem` from Recycle Bin back to original folder.
            let item_res =
                unsafe { target_op.MoveItem(&rec_item, &dst_item, PCWSTR(name_w.as_ptr()), None) };
            if let Err(e) = item_res {
                submission_failures.push(BridgeFileOpFailure {
                    path: restore.original_path.clone(),
                    hresult: e.code().0,
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            } else if planned.replaces_existing {
                replacement_submitted = true;
                replacement_targets.push(ReplacementTarget {
                    source: restore.original_path.clone(),
                    destination: join_win32_path(&restore_folder_path, name),
                });
            } else {
                ordinary_submitted = true;
                ordinary_submitted_count += 1;
            }
        }
    }

    if submit_hr >= 0
        && !ctx.cancel_requested.load(Ordering::Acquire)
        && !ctx.stopping.load(Ordering::Acquire)
        && (ordinary_submitted || replacement_submitted || !long_path_fallbacks.is_empty())
        && matches!(
            req.bridge.kind,
            BridgeFileOpKind::Move | BridgeFileOpKind::Delete
        )
    {
        let mut pre_release = req.bridge.sources.clone();
        if req.bridge.kind == BridgeFileOpKind::Move {
            for t in &replacement_targets {
                if !t.destination.is_empty() {
                    pre_release.push(t.destination.clone());
                }
            }
            for item in &long_path_fallbacks {
                if item.replace_existing && !item.destination_path.is_empty() {
                    pre_release.push(item.destination_path.clone());
                }
            }
        }
        ctx.invoke_pre_mutation_hook(&pre_release);
        if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
            submit_hr = hresult_from_win32(ERROR_CANCELLED.0);
        }
    }

    let mut operations_aborted = BOOL::from(false);
    if submit_hr >= 0 && ordinary_submitted {
        // SAFETY: Executing ordinary phase of `IFileOperation`.
        if let Err(e) = unsafe { operation.PerformOperations() } {
            submit_hr = e.code().0;
        }
        // SAFETY: Checking whether Shell aborted operations.
        if let Ok(aborted) = unsafe { operation.GetAnyOperationsAborted() } {
            operations_aborted = aborted;
        }
    }

    let mut fallback_completed_count = 0u32;
    let mut fallback_completed_paths = Vec::new();
    if submit_hr >= 0
        && !operations_aborted.as_bool()
        && !ctx.cancel_requested.load(Ordering::Acquire)
        && !long_path_fallbacks.is_empty()
    {
        let total_items = req.bridge.sources.len().max(1) as u32;
        for item in &long_path_fallbacks {
            if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire)
            {
                operations_aborted = BOOL::from(true);
                break;
            }
            let cur_done = sink_ref.state.lock().completed + fallback_completed_count;
            let mut prog = empty_event(BridgeFileOpEventKind::Progress, req.bridge.kind);
            prog.current_item = item.source_path.clone();
            prog.completed = cur_done;
            prog.total = total_items;
            prog.percent = ((100u64 * u64::from(cur_done)) / u64::from(total_items)) as u32;
            ctx.poster.post(prog, None);

            let hr = match req.bridge.kind {
                BridgeFileOpKind::Copy => copy_tree_extended(
                    &item.source_path,
                    &item.destination_path,
                    item.replace_existing,
                    &ctx.cancel_requested,
                ),
                BridgeFileOpKind::Move => move_extended(
                    &item.source_path,
                    &item.destination_path,
                    item.replace_existing,
                    &ctx.cancel_requested,
                ),
                BridgeFileOpKind::Delete => {
                    delete_tree_extended(&item.source_path, &ctx.cancel_requested)
                }
                _ => E_FAIL.0,
            };
            if hr >= 0 {
                fallback_completed_count += 1;
                fallback_completed_paths.push(ReversiblePath {
                    original_path: item.source_path.clone(),
                    resulting_path: item.destination_path.clone(),
                    shell_item_id: Vec::new(),
                });
            } else if !is_requested_cancellation_failure(
                hr,
                ctx.cancel_requested.load(Ordering::Acquire),
            ) {
                submission_failures.push(BridgeFileOpFailure {
                    path: item.source_path.clone(),
                    hresult: hr,
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            }
        }
    }

    let mut replacement_refused = false;
    let mut replacement_performed = false;
    if submit_hr >= 0
        && !operations_aborted.as_bool()
        && !ctx.cancel_requested.load(Ordering::Acquire)
        && replacement_submitted
        && let Some(rep_op) = replacement_operation.as_ref()
    {
        let (ordinary_failed, ordinary_results) = {
            let st = sink_ref.state.lock();
            (!st.failures.is_empty(), st.completed_paths.clone())
        };
        let safety = evaluate_replacement_safety(
            ordinary_submitted_count,
            ordinary_failed,
            &ordinary_results,
            &replacement_targets,
        );
        if !ctx.cancel_requested.load(Ordering::Acquire) && safety != ReplacementSafety::Safe {
            replacement_refused = true;
            let code = if safety == ReplacementSafety::Incomplete {
                ERROR_OPERATION_ABORTED.0
            } else {
                ERROR_ALREADY_EXISTS.0
            };
            for t in &replacement_targets {
                submission_failures.push(BridgeFileOpFailure {
                    path: t.source.clone(),
                    hresult: hresult_from_win32(code),
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            }
        } else if !ctx.cancel_requested.load(Ordering::Acquire) {
            replacement_performed = true;
            // SAFETY: Executing approved replacements in phase 2.
            if let Err(e) = unsafe { rep_op.PerformOperations() } {
                submit_hr = e.code().0;
            }
            // SAFETY: Checking aborted status.
            if let Ok(aborted) = unsafe { rep_op.GetAnyOperationsAborted() } {
                operations_aborted = aborted;
            }
        }
    }

    let report_unexecuted = replacement_submitted
        && !replacement_performed
        && !replacement_refused
        && !ctx.cancel_requested.load(Ordering::Acquire);

    if cookie != 0 {
        // SAFETY: Unadvising sink before exiting scope.
        unsafe {
            let _ = operation.Unadvise(cookie);
        }
    }
    if replacement_cookie != 0
        && let Some(rep_op) = replacement_operation.as_ref()
    {
        // SAFETY: Unadvising sink from `replacement_operation`.
        unsafe {
            let _ = rep_op.Unadvise(replacement_cookie);
        }
    }

    let cancelled = ctx.cancel_requested.load(Ordering::Acquire)
        || operations_aborted.as_bool()
        || submit_hr == hresult_from_win32(ERROR_CANCELLED.0);

    let (mut failures, mut all_completed_paths, sink_completed) = {
        let mut st = sink_ref.state.lock();
        (
            std::mem::take(&mut st.failures),
            std::mem::take(&mut st.completed_paths),
            st.completed,
        )
    };
    failures.extend(submission_failures);
    all_completed_paths.extend(fallback_completed_paths);

    let failure_dest = if !req.bridge.destination.is_empty() {
        req.bridge.destination.clone()
    } else if let Some(first_rp) = req.restore_paths.first() {
        parent_dir_trimmed(&first_rp.original_path)
    } else {
        String::new()
    };

    complete_operation_failures(
        &mut failures,
        submit_hr,
        ctx.cancel_requested.load(Ordering::Acquire),
        &req.bridge.sources,
        &failure_dest,
        &all_completed_paths,
        if report_unexecuted {
            &replacement_targets
        } else {
            &[]
        },
    );
    failures.extend(rejected_sources.clone());

    let mut extra_locked = Vec::new();
    if matches!(
        req.bridge.kind,
        BridgeFileOpKind::Move | BridgeFileOpKind::Copy | BridgeFileOpKind::Restore
    ) {
        for t in &replacement_targets {
            if !t.destination.is_empty() {
                extra_locked.push(t.destination.clone());
            }
        }
    }
    populate_lock_attribution(&mut failures, &extra_locked);

    let total =
        (req.bridge.sources.len() + rejected_sources.len() + skipped as usize).max(1) as u32;
    let completed = sink_completed + fallback_completed_count;
    let percent =
        if !cancelled && failures.is_empty() && (completed as usize) >= req.bridge.sources.len() {
            100
        } else {
            ((100u64 * u64::from(completed)) / u64::from(total)) as u32
        };

    let mut affected = req.bridge.sources.clone();
    if !req.bridge.destination.is_empty() {
        affected.push(req.bridge.destination.clone());
    }
    if is_batched_move_undo || req.bridge.kind == BridgeFileOpKind::Restore {
        for rp in &req.restore_paths {
            if !rp.original_path.is_empty() {
                affected.push(rp.original_path.clone());
                affected.push(parent_dir_trimmed(&rp.original_path));
            }
        }
    }

    let reversible = if req.bridge.record_history {
        if req.bridge.kind == BridgeFileOpKind::Move {
            let overwrote = req.transfer_plan.iter().any(|i| i.replaces_existing);
            if overwrote {
                None
            } else {
                let filtered: Vec<ReversiblePath> = all_completed_paths
                    .into_iter()
                    .filter(|p| {
                        !req.transfer_plan.iter().any(|t| {
                            t.replaces_existing && windows_path_equal(&t.source, &p.original_path)
                        })
                    })
                    .collect();
                if filtered.is_empty() {
                    None
                } else {
                    Some(ReversibleOperation {
                        kind: ReversibleOperationKind::Move,
                        paths: filtered,
                    })
                }
            }
        } else if req.bridge.kind == BridgeFileOpKind::Delete && req.bridge.recycle {
            let filtered: Vec<ReversiblePath> = all_completed_paths
                .into_iter()
                .filter(|p| !p.shell_item_id.is_empty())
                .collect();
            if filtered.is_empty() {
                None
            } else {
                Some(ReversibleOperation {
                    kind: ReversibleOperationKind::RecycleDelete,
                    paths: filtered,
                })
            }
        } else {
            None
        }
    } else {
        None
    };

    let mut ev = empty_event(
        if cancelled {
            BridgeFileOpEventKind::Cancelled
        } else {
            BridgeFileOpEventKind::Completed
        },
        req.bridge.kind,
    );
    ev.completed = completed;
    ev.total = total;
    ev.percent = percent;
    ev.skipped = skipped;
    ev.failures = failures;
    ev.affected_paths = affected;
    ev.clears_cut_clipboard = req.bridge.clears_cut_clipboard;
    ev.cut_clipboard_sequence = req.bridge.cut_clipboard_sequence;
    ev.undo_token = req.bridge.undo_token;
    ev.destination_directory = req.bridge.destination.clone();
    ctx.poster.post(ev, reversible);
}

fn post_setup_failure(ctx: &WorkerCtx, req: &QueuedRequest, skipped: u32, err: i32) {
    let total = (req.bridge.sources.len() + skipped as usize).max(1) as u32;
    let failures = if req.bridge.sources.is_empty() {
        vec![BridgeFileOpFailure {
            path: req.bridge.destination.clone(),
            hresult: err,
            cleanup_hresult: S_OK.0,
            details: String::new(),
        }]
    } else {
        req.bridge
            .sources
            .iter()
            .map(|s| BridgeFileOpFailure {
                path: s.clone(),
                hresult: err,
                cleanup_hresult: S_OK.0,
                details: String::new(),
            })
            .collect()
    };
    let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
    ev.total = total;
    ev.skipped = skipped;
    ev.failures = failures;
    ev.affected_paths = req.bridge.sources.clone();
    ev.undo_token = req.bridge.undo_token;
    ctx.poster.post(ev, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_replacing_rename_and_two_phase_swap_rollback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("alpha.txt");
        let b = dir.path().join("beta.txt");
        std::fs::write(&a, b"A").expect("write A");
        std::fs::write(&b, b"B").expect("write B");

        let a_str = a.to_string_lossy().into_owned();
        let b_str = b.to_string_lossy().into_owned();
        // Moving alpha -> beta must fail because MoveFileExW(..., 0) forbids overwrite.
        let hr = rename_without_replacement(&a_str, &b_str);
        assert!(hr < 0);
        assert_eq!(std::fs::read(&a).expect("read a"), b"A");
        assert_eq!(std::fs::read(&b).expect("read b"), b"B");

        // Fresh target succeeds.
        let c = dir.path().join("gamma.txt");
        let c_str = c.to_string_lossy().into_owned();
        assert_eq!(rename_without_replacement(&a_str, &c_str), S_OK.0);
        assert!(!a.exists());
        assert_eq!(std::fs::read(&c).expect("read c"), b"A");
    }

    #[test]
    fn long_path_extended_copy_and_delete_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deep = dir.path().join("a".repeat(120)).join("b".repeat(120));
        let ext_deep = extended_length_path(&deep.to_string_lossy());
        std::fs::create_dir_all(&ext_deep).expect("create long dir");
        let src_file = format!(r"{ext_deep}\payload.txt");
        std::fs::write(&src_file, b"long-path-data").expect("write long");

        let dst_dir = dir.path().join("c".repeat(120)).join("d".repeat(120));
        let dst_file = format!(r"{}\payload.txt", dst_dir.to_string_lossy());
        let cancel = AtomicBool::new(false);
        assert_eq!(
            copy_tree_extended(
                &deep.to_string_lossy(),
                &dst_dir.to_string_lossy(),
                false,
                &cancel
            ),
            S_OK.0
        );
        assert_eq!(
            std::fs::read(extended_length_path(&dst_file)).expect("read copied"),
            b"long-path-data"
        );
        assert_eq!(
            delete_tree_extended(&dst_dir.to_string_lossy(), &cancel),
            S_OK.0
        );
        assert!(!Path::new(&extended_length_path(&dst_file)).exists());
    }
}
