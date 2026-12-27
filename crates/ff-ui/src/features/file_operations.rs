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
    ConflictChoice, ConflictDecision, HistoryItemOutcome, HistoryReconcileResult,
    HistoryRootOutcome, OperationHistory, ReplacementSafety, ReplacementTarget, RestorePlanItem,
    ReversibleOperation, ReversibleOperationKind, ReversiblePath, TransferPlanItem,
    UndoRedoReconciler, build_link_plan, build_restore_plan, build_transfer_plan,
    evaluate_replacement_safety, is_requested_cancellation_failure, is_valid_file_name,
};
use ff_ui_win32::extended_path::{
    extended_length_path, extended_length_path_wide, strip_extended_length_prefix,
};
use ff_ui_win32::guards::{CoInitGuard, OwnedHandle};
use ff_ui_win32::owned_message_drain::drain_owned_messages_on_destroy;
use ff_ui_win32::util::{from_wide_null, to_wide_null};
use parking_lot::Mutex;
use windows::Win32::Foundation::{
    E_ACCESSDENIED, E_FAIL, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_CANCELLED,
    ERROR_CANNOT_MAKE, ERROR_DISK_FULL, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_FILENAME_EXCED_RANGE, ERROR_HANDLE_DISK_FULL, ERROR_INVALID_NAME,
    ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_NO_MORE_FILES, ERROR_NOT_ENOUGH_MEMORY,
    ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED, ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND,
    ERROR_SHARING_VIOLATION, FILETIME, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, HGLOBAL,
    HWND, INVALID_HANDLE_VALUE, LPARAM, MAX_PATH, S_OK, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_ALWAYS, CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE,
    DeleteFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_BASIC_INFO,
    FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN,
    FILE_FLAGS_AND_ATTRIBUTES, FILE_READ_ATTRIBUTES, FILE_SHARE_NONE, FILE_SHARE_READ,
    FILE_WRITE_ATTRIBUTES, FIND_FIRST_EX_LARGE_FETCH, FileBasicInfo, FileDispositionInfo,
    FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    GetFileAttributesW, GetFileInformationByHandle, GetFileInformationByHandleEx,
    INVALID_FILE_ATTRIBUTES, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
    OPEN_EXISTING, RemoveDirectoryW, SetFileAttributesW, SetFileInformationByHandle, SetFileTime,
    WIN32_FIND_DATAW,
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

    fn ReadFile(
        hfile: *mut c_void,
        lpbuffer: *mut c_void,
        nnumberofbytestoread: u32,
        lpnumberofbytesread: *mut u32,
        lpoverlapped: *mut c_void,
    ) -> i32;

    fn WriteFile(
        hfile: HANDLE,
        lpbuffer: *const u8,
        nnumberofbytestowrite: u32,
        lpnumberofbyteswritten: *mut u32,
        lpoverlapped: *mut c_void,
    ) -> i32;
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
/// `K_WM_APP_FILE_OPERATION_EVENT` (includes `reversible_operation` and
/// per-root `history_outcomes` for Undo/Redo reconciliation).
#[derive(Debug, Clone, PartialEq)]
pub struct FileOpPostedEvent {
    pub bridge: BridgeFileOpEvent,
    pub reversible_operation: Option<ReversibleOperation>,
    pub history_outcomes: Vec<HistoryRootOutcome>,
}

/// Internal request queued onto the STA worker.
#[derive(Debug, Clone)]
struct QueuedRequest {
    bridge: BridgeFileOpRequest,
    transfer_plan: Vec<TransferPlanItem>,
    restore_paths: Vec<ReversiblePath>,
    history_root_count: usize,
    cancelled_before_start: bool,
}

impl From<BridgeFileOpRequest> for QueuedRequest {
    fn from(bridge: BridgeFileOpRequest) -> Self {
        let history_root_count = if !bridge.batch_rename_pairs.is_empty() {
            bridge.batch_rename_pairs.len()
        } else {
            bridge.sources.len()
        };
        Self {
            bridge,
            transfer_plan: Vec::new(),
            restore_paths: Vec::new(),
            history_root_count,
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

const K_EXTENDED_COPY_BUFFER_BYTES: usize = 64 * 1024;
const K_EXTENDED_HASH_VERIFY_MAX_BYTES: u64 = 4 * 1024 * 1024;
const K_DEFAULT_COPY_MANIFEST_MAX_BYTES: usize = 64 * 1024 * 1024;
const K_FNV1A_OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
const K_FNV1A_PRIME: u64 = 0x0000_0100_0000_01B3;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtendedOpError {
    hresult: i32,
    path: String,
}

impl ExtendedOpError {
    fn new(hresult: i32, path: &str) -> Self {
        Self {
            hresult,
            path: strip_extended_length_prefix(path),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CopiedFileIdentity {
    volume_serial: u32,
    file_index_high: u32,
    file_index_low: u32,
    file_size: u64,
    last_write_time: u64,
    change_time: i64,
    change_time_valid: bool,
    content_hash: u64,
}

#[derive(Debug, Clone)]
struct CopiedFileEntry {
    parent_dir_idx: Option<u32>,
    name_or_full_path: Box<str>,
    identity: CopiedFileIdentity,
}

#[derive(Debug, Clone)]
struct CopyManifest {
    dirs: Vec<String>,
    files: Vec<CopiedFileEntry>,
    estimated_bytes: usize,
    max_bytes: usize,
}

impl CopyManifest {
    fn new(max_bytes: usize) -> Self {
        Self {
            dirs: Vec::new(),
            files: Vec::new(),
            estimated_bytes: 0,
            max_bytes,
        }
    }

    fn push_dir(&mut self, dir_ext: String) -> std::result::Result<u32, ExtendedOpError> {
        let add = std::mem::size_of::<String>() + dir_ext.capacity();
        if self.estimated_bytes.saturating_add(add) > self.max_bytes {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_NOT_ENOUGH_MEMORY.0),
                &dir_ext,
            ));
        }
        let idx = u32::try_from(self.dirs.len()).map_err(|_| {
            ExtendedOpError::new(hresult_from_win32(ERROR_NOT_ENOUGH_MEMORY.0), &dir_ext)
        })?;
        self.dirs.push(dir_ext);
        self.estimated_bytes += add;
        Ok(idx)
    }

    fn push_file(
        &mut self,
        parent_dir_idx: Option<u32>,
        name_or_full_path: &str,
        identity: CopiedFileIdentity,
    ) -> std::result::Result<(), ExtendedOpError> {
        let boxed: Box<str> = name_or_full_path.into();
        let add = std::mem::size_of::<CopiedFileEntry>() + boxed.len();
        if self.estimated_bytes.saturating_add(add) > self.max_bytes {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_NOT_ENOUGH_MEMORY.0),
                name_or_full_path,
            ));
        }
        self.files.push(CopiedFileEntry {
            parent_dir_idx,
            name_or_full_path: boxed,
            identity,
        });
        self.estimated_bytes += add;
        Ok(())
    }

    fn resolve_file_path(&self, entry: &CopiedFileEntry) -> String {
        match entry.parent_dir_idx {
            Some(idx) => join_win32_path(&self.dirs[idx as usize], &entry.name_or_full_path),
            None => entry.name_or_full_path.to_string(),
        }
    }

    #[cfg(test)]
    fn estimated_memory_bytes(&self) -> usize {
        self.estimated_bytes
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DirNext {
    Entry(String),
    End,
}

trait DirEnum {
    fn next_entry(&mut self) -> std::result::Result<DirNext, u32>;
}

trait ExtendedFsOps {
    fn get_file_attributes(&self, path_ext: &str) -> std::result::Result<u32, u32>;
    fn open_dir_enum(&self, dir_ext: &str) -> std::result::Result<Box<dyn DirEnum>, u32>;
    fn create_dir_all(&self, dir_ext: &str) -> i32;
    fn copy_file_and_identify(
        &self,
        src_ext: &str,
        dst_ext: &str,
        replace_existing: bool,
        cancelled: &AtomicBool,
    ) -> std::result::Result<CopiedFileIdentity, ExtendedOpError>;
    fn delete_verified_file(
        &self,
        src_ext: &str,
        expected: &CopiedFileIdentity,
    ) -> std::result::Result<(), ExtendedOpError>;
    fn delete_file(&self, path_ext: &str) -> i32;
    fn remove_empty_dir(&self, dir_ext: &str) -> i32;
    fn move_file_ex(
        &self,
        src_ext: &str,
        dst_ext: &str,
        replace_existing: bool,
    ) -> std::result::Result<(), u32>;
    fn before_move_cleanup(&self, _src_ext: &str, _dst_ext: &str) {}
}

struct EmptyDirEnum;

impl DirEnum for EmptyDirEnum {
    fn next_entry(&mut self) -> std::result::Result<DirNext, u32> {
        Ok(DirNext::End)
    }
}

struct Win32DirEnum {
    handle: HANDLE,
    pending_first: Option<String>,
    done: bool,
}

impl DirEnum for Win32DirEnum {
    fn next_entry(&mut self) -> std::result::Result<DirNext, u32> {
        if self.done {
            return Ok(DirNext::End);
        }
        if let Some(first) = self.pending_first.take() {
            return Ok(DirNext::Entry(first));
        }
        let mut ffd = WIN32_FIND_DATAW::default();
        // SAFETY: Advancing live `FindFirstFileExW` handle owned by `Win32DirEnum`.
        if unsafe { FindNextFileW(self.handle, &raw mut ffd).is_ok() } {
            return Ok(DirNext::Entry(from_wide_null(&ffd.cFileName)));
        }
        // SAFETY: Capturing immediate Win32 enumeration termination code.
        let err = unsafe { GetLastError() };
        self.done = true;
        if err == ERROR_NO_MORE_FILES {
            Ok(DirNext::End)
        } else {
            Err(err.0)
        }
    }
}

impl Drop for Win32DirEnum {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: Closing `FindFirstFileExW` handle exactly once on drop.
            unsafe {
                let _ = FindClose(self.handle);
            }
            self.handle = INVALID_HANDLE_VALUE;
        }
    }
}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(K_FNV1A_PRIME);
    }
    hash
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn query_handle_file_info(
    handle: HANDLE,
) -> std::result::Result<(BY_HANDLE_FILE_INFORMATION, Option<FILE_BASIC_INFO>), u32> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: Querying immutable file ID, size, attributes, and timestamps from open handle.
    if unsafe { GetFileInformationByHandle(handle, &raw mut info).is_err() } {
        // SAFETY: Capturing Win32 error immediately after `GetFileInformationByHandle`.
        return Err(unsafe { GetLastError().0 });
    }
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: Querying `FileBasicInfo` (including NTFS `ChangeTime`) from open handle.
    let basic_opt = if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic).cast::<c_void>(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
        .is_ok()
    } {
        Some(basic)
    } else {
        None
    };
    Ok((info, basic_opt))
}

fn handle_identity_matches(
    info: &BY_HANDLE_FILE_INFORMATION,
    basic: Option<&FILE_BASIC_INFO>,
    expected: &CopiedFileIdentity,
) -> bool {
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0)) != 0
    {
        return false;
    }
    let actual_size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    let actual_mtime = filetime_to_u64(info.ftLastWriteTime);
    if info.dwVolumeSerialNumber != expected.volume_serial
        || info.nFileIndexHigh != expected.file_index_high
        || info.nFileIndexLow != expected.file_index_low
        || actual_size != expected.file_size
        || actual_mtime != expected.last_write_time
    {
        return false;
    }
    if expected.change_time_valid {
        match basic {
            Some(b) if b.ChangeTime == expected.change_time => {}
            _ => return false,
        }
    }
    true
}

fn hash_open_file_handle(handle: HANDLE, expected_size: u64) -> std::result::Result<u64, u32> {
    let mut buf = vec![0u8; K_EXTENDED_COPY_BUFFER_BYTES];
    let mut hash = K_FNV1A_OFFSET_BASIS;
    let mut total = 0u64;
    loop {
        let mut read = 0u32;
        // SAFETY: Reading from open file handle into valid buffer.
        let ok = unsafe {
            ReadFile(
                handle.0,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
                &raw mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: Capturing immediate Win32 error.
            return Err(unsafe { GetLastError().0 });
        }
        if read == 0 {
            break;
        }
        total = total.saturating_add(u64::from(read));
        if total > expected_size {
            return Err(ERROR_OPERATION_ABORTED.0);
        }
        hash = fnv1a_update(hash, &buf[..read as usize]);
    }
    if total != expected_size {
        return Err(ERROR_OPERATION_ABORTED.0);
    }
    Ok(hash)
}

fn mark_handle_for_deletion(handle: HANDLE) -> std::result::Result<(), u32> {
    let disposition = FILE_DISPOSITION_INFO {
        DeleteFile: true.into(),
    };
    // SAFETY: `handle` was opened with `DELETE` access and `disposition` is valid stack storage.
    if unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfo,
            (&raw const disposition).cast::<c_void>(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
        .is_ok()
    } {
        Ok(())
    } else {
        // SAFETY: Capturing immediate Win32 error.
        Err(unsafe { GetLastError().0 })
    }
}

struct Win32ExtendedFs;

impl ExtendedFsOps for Win32ExtendedFs {
    fn get_file_attributes(&self, path_ext: &str) -> std::result::Result<u32, u32> {
        let w = to_wide_null(path_ext);
        // SAFETY: Querying Win32 attributes on NUL-terminated extended-length path.
        let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            // SAFETY: Capturing immediate Win32 error.
            Err(unsafe { GetLastError().0 })
        } else {
            Ok(attrs)
        }
    }

    fn open_dir_enum(&self, dir_ext: &str) -> std::result::Result<Box<dyn DirEnum>, u32> {
        let pattern = to_wide_null(&join_win32_path(dir_ext, "*"));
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
        match find_handle {
            Ok(fh) if fh != INVALID_HANDLE_VALUE => Ok(Box::new(Win32DirEnum {
                handle: fh,
                pending_first: Some(from_wide_null(&ffd.cFileName)),
                done: false,
            })),
            Ok(_) | Err(_) => {
                // SAFETY: Capturing exact Win32 error from `FindFirstFileExW`.
                let err = unsafe { GetLastError() };
                if err == ERROR_FILE_NOT_FOUND || err == ERROR_NO_MORE_FILES {
                    // Positively confirm the directory itself still exists as an ordinary directory
                    // before treating `ERROR_FILE_NOT_FOUND` on `dir\*` as genuinely empty.
                    let attrs = self.get_file_attributes(dir_ext)?;
                    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
                        && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
                    {
                        return Ok(Box::new(EmptyDirEnum));
                    }
                }
                Err(if err.0 == 0 {
                    ERROR_ACCESS_DENIED.0
                } else {
                    err.0
                })
            }
        }
    }

    fn create_dir_all(&self, dir_ext: &str) -> i32 {
        create_dir_all_extended(dir_ext)
    }

    fn copy_file_and_identify(
        &self,
        src_ext: &str,
        dst_ext: &str,
        replace_existing: bool,
        cancelled: &AtomicBool,
    ) -> std::result::Result<CopiedFileIdentity, ExtendedOpError> {
        let src_w = to_wide_null(src_ext);
        // SAFETY: Opening source file without following reparse points and blocking concurrent writers.
        let src_raw = unsafe {
            CreateFileW(
                PCWSTR(src_w.as_ptr()),
                GENERIC_READ.0 | FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
                None,
            )
        }
        .map_err(|e| ExtendedOpError::new(e.code().0, src_ext))?;
        let src_handle = OwnedHandle::from_raw(src_raw).ok_or_else(|| {
            // SAFETY: Capturing immediate Win32 error.
            ExtendedOpError::new(hresult_from_win32(unsafe { GetLastError().0 }), src_ext)
        })?;

        let (info_before, basic_before) = query_handle_file_info(src_handle.as_raw())
            .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;
        if (info_before.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_NOT_SUPPORTED.0),
                src_ext,
            ));
        }
        if (info_before.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_INVALID_PARAMETER.0),
                src_ext,
            ));
        }

        if let Some(pos) = strip_extended_length_prefix(dst_ext).rfind(['\\', '/'])
            && pos > 2
        {
            let parent = &strip_extended_length_prefix(dst_ext)[..pos];
            if !parent.ends_with(':') {
                let parent_hr = create_dir_all_extended(&extended_length_path(parent));
                if parent_hr < 0 {
                    return Err(ExtendedOpError::new(parent_hr, dst_ext));
                }
            }
        }

        let dst_w = to_wide_null(dst_ext);
        if replace_existing && let Ok(dst_attrs) = self.get_file_attributes(dst_ext) {
            if (dst_attrs & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0)) != 0 {
                return Err(ExtendedOpError::new(
                    hresult_from_win32(ERROR_ACCESS_DENIED.0),
                    dst_ext,
                ));
            }
            if (dst_attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
                // SAFETY: Clearing read-only attribute on ordinary replacement target.
                let _ = unsafe {
                    SetFileAttributesW(
                        PCWSTR(dst_w.as_ptr()),
                        FILE_FLAGS_AND_ATTRIBUTES(dst_attrs & !FILE_ATTRIBUTE_READONLY.0),
                    )
                };
            }
        }

        let disposition = if replace_existing {
            CREATE_ALWAYS
        } else {
            CREATE_NEW
        };
        // SAFETY: Creating destination file with exclusive access and `DELETE` for cleanup on abort.
        let dst_raw = unsafe {
            CreateFileW(
                PCWSTR(dst_w.as_ptr()),
                GENERIC_WRITE.0 | DELETE.0 | FILE_WRITE_ATTRIBUTES.0,
                FILE_SHARE_NONE,
                None,
                disposition,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|e| ExtendedOpError::new(e.code().0, dst_ext))?;
        let dst_handle = OwnedHandle::from_raw(dst_raw).ok_or_else(|| {
            // SAFETY: Capturing immediate Win32 error.
            ExtendedOpError::new(hresult_from_win32(unsafe { GetLastError().0 }), dst_ext)
        })?;

        let mut buf = vec![0u8; K_EXTENDED_COPY_BUFFER_BYTES];
        let mut content_hash = K_FNV1A_OFFSET_BASIS;
        let mut copied_bytes = 0u64;
        let mut copy_err: Option<ExtendedOpError> = None;

        loop {
            if cancelled.load(Ordering::Acquire) {
                copy_err = Some(ExtendedOpError::new(
                    hresult_from_win32(ERROR_CANCELLED.0),
                    src_ext,
                ));
                break;
            }
            let mut bytes_read = 0u32;
            // SAFETY: Reading from open `src_handle` into valid `buf`.
            let read_ok = unsafe {
                ReadFile(
                    src_handle.as_raw().0,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf.len() as u32,
                    &raw mut bytes_read,
                    std::ptr::null_mut(),
                )
            };
            if read_ok == 0 {
                // SAFETY: Capturing immediate Win32 error.
                let err = unsafe { GetLastError().0 };
                copy_err = Some(ExtendedOpError::new(hresult_from_win32(err), src_ext));
                break;
            }
            if bytes_read == 0 {
                break;
            }
            let slice = &buf[..bytes_read as usize];
            content_hash = fnv1a_update(content_hash, slice);
            copied_bytes = copied_bytes.saturating_add(u64::from(bytes_read));

            let mut offset = 0usize;
            while offset < slice.len() {
                let mut written = 0u32;
                // SAFETY: Writing copied slice to open `dst_handle`.
                let write_ok = unsafe {
                    WriteFile(
                        dst_handle.as_raw(),
                        slice[offset..].as_ptr(),
                        (slice.len() - offset) as u32,
                        &raw mut written,
                        std::ptr::null_mut(),
                    )
                };
                if write_ok == 0 || written == 0 {
                    // SAFETY: Capturing immediate Win32 error.
                    let err = unsafe { GetLastError().0 };
                    copy_err = Some(ExtendedOpError::new(
                        hresult_from_win32(if err == 0 { ERROR_DISK_FULL.0 } else { err }),
                        dst_ext,
                    ));
                    break;
                }
                offset += written as usize;
            }
            if copy_err.is_some() {
                break;
            }
        }

        if copy_err.is_none() {
            // Re-verify source handle metadata did not drift during streaming.
            match query_handle_file_info(src_handle.as_raw()) {
                Ok((info_after, basic_after)) => {
                    let expected_size = (u64::from(info_before.nFileSizeHigh) << 32)
                        | u64::from(info_before.nFileSizeLow);
                    let after_size = (u64::from(info_after.nFileSizeHigh) << 32)
                        | u64::from(info_after.nFileSizeLow);
                    let change_drift = match (&basic_before, &basic_after) {
                        (Some(b1), Some(b2)) => b1.ChangeTime != b2.ChangeTime,
                        _ => false,
                    };
                    if copied_bytes != expected_size
                        || after_size != expected_size
                        || filetime_to_u64(info_after.ftLastWriteTime)
                            != filetime_to_u64(info_before.ftLastWriteTime)
                        || change_drift
                    {
                        copy_err = Some(ExtendedOpError::new(
                            hresult_from_win32(ERROR_OPERATION_ABORTED.0),
                            src_ext,
                        ));
                    }
                }
                Err(e) => {
                    copy_err = Some(ExtendedOpError::new(hresult_from_win32(e), src_ext));
                }
            }
        }

        if let Some(err) = copy_err {
            if !replace_existing {
                let _ = mark_handle_for_deletion(dst_handle.as_raw());
            }
            return Err(err);
        }

        // SAFETY: Preserving source timestamps on destination handle.
        let _ = unsafe {
            SetFileTime(
                dst_handle.as_raw(),
                Some(&info_before.ftCreationTime),
                Some(&info_before.ftLastAccessTime),
                Some(&info_before.ftLastWriteTime),
            )
        };
        drop(dst_handle);

        let preserved_attrs = info_before.dwFileAttributes
            & (FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0);
        if preserved_attrs != 0 {
            // SAFETY: Applying safe non-reparse attributes after closing destination handle.
            let _ = unsafe {
                SetFileAttributesW(
                    PCWSTR(dst_w.as_ptr()),
                    FILE_FLAGS_AND_ATTRIBUTES(preserved_attrs),
                )
            };
        }

        Ok(CopiedFileIdentity {
            volume_serial: info_before.dwVolumeSerialNumber,
            file_index_high: info_before.nFileIndexHigh,
            file_index_low: info_before.nFileIndexLow,
            file_size: copied_bytes,
            last_write_time: filetime_to_u64(info_before.ftLastWriteTime),
            change_time: basic_before.as_ref().map_or(0, |b| b.ChangeTime),
            change_time_valid: basic_before.is_some(),
            content_hash,
        })
    }

    fn delete_verified_file(
        &self,
        src_ext: &str,
        expected: &CopiedFileIdentity,
    ) -> std::result::Result<(), ExtendedOpError> {
        let src_w = to_wide_null(src_ext);
        // SAFETY: Opening exact source entry exclusively without following reparse points so
        // verification and `FileDispositionInfo` unlink execute on the same handle without TOCTOU.
        let raw = unsafe {
            CreateFileW(
                PCWSTR(src_w.as_ptr()),
                GENERIC_READ.0 | DELETE.0 | FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
                None,
            )
        }
        .map_err(|e| ExtendedOpError::new(e.code().0, src_ext))?;
        let handle = OwnedHandle::from_raw(raw).ok_or_else(|| {
            // SAFETY: Capturing immediate Win32 error.
            ExtendedOpError::new(hresult_from_win32(unsafe { GetLastError().0 }), src_ext)
        })?;

        let (info, basic) = query_handle_file_info(handle.as_raw())
            .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;
        if !handle_identity_matches(&info, basic.as_ref(), expected) {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_OPERATION_ABORTED.0),
                src_ext,
            ));
        }

        if expected.file_size <= K_EXTENDED_HASH_VERIFY_MAX_BYTES {
            let actual_hash = hash_open_file_handle(handle.as_raw(), expected.file_size)
                .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;
            if actual_hash != expected.content_hash {
                return Err(ExtendedOpError::new(
                    hresult_from_win32(ERROR_OPERATION_ABORTED.0),
                    src_ext,
                ));
            }
        }

        if (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0) != 0
            && let Some(mut cleared) = basic
        {
            cleared.FileAttributes &= !FILE_ATTRIBUTE_READONLY.0;
            // SAFETY: Clearing read-only bit on the verified exclusive handle before unlink.
            let _ = unsafe {
                SetFileInformationByHandle(
                    handle.as_raw(),
                    FileBasicInfo,
                    (&raw const cleared).cast::<c_void>(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            };
        }

        mark_handle_for_deletion(handle.as_raw())
            .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;
        Ok(())
    }

    fn delete_file(&self, path_ext: &str) -> i32 {
        let ext_w = to_wide_null(path_ext);
        // SAFETY: Deleting extended-length file path.
        if unsafe { DeleteFileW(PCWSTR(ext_w.as_ptr())).is_ok() } {
            S_OK.0
        } else {
            // SAFETY: Capturing immediate Win32 error.
            hresult_from_win32(unsafe { GetLastError().0 })
        }
    }

    fn remove_empty_dir(&self, dir_ext: &str) -> i32 {
        let ext_w = to_wide_null(dir_ext);
        // SAFETY: Removing emptied directory (or directory reparse point itself without recursion).
        if unsafe { RemoveDirectoryW(PCWSTR(ext_w.as_ptr())).is_ok() } {
            S_OK.0
        } else {
            // SAFETY: Capturing immediate Win32 error.
            hresult_from_win32(unsafe { GetLastError().0 })
        }
    }

    fn move_file_ex(
        &self,
        src_ext: &str,
        dst_ext: &str,
        replace_existing: bool,
    ) -> std::result::Result<(), u32> {
        let src_w = to_wide_null(src_ext);
        let dst_w = to_wide_null(dst_ext);
        let flags = if replace_existing {
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_COPY_ALLOWED
        } else {
            MOVEFILE_COPY_ALLOWED
        };
        // SAFETY: Attempting atomic/copy-allowed move on extended-length paths.
        if unsafe { MoveFileExW(PCWSTR(src_w.as_ptr()), PCWSTR(dst_w.as_ptr()), flags).is_ok() } {
            Ok(())
        } else {
            // SAFETY: Capturing immediate Win32 error.
            Err(unsafe { GetLastError().0 })
        }
    }
}

fn delete_tree_extended_with_ops(
    path: &str,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
) -> std::result::Result<(), ExtendedOpError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(ExtendedOpError::new(
            hresult_from_win32(ERROR_CANCELLED.0),
            path,
        ));
    }
    let ext = extended_length_path(path);
    let attrs = ops
        .get_file_attributes(&ext)
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), &ext))?;
    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        let hr = ops.delete_file(&ext);
        return if hr < 0 {
            Err(ExtendedOpError::new(hr, &ext))
        } else {
            Ok(())
        };
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        let hr = ops.remove_empty_dir(&ext);
        return if hr < 0 {
            Err(ExtendedOpError::new(hr, &ext))
        } else {
            Ok(())
        };
    }

    let mut dir_enum = ops
        .open_dir_enum(&ext)
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), &ext))?;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_CANCELLED.0),
                &ext,
            ));
        }
        match dir_enum.next_entry() {
            Ok(DirNext::End) => break,
            Ok(DirNext::Entry(name)) => {
                if name != "." && name != ".." {
                    let child_path = join_win32_path(&ext, &name);
                    delete_tree_extended_with_ops(&child_path, cancelled, ops)?;
                }
            }
            Err(e) => {
                return Err(ExtendedOpError::new(hresult_from_win32(e), &ext));
            }
        }
    }
    drop(dir_enum);

    let hr = ops.remove_empty_dir(&ext);
    if hr < 0 {
        Err(ExtendedOpError::new(hr, &ext))
    } else {
        Ok(())
    }
}

fn delete_tree_extended(
    path: &str,
    cancelled: &AtomicBool,
) -> std::result::Result<(), ExtendedOpError> {
    delete_tree_extended_with_ops(path, cancelled, &Win32ExtendedFs)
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

struct ExtendedCopyCtx<'a> {
    replace_existing: bool,
    cancelled: &'a AtomicBool,
    ops: &'a dyn ExtendedFsOps,
}

fn copy_tree_extended_inner(
    src_ext: &str,
    dst_ext: &str,
    parent_dir: Option<(u32, &str)>,
    ctx: &ExtendedCopyCtx<'_>,
    mut manifest: Option<&mut CopyManifest>,
) -> std::result::Result<(), ExtendedOpError> {
    if ctx.cancelled.load(Ordering::Acquire) {
        return Err(ExtendedOpError::new(
            hresult_from_win32(ERROR_CANCELLED.0),
            src_ext,
        ));
    }
    let attrs = ctx
        .ops
        .get_file_attributes(src_ext)
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;

    // Reject unsupported reparse points (junctions, symlinks) before creating any destination.
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(ExtendedOpError::new(
            hresult_from_win32(ERROR_NOT_SUPPORTED.0),
            src_ext,
        ));
    }

    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        let identity = ctx.ops.copy_file_and_identify(
            src_ext,
            dst_ext,
            ctx.replace_existing,
            ctx.cancelled,
        )?;
        if let Some(m) = manifest.as_deref_mut() {
            let stored = match parent_dir {
                Some((idx, name)) => (Some(idx), name),
                None => (None, src_ext),
            };
            m.push_file(stored.0, stored.1, identity)?;
        }
        return Ok(());
    }

    // Open enumeration before creating destination so first-read denial fails before side effects.
    let mut dir_enum = ctx
        .ops
        .open_dir_enum(src_ext)
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;

    let dir_hr = ctx.ops.create_dir_all(dst_ext);
    if dir_hr < 0 {
        return Err(ExtendedOpError::new(dir_hr, dst_ext));
    }
    let this_dir_idx = if let Some(m) = manifest.as_deref_mut() {
        Some(m.push_dir(src_ext.to_owned())?)
    } else {
        None
    };

    loop {
        if ctx.cancelled.load(Ordering::Acquire) {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_CANCELLED.0),
                src_ext,
            ));
        }
        match dir_enum.next_entry() {
            Ok(DirNext::End) => break,
            Ok(DirNext::Entry(name)) => {
                if name != "." && name != ".." {
                    let child_src = join_win32_path(src_ext, &name);
                    let child_dst = join_win32_path(dst_ext, &name);
                    copy_tree_extended_inner(
                        &child_src,
                        &child_dst,
                        this_dir_idx.map(|idx| (idx, name.as_str())),
                        ctx,
                        manifest.as_deref_mut(),
                    )?;
                }
            }
            Err(e) => {
                return Err(ExtendedOpError::new(hresult_from_win32(e), src_ext));
            }
        }
    }
    Ok(())
}

fn copy_tree_extended_with_ops(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
    manifest: Option<&mut CopyManifest>,
) -> std::result::Result<(), ExtendedOpError> {
    let src_ext = extended_length_path(src_path);
    let dst_ext = extended_length_path(dst_path);
    let ctx = ExtendedCopyCtx {
        replace_existing,
        cancelled,
        ops,
    };
    copy_tree_extended_inner(&src_ext, &dst_ext, None, &ctx, manifest)
}

fn copy_tree_extended(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
) -> std::result::Result<(), ExtendedOpError> {
    copy_tree_extended_with_ops(
        src_path,
        dst_path,
        replace_existing,
        cancelled,
        &Win32ExtendedFs,
        None,
    )
}

fn cleanup_copied_manifest(
    manifest: &CopyManifest,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
) -> std::result::Result<(), ExtendedOpError> {
    let mut first_err: Option<ExtendedOpError> = None;

    for entry in &manifest.files {
        if cancelled.load(Ordering::Acquire) {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_CANCELLED.0),
                &manifest.resolve_file_path(entry),
            ));
        }
        let file_ext = manifest.resolve_file_path(entry);
        if let Err(err) = ops.delete_verified_file(&file_ext, &entry.identity)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
    }

    // Remove directories in reverse (post-order) only when completely empty.
    for dir_ext in manifest.dirs.iter().rev() {
        if cancelled.load(Ordering::Acquire) {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_CANCELLED.0),
                dir_ext,
            ));
        }
        let hr = ops.remove_empty_dir(dir_ext);
        if hr < 0 && first_err.is_none() {
            first_err = Some(ExtendedOpError::new(hr, dir_ext));
        }
    }

    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn move_extended_with_ops(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
    manifest_max_bytes: usize,
) -> std::result::Result<Option<CopyManifest>, ExtendedOpError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(ExtendedOpError::new(
            hresult_from_win32(ERROR_CANCELLED.0),
            src_path,
        ));
    }
    let src_ext = extended_length_path(src_path);
    let dst_ext = extended_length_path(dst_path);
    match ops.move_file_ex(&src_ext, &dst_ext, replace_existing) {
        Ok(()) => Ok(None),
        Err(err) if err == ERROR_NOT_SAME_DEVICE.0 => {
            let mut manifest = CopyManifest::new(manifest_max_bytes);
            copy_tree_extended_with_ops(
                &src_ext,
                &dst_ext,
                replace_existing,
                cancelled,
                ops,
                Some(&mut manifest),
            )?;
            ops.before_move_cleanup(&src_ext, &dst_ext);
            cleanup_copied_manifest(&manifest, cancelled, ops)?;
            Ok(Some(manifest))
        }
        Err(err) => Err(ExtendedOpError::new(hresult_from_win32(err), &src_ext)),
    }
}

fn move_extended(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
) -> std::result::Result<(), ExtendedOpError> {
    move_extended_with_ops(
        src_path,
        dst_path,
        replace_existing,
        cancelled,
        &Win32ExtendedFs,
        K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
    )
    .map(|_| ())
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

struct RegisteredRoot {
    root_index: usize,
    path_key: Option<PathKey>,
    item: StaShellItem,
    replaces_existing: bool,
}

struct CompletedRootRecord {
    root_index: usize,
    path: ReversiblePath,
    replaces_existing: bool,
}

struct SinkState {
    registered_roots: Vec<RegisteredRoot>,
    current_item: String,
    failures: Vec<BridgeFileOpFailure>,
    completed_paths: Vec<ReversiblePath>,
    completed_roots: Vec<CompletedRootRecord>,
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
                registered_roots: Vec::new(),
                current_item: String::new(),
                failures: Vec::new(),
                completed_paths: Vec::new(),
                completed_roots: Vec::new(),
                completed: 0,
            }),
        }
    }

    fn register_root(&self, root_index: usize, item: &IShellItem, replaces_existing: bool) {
        let p = item_path(Some(item));
        let path_key = if p.is_empty() { None } else { Some(PathKey(p)) };
        let mut st = self.state.lock();
        st.registered_roots.push(RegisteredRoot {
            root_index,
            path_key,
            item: StaShellItem(item.clone()),
            replaces_existing,
        });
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
            if let Some((root_index, replaces_existing)) = match_root_item(&st, item_ref) {
                st.completed += 1;
                let rev = ReversiblePath {
                    original_path: item_path(Some(item_ref)),
                    resulting_path: item_path(created),
                    shell_item_id: Vec::new(),
                };
                st.completed_paths.push(rev.clone());
                st.completed_roots.push(CompletedRootRecord {
                    root_index,
                    path: rev,
                    replaces_existing,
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

fn match_root_item(st: &SinkState, item: &IShellItem) -> Option<(usize, bool)> {
    let path = item_path(Some(item));
    let key = if path.is_empty() {
        None
    } else {
        Some(PathKey(path))
    };
    for root in &st.registered_roots {
        if let (Some(k), Some(rk)) = (&key, &root.path_key)
            && k == rk
        {
            return Some((root.root_index, root.replaces_existing));
        }
        // SAFETY: Comparing COM `IShellItem` identity via `SICHINT_CANONICAL`.
        if let Ok(order) = unsafe { root.item.0.Compare(item, SICHINT_CANONICAL.0 as u32) }
            && order == 0
        {
            return Some((root.root_index, root.replaces_existing));
        }
    }
    None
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
                                last.shell_item_id = bytes.clone();
                            }
                            if let Some(last_root) = st.completed_roots.last_mut() {
                                last_root.path.shell_item_id = bytes;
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
        self.post_with_outcomes(event, reversible, Vec::new());
    }

    fn post_with_outcomes(
        &self,
        event: BridgeFileOpEvent,
        reversible: Option<ReversibleOperation>,
        history_outcomes: Vec<HistoryRootOutcome>,
    ) {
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
            history_outcomes,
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

    pub fn record_completed_event(&self, event: &FileOpPostedEvent) -> HistoryReconcileResult {
        if !matches!(
            event.bridge.kind,
            BridgeFileOpEventKind::Completed | BridgeFileOpEventKind::Cancelled
        ) {
            return HistoryReconcileResult::default();
        }
        let mut hist = self.history.lock();
        if event.bridge.undo_token != 0 {
            let cancelled = event.bridge.kind == BridgeFileOpEventKind::Cancelled;
            return hist.reconcile_terminal_outcomes(
                event.bridge.undo_token,
                cancelled,
                &event.history_outcomes,
            );
        }
        if event.bridge.kind == BridgeFileOpEventKind::Completed
            && let Some(op) = &event.reversible_operation
        {
            hist.record_completed_normal(op.clone());
        }
        HistoryReconcileResult::default()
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
        let root_count = op.paths.len();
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
                req.history_root_count = root_count;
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
                req.history_root_count = root_count;
                self.enqueue_internal(req);
                true
            }
        }
    }

    pub fn execute_redo(&self) -> bool {
        let Some((token, op)) = self.history.lock().begin_redo() else {
            return false;
        };
        let root_count = op.paths.len();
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
                req.history_root_count = root_count;
                self.enqueue_internal(req);
                true
            }
            ReversibleOperationKind::RecycleDelete => {
                let sources: Vec<String> = op.paths.into_iter().map(|p| p.original_path).collect();
                let mut req = QueuedRequest::from(BridgeFileOpRequest {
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
                req.history_root_count = root_count;
                self.enqueue_internal(req);
                true
            }
        }
    }

    pub fn undo_history_snapshot(&self) -> OperationHistory {
        self.history.lock().undo.clone()
    }

    pub fn redo_history_snapshot(&self) -> OperationHistory {
        self.history.lock().redo.clone()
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
            let outcomes = all_retryable_outcomes(&req);
            poster.post_with_outcomes(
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
                outcomes,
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

fn all_retryable_outcomes(req: &QueuedRequest) -> Vec<HistoryRootOutcome> {
    if req.bridge.undo_token == 0 {
        return Vec::new();
    }
    let count = req
        .history_root_count
        .max(req.restore_paths.len())
        .max(req.bridge.batch_rename_pairs.len())
        .max(req.bridge.sources.len());
    (0..count)
        .map(|root_index| HistoryRootOutcome {
            root_index,
            outcome: HistoryItemOutcome::Retryable,
        })
        .collect()
}

/// Formats a user-facing status caption for a terminal file operation event,
/// surfacing any irreversible history subset alongside completion or failure text.
#[must_use]
pub fn format_file_op_terminal_status(
    event: &BridgeFileOpEvent,
    reconcile: &HistoryReconcileResult,
) -> String {
    let base = match event.kind {
        BridgeFileOpEventKind::Completed => {
            if let Some(first_err) = event.failures.first() {
                if !first_err.details.is_empty() {
                    first_err.details.clone()
                } else {
                    describe_file_operation_failure(first_err.hresult)
                }
            } else {
                let verb = match event.operation {
                    BridgeFileOpKind::Copy => "Copied",
                    BridgeFileOpKind::Move => "Moved",
                    BridgeFileOpKind::Delete => "Deleted",
                    BridgeFileOpKind::Rename | BridgeFileOpKind::BatchRename => "Renamed",
                    BridgeFileOpKind::Restore => "Restored",
                    BridgeFileOpKind::CreateFolder | BridgeFileOpKind::CreateFile => "Created",
                    BridgeFileOpKind::Link => "Created shortcut for",
                };
                let count = event.completed;
                let noun = if count == 1 { "item" } else { "items" };
                if event.skipped > 0 {
                    format!("{verb} {count} {noun} ({} skipped)", event.skipped)
                } else {
                    format!("{verb} {count} {noun}")
                }
            }
        }
        BridgeFileOpEventKind::Cancelled => {
            if event.completed > 0 {
                format!(
                    "Operation cancelled ({} of {} completed)",
                    event.completed, event.total
                )
            } else {
                "Operation cancelled".to_owned()
            }
        }
        BridgeFileOpEventKind::Queued
        | BridgeFileOpEventKind::Started
        | BridgeFileOpEventKind::Progress => {
            return String::new();
        }
    };

    if reconcile.irreversible_count > 0 {
        let noun = if reconcile.irreversible_count == 1 {
            "item"
        } else {
            "items"
        };
        format!(
            "{base} ({} {noun} cannot be reversed)",
            reconcile.irreversible_count
        )
    } else {
        base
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
        ctx.poster
            .post_with_outcomes(ev, None, all_retryable_outcomes(&req));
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
            ctx.poster
                .post_with_outcomes(ev, None, all_retryable_outcomes(&req));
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
            ctx.poster
                .post_with_outcomes(ev, None, all_retryable_outcomes(&req));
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
            ctx.poster
                .post_with_outcomes(ev, None, all_retryable_outcomes(&req));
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
            ctx.poster
                .post_with_outcomes(ev, None, all_retryable_outcomes(&req));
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
            ctx.poster
                .post_with_outcomes(ev, None, all_retryable_outcomes(&req));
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
        ctx.poster
            .post_with_outcomes(ev, None, all_retryable_outcomes(req));
        return;
    }

    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = total;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster
            .post_with_outcomes(ev, None, all_retryable_outcomes(req));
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
            ctx.poster
                .post_with_outcomes(ev, None, all_retryable_outcomes(req));
            return;
        }
    }

    struct StagedRename {
        root_index: usize,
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
    for (pair_index, (src, new_name)) in pairs.iter().enumerate() {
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
            root_index: pair_index,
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
        ctx.poster
            .post_with_outcomes(ev, None, all_retryable_outcomes(req));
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
    let history_outcomes = if req.bridge.undo_token != 0 {
        let mut outcomes: Vec<HistoryRootOutcome> = (0..pairs.len())
            .map(|root_index| HistoryRootOutcome {
                root_index,
                outcome: HistoryItemOutcome::Retryable,
            })
            .collect();
        for item in &items {
            if item.committed && item.root_index < outcomes.len() {
                outcomes[item.root_index].outcome = HistoryItemOutcome::Committed {
                    resulting_path: item.target.clone(),
                    shell_item_id: Vec::new(),
                    replaced_existing: false,
                };
            }
        }
        outcomes
    } else {
        Vec::new()
    };
    ctx.poster
        .post_with_outcomes(ev, reversible, history_outcomes);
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
        ctx.poster
            .post_with_outcomes(ev, None, all_retryable_outcomes(req));
        return;
    }

    let src = &req.bridge.sources[0];
    let sibling = format!("{}{}", parent_path_with_sep(src), req.bridge.new_name);
    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = 1;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster
            .post_with_outcomes(ev, None, all_retryable_outcomes(req));
        return;
    }
    ctx.invoke_pre_mutation_hook(&[src.clone(), sibling.clone()]);
    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = 1;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster
            .post_with_outcomes(ev, None, all_retryable_outcomes(req));
        return;
    }

    let hr = rename_without_replacement(src, &sibling);
    let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
    ev.total = 1;
    ev.undo_token = req.bridge.undo_token;
    let (reversible, history_outcomes) = if hr < 0 {
        ev.failures.push(BridgeFileOpFailure {
            path: sibling,
            hresult: hr,
            cleanup_hresult: S_OK.0,
            details: String::new(),
        });
        populate_lock_attribution(&mut ev.failures, std::slice::from_ref(src));
        (None, all_retryable_outcomes(req))
    } else {
        ev.completed = 1;
        ev.percent = 100;
        ev.affected_paths = vec![src.clone(), sibling.clone()];
        let outcomes = if req.bridge.undo_token != 0 {
            vec![HistoryRootOutcome {
                root_index: 0,
                outcome: HistoryItemOutcome::Committed {
                    resulting_path: sibling.clone(),
                    shell_item_id: Vec::new(),
                    replaced_existing: false,
                },
            }]
        } else {
            Vec::new()
        };
        let rev = if req.bridge.record_history {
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
        };
        (rev, outcomes)
    };
    ctx.poster
        .post_with_outcomes(ev, reversible, history_outcomes);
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
        root_index: usize,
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
            let orig_name = leaf_name_of(&restore.original_path);
            let restore_folder_path = parent_dir_trimmed(&restore.original_path);
            let name = if planned.destination_name.is_empty() {
                &orig_name
            } else {
                &planned.destination_name
            };
            let source = make_shell_item(&restore.resulting_path);
            let restore_folder = make_shell_item(&restore_folder_path);
            let (Some(src_item), Some(dst_item)) = (source, restore_folder) else {
                let target_path =
                    join_win32_path(&strip_extended_length_prefix(&restore_folder_path), name);
                if (is_long_win32_path(&restore.resulting_path)
                    || is_long_win32_path(&restore_folder_path)
                    || is_long_win32_path(&target_path))
                    && path_exists_win32(&restore.resulting_path)
                    && path_exists_win32(&restore_folder_path)
                {
                    long_path_fallbacks.push(LongPathFallbackItem {
                        root_index: planned.restore_index,
                        source_path: restore.resulting_path.clone(),
                        destination_path: target_path,
                        replace_existing: planned.replaces_existing,
                    });
                    continue;
                }
                submission_failures.push(BridgeFileOpFailure {
                    path: restore.resulting_path.clone(),
                    hresult: hresult_from_win32(ERROR_FILE_NOT_FOUND.0),
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
                continue;
            };
            sink_ref.register_root(planned.restore_index, &src_item, planned.replaces_existing);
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
                        root_index: source_idx,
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

            sink_ref.register_root(source_idx, &src_item, replace);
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
            sink_ref.register_root(planned.restore_index, &rec_item, planned.replaces_existing);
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
    let mut fallback_completed_roots: Vec<CompletedRootRecord> = Vec::new();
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

            let res = match req.bridge.kind {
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
                _ => Err(ExtendedOpError::new(E_FAIL.0, &item.source_path)),
            };
            match res {
                Ok(()) => {
                    fallback_completed_count += 1;
                    let rev = ReversiblePath {
                        original_path: item.source_path.clone(),
                        resulting_path: item.destination_path.clone(),
                        shell_item_id: Vec::new(),
                    };
                    fallback_completed_paths.push(rev.clone());
                    fallback_completed_roots.push(CompletedRootRecord {
                        root_index: item.root_index,
                        path: rev,
                        replaces_existing: item.replace_existing,
                    });
                }
                Err(op_err) => {
                    if !is_requested_cancellation_failure(
                        op_err.hresult,
                        ctx.cancel_requested.load(Ordering::Acquire),
                    ) {
                        submission_failures.push(BridgeFileOpFailure {
                            path: if op_err.path.is_empty() {
                                item.source_path.clone()
                            } else {
                                op_err.path
                            },
                            hresult: op_err.hresult,
                            cleanup_hresult: S_OK.0,
                            details: String::new(),
                        });
                    }
                }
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

    let (mut failures, mut all_completed_paths, mut all_completed_roots, sink_completed) = {
        let mut st = sink_ref.state.lock();
        (
            std::mem::take(&mut st.failures),
            std::mem::take(&mut st.completed_paths),
            std::mem::take(&mut st.completed_roots),
            st.completed,
        )
    };
    failures.extend(submission_failures);
    all_completed_paths.extend(fallback_completed_paths);
    all_completed_roots.extend(fallback_completed_roots);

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

    let history_outcomes = if req.bridge.undo_token != 0 {
        let mut outcomes = all_retryable_outcomes(req);
        for rec in &all_completed_roots {
            if rec.root_index < outcomes.len() {
                outcomes[rec.root_index].outcome = HistoryItemOutcome::Committed {
                    resulting_path: rec.path.resulting_path.clone(),
                    shell_item_id: rec.path.shell_item_id.clone(),
                    replaced_existing: rec.replaces_existing,
                };
            }
        }
        outcomes
    } else {
        Vec::new()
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
    ctx.poster
        .post_with_outcomes(ev, reversible, history_outcomes);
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
    ctx.poster
        .post_with_outcomes(ev, None, all_retryable_outcomes(req));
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
        assert!(
            copy_tree_extended(
                &deep.to_string_lossy(),
                &dst_dir.to_string_lossy(),
                false,
                &cancel
            )
            .is_ok()
        );
        assert_eq!(
            std::fs::read(extended_length_path(&dst_file)).expect("read copied"),
            b"long-path-data"
        );
        assert!(delete_tree_extended(&dst_dir.to_string_lossy(), &cancel).is_ok());
        assert!(!Path::new(&extended_length_path(&dst_file)).exists());
    }

    struct FaultyDirEnum {
        inner: Box<dyn DirEnum>,
        fail_after: usize,
        seen: usize,
        err_code: u32,
    }

    impl DirEnum for FaultyDirEnum {
        fn next_entry(&mut self) -> std::result::Result<DirNext, u32> {
            match self.inner.next_entry()? {
                DirNext::End => Ok(DirNext::End),
                DirNext::Entry(name) => {
                    if name != "." && name != ".." {
                        if self.seen >= self.fail_after {
                            return Err(self.err_code);
                        }
                        self.seen += 1;
                    }
                    Ok(DirNext::Entry(name))
                }
            }
        }
    }

    type CleanupHook = Box<dyn Fn(&str, &str) + Send + Sync>;

    struct FaultInjectingExtendedFs {
        force_cross_device: bool,
        deny_first_read_suffix: Option<String>,
        fail_next_read_suffix: Option<(String, usize, u32)>,
        reparse_suffix: Option<String>,
        cancel_during_copy_suffix: Option<(String, Arc<AtomicBool>)>,
        before_cleanup: Option<CleanupHook>,
    }

    impl Default for FaultInjectingExtendedFs {
        fn default() -> Self {
            Self {
                force_cross_device: true,
                deny_first_read_suffix: None,
                fail_next_read_suffix: None,
                reparse_suffix: None,
                cancel_during_copy_suffix: None,
                before_cleanup: None,
            }
        }
    }

    impl ExtendedFsOps for FaultInjectingExtendedFs {
        fn get_file_attributes(&self, path_ext: &str) -> std::result::Result<u32, u32> {
            let mut attrs = Win32ExtendedFs.get_file_attributes(path_ext)?;
            if let Some(ref suf) = self.reparse_suffix
                && path_ext
                    .to_ascii_lowercase()
                    .ends_with(&suf.to_ascii_lowercase())
            {
                attrs |= FILE_ATTRIBUTE_REPARSE_POINT.0;
            }
            Ok(attrs)
        }

        fn open_dir_enum(&self, dir_ext: &str) -> std::result::Result<Box<dyn DirEnum>, u32> {
            if let Some(ref suf) = self.deny_first_read_suffix
                && dir_ext
                    .to_ascii_lowercase()
                    .ends_with(&suf.to_ascii_lowercase())
            {
                return Err(ERROR_ACCESS_DENIED.0);
            }
            let inner = Win32ExtendedFs.open_dir_enum(dir_ext)?;
            if let Some((ref suf, fail_after, code)) = self.fail_next_read_suffix
                && dir_ext
                    .to_ascii_lowercase()
                    .ends_with(&suf.to_ascii_lowercase())
            {
                return Ok(Box::new(FaultyDirEnum {
                    inner,
                    fail_after,
                    seen: 0,
                    err_code: code,
                }));
            }
            Ok(inner)
        }

        fn create_dir_all(&self, dir_ext: &str) -> i32 {
            Win32ExtendedFs.create_dir_all(dir_ext)
        }

        fn copy_file_and_identify(
            &self,
            src_ext: &str,
            dst_ext: &str,
            replace_existing: bool,
            cancelled: &AtomicBool,
        ) -> std::result::Result<CopiedFileIdentity, ExtendedOpError> {
            if let Some((ref suf, ref flag)) = self.cancel_during_copy_suffix
                && src_ext
                    .to_ascii_lowercase()
                    .ends_with(&suf.to_ascii_lowercase())
            {
                flag.store(true, Ordering::Release);
            }
            Win32ExtendedFs.copy_file_and_identify(src_ext, dst_ext, replace_existing, cancelled)
        }

        fn delete_verified_file(
            &self,
            src_ext: &str,
            expected: &CopiedFileIdentity,
        ) -> std::result::Result<(), ExtendedOpError> {
            Win32ExtendedFs.delete_verified_file(src_ext, expected)
        }

        fn delete_file(&self, path_ext: &str) -> i32 {
            Win32ExtendedFs.delete_file(path_ext)
        }

        fn remove_empty_dir(&self, dir_ext: &str) -> i32 {
            Win32ExtendedFs.remove_empty_dir(dir_ext)
        }

        fn move_file_ex(
            &self,
            src_ext: &str,
            dst_ext: &str,
            replace_existing: bool,
        ) -> std::result::Result<(), u32> {
            if self.force_cross_device {
                return Err(ERROR_NOT_SAME_DEVICE.0);
            }
            Win32ExtendedFs.move_file_ex(src_ext, dst_ext, replace_existing)
        }

        fn before_move_cleanup(&self, src_ext: &str, dst_ext: &str) {
            if let Some(ref hook) = self.before_cleanup {
                hook(src_ext, dst_ext);
            }
        }
    }

    #[test]
    fn long_path_faults_first_read_next_read_reparse_empty_and_cancel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_base = dir.path().join("x".repeat(120)).join("y".repeat(120));
        let src_root = long_base.join("src_tree");
        let nested_denied = src_root.join("locked_dir");
        let nested_ok = src_root.join("ok_dir");
        let nested_empty = src_root.join("empty_dir");
        let nested_junction = src_root.join("link_dir");
        let ext_denied = extended_length_path(&nested_denied.to_string_lossy());
        let ext_ok = extended_length_path(&nested_ok.to_string_lossy());
        let ext_empty = extended_length_path(&nested_empty.to_string_lossy());
        let ext_junction = extended_length_path(&nested_junction.to_string_lossy());
        std::fs::create_dir_all(&ext_denied).expect("mkdir denied");
        std::fs::create_dir_all(&ext_ok).expect("mkdir ok");
        std::fs::create_dir_all(&ext_empty).expect("mkdir empty");
        std::fs::create_dir_all(&ext_junction).expect("mkdir link");
        std::fs::write(format!(r"{ext_denied}\secret.txt"), b"SENTINEL_DENIED").expect("write");
        std::fs::write(format!(r"{ext_ok}\a.txt"), b"SENTINEL_A").expect("write");
        std::fs::write(format!(r"{ext_ok}\b.txt"), b"SENTINEL_B").expect("write");
        std::fs::write(format!(r"{ext_junction}\target.txt"), b"SENTINEL_LINK").expect("write");

        let cancel = AtomicBool::new(false);

        // 1. First-read denial during cross-device move preserves entire source tree & reports path.
        let dst1 = long_base.join("dst_denied");
        let fs_deny = FaultInjectingExtendedFs {
            deny_first_read_suffix: Some(r"\locked_dir".to_owned()),
            ..Default::default()
        };
        let err1 = move_extended_with_ops(
            &src_root.to_string_lossy(),
            &dst1.to_string_lossy(),
            false,
            &cancel,
            &fs_deny,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("first-read denial must fail move");
        assert_eq!(err1.hresult, hresult_from_win32(ERROR_ACCESS_DENIED.0));
        assert!(err1.path.ends_with(r"\locked_dir"), "path={}", err1.path);
        assert_eq!(
            std::fs::read(format!(r"{ext_denied}\secret.txt")).expect("secret intact"),
            b"SENTINEL_DENIED"
        );
        assert_eq!(
            std::fs::read(format!(r"{ext_ok}\a.txt")).expect("sibling intact"),
            b"SENTINEL_A"
        );
        // Same first-read denial propagates in delete_tree_extended_with_ops too.
        let del_err =
            delete_tree_extended_with_ops(&nested_denied.to_string_lossy(), &cancel, &fs_deny)
                .expect_err("first-read denial must fail delete");
        assert_eq!(del_err.hresult, hresult_from_win32(ERROR_ACCESS_DENIED.0));
        assert!(Path::new(&format!(r"{ext_denied}\secret.txt")).exists());

        // 2. Next-read failure mid-directory propagates in both copy and delete.
        let dst2 = long_base.join("dst_next_err");
        let fs_next = FaultInjectingExtendedFs {
            fail_next_read_suffix: Some((r"\ok_dir".to_owned(), 1, ERROR_ACCESS_DENIED.0)),
            ..Default::default()
        };
        let err2 = move_extended_with_ops(
            &src_root.to_string_lossy(),
            &dst2.to_string_lossy(),
            false,
            &cancel,
            &fs_next,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("next-read failure must fail move");
        assert_eq!(err2.hresult, hresult_from_win32(ERROR_ACCESS_DENIED.0));
        assert_eq!(
            std::fs::read(format!(r"{ext_ok}\b.txt")).expect("b intact"),
            b"SENTINEL_B"
        );
        // Also verify next-read failure propagates in delete_tree_extended_with_ops on an isolated dir.
        let del_next_dir = long_base.join("del_next_dir");
        let ext_del_next = extended_length_path(&del_next_dir.to_string_lossy());
        std::fs::create_dir_all(&ext_del_next).expect("mkdir del_next");
        std::fs::write(format!(r"{ext_del_next}\one.txt"), b"ONE").expect("write");
        std::fs::write(format!(r"{ext_del_next}\two.txt"), b"TWO").expect("write");
        let fs_del_next = FaultInjectingExtendedFs {
            fail_next_read_suffix: Some((r"\del_next_dir".to_owned(), 1, ERROR_ACCESS_DENIED.0)),
            ..Default::default()
        };
        let del_next_err =
            delete_tree_extended_with_ops(&del_next_dir.to_string_lossy(), &cancel, &fs_del_next)
                .expect_err("next-read failure must fail delete");
        assert_eq!(
            del_next_err.hresult,
            hresult_from_win32(ERROR_ACCESS_DENIED.0)
        );
        assert!(Path::new(&format!(r"{ext_del_next}\two.txt")).exists());

        // 3. Reparse directory rejected BEFORE creating destination; link and target stay intact.
        let dst3 = long_base.join("dst_reparse");
        let fs_reparse = FaultInjectingExtendedFs {
            reparse_suffix: Some(r"\link_dir".to_owned()),
            ..Default::default()
        };
        let err3 = move_extended_with_ops(
            &nested_junction.to_string_lossy(),
            &dst3.to_string_lossy(),
            false,
            &cancel,
            &fs_reparse,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("reparse point must be rejected");
        assert_eq!(err3.hresult, hresult_from_win32(ERROR_NOT_SUPPORTED.0));
        assert!(err3.path.ends_with(r"\link_dir"), "path={}", err3.path);
        assert!(
            !Path::new(&extended_length_path(&dst3.to_string_lossy())).exists(),
            "destination directory must NOT be created for unsupported link"
        );
        assert_eq!(
            std::fs::read(format!(r"{ext_junction}\target.txt")).expect("link target intact"),
            b"SENTINEL_LINK"
        );

        // 4. Valid empty directory moves cleanly across simulated device boundary.
        let dst_empty = long_base.join("dst_empty");
        let fs_plain = FaultInjectingExtendedFs::default();
        move_extended_with_ops(
            &nested_empty.to_string_lossy(),
            &dst_empty.to_string_lossy(),
            false,
            &cancel,
            &fs_plain,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect("valid empty directory must succeed");
        assert!(Path::new(&extended_length_path(&dst_empty.to_string_lossy())).is_dir());
        assert!(!Path::new(&ext_empty).exists());

        // 5. Cancellation during copy preserves source tree without running cleanup.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let dst_cancel = long_base.join("dst_cancel");
        let fs_cancel = FaultInjectingExtendedFs {
            cancel_during_copy_suffix: Some((r"\b.txt".to_owned(), Arc::clone(&cancel_flag))),
            ..Default::default()
        };
        let err_cancel = move_extended_with_ops(
            &nested_ok.to_string_lossy(),
            &dst_cancel.to_string_lossy(),
            false,
            &cancel_flag,
            &fs_cancel,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("cancelled move must fail");
        assert_eq!(err_cancel.hresult, hresult_from_win32(ERROR_CANCELLED.0));
        assert_eq!(
            std::fs::read(format!(r"{ext_ok}\a.txt")).expect("a preserved on cancel"),
            b"SENTINEL_A"
        );
        assert_eq!(
            std::fs::read(format!(r"{ext_ok}\b.txt")).expect("b preserved on cancel"),
            b"SENTINEL_B"
        );
    }

    #[test]
    fn long_path_cross_device_move_cleanup_preserves_late_addition_and_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_base = dir.path().join("m".repeat(120)).join("n".repeat(120));
        let src = long_base.join("race_src");
        let sub = src.join("sub");
        let ext_src = extended_length_path(&src.to_string_lossy());
        let ext_sub = extended_length_path(&sub.to_string_lossy());
        std::fs::create_dir_all(&ext_sub).expect("mkdir");
        let unchanged_path = format!(r"{ext_sub}\unchanged.txt");
        let modified_path = format!(r"{ext_sub}\modified.txt");
        let late_path = format!(r"{ext_sub}\late_arrival.txt");
        std::fs::write(&unchanged_path, b"ORIGINAL_UNCHANGED").expect("write");
        std::fs::write(&modified_path, b"BEFORE_12345").expect("write");

        let dst = long_base.join("race_dst");
        let modified_clone = modified_path.clone();
        let late_clone = late_path.clone();
        let fs_race = FaultInjectingExtendedFs {
            before_cleanup: Some(Box::new(move |_s, _d| {
                // Inject BOTH a late addition never copied AND a same-length in-place replacement
                // within the same timer tick.
                std::fs::write(&late_clone, b"LATE_UNCOPIED_SENTINEL").expect("late write");
                std::fs::write(&modified_clone, b"AFTER__99999").expect("replace write");
            })),
            ..Default::default()
        };

        let cancel = AtomicBool::new(false);
        let err = move_extended_with_ops(
            &src.to_string_lossy(),
            &dst.to_string_lossy(),
            false,
            &cancel,
            &fs_race,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("cleanup race must report incomplete cleanup");
        assert!(err.hresult < 0);

        // Destination received the snapshot of the copy phase.
        let ext_dst_sub = extended_length_path(&dst.join("sub").to_string_lossy());
        assert_eq!(
            std::fs::read(format!(r"{ext_dst_sub}\unchanged.txt")).expect("dst unchanged"),
            b"ORIGINAL_UNCHANGED"
        );
        assert_eq!(
            std::fs::read(format!(r"{ext_dst_sub}\modified.txt")).expect("dst before"),
            b"BEFORE_12345"
        );
        assert!(!Path::new(&format!(r"{ext_dst_sub}\late_arrival.txt")).exists());

        // Source retained BOTH the late-added file and the replaced file untouched;
        // only the verified unchanged file was cleaned up, and non-empty dirs stayed intact.
        assert!(!Path::new(&unchanged_path).exists());
        assert_eq!(
            std::fs::read(&late_path).expect("late file must remain intact"),
            b"LATE_UNCOPIED_SENTINEL"
        );
        assert_eq!(
            std::fs::read(&modified_path).expect("modified file must remain intact"),
            b"AFTER__99999"
        );
        assert!(Path::new(&ext_sub).is_dir());
        assert!(Path::new(&ext_src).is_dir());
    }

    #[test]
    fn long_path_wide_fallback_tree_manifest_memory_and_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_base = dir.path().join("w".repeat(115)).join("z".repeat(115));
        let src = long_base.join("wide_src");
        let ext_src = extended_length_path(&src.to_string_lossy());
        // 40 dirs x 25 files = 1,000 files in a >260-char path.
        for d in 0..40usize {
            let sub = format!(r"{ext_src}\bucket_{d:03}");
            std::fs::create_dir_all(&sub).expect("mkdir");
            for f in 0..25usize {
                std::fs::write(format!(r"{sub}\item_{f:03}.dat"), b"payload").expect("write");
            }
        }

        let cancel = AtomicBool::new(false);
        let fs_cross = FaultInjectingExtendedFs::default();

        // Tight manifest cap stops safely before cleanup and preserves all source files.
        let dst_capped = long_base.join("wide_dst_capped");
        let cap_err = move_extended_with_ops(
            &src.to_string_lossy(),
            &dst_capped.to_string_lossy(),
            false,
            &cancel,
            &fs_cross,
            4096,
        )
        .expect_err("tight manifest budget must abort before cleanup");
        assert_eq!(
            cap_err.hresult,
            hresult_from_win32(ERROR_NOT_ENOUGH_MEMORY.0)
        );
        assert!(Path::new(&format!(r"{ext_src}\bucket_000\item_000.dat")).exists());

        // Normal cap succeeds and keeps manifest overhead compact (< 256 KiB for 1,000 long-path files).
        let dst_ok = long_base.join("wide_dst_ok");
        let manifest = move_extended_with_ops(
            &src.to_string_lossy(),
            &dst_ok.to_string_lossy(),
            false,
            &cancel,
            &fs_cross,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect("wide fallback move must succeed")
        .expect("cross-device manifest returned");
        assert_eq!(manifest.dirs.len(), 41);
        assert_eq!(manifest.files.len(), 1000);
        let bytes = manifest.estimated_memory_bytes();
        println!(
            "MEASURE change=protect-file-transfer-and-history dirs={} files={} manifest_bytes={bytes} bytes_per_file={:.1}",
            manifest.dirs.len(),
            manifest.files.len(),
            bytes as f64 / manifest.files.len() as f64
        );
        assert!(
            bytes < 256 * 1024,
            "compact manifest unexpectedly large: {bytes} bytes for 1000 files"
        );
        assert!(!Path::new(&ext_src).exists());
        assert!(
            Path::new(&extended_length_path(
                &dst_ok
                    .join("bucket_039")
                    .join("item_024.dat")
                    .to_string_lossy()
            ))
            .exists()
        );
    }

    #[test]
    fn shell_terminal_status_surfaces_irreversible_subset() {
        let mut ev = empty_event(BridgeFileOpEventKind::Completed, BridgeFileOpKind::Move);
        ev.completed = 2;
        ev.total = 2;
        let reconcile = HistoryReconcileResult {
            consumed: true,
            committed_inverse_count: 1,
            retryable_count: 0,
            irreversible_count: 1,
            irreversible_paths: vec![r"C:\Dir\replaced.txt".to_owned()],
        };
        let caption = format_file_op_terminal_status(&ev, &reconcile);
        assert!(caption.contains("Moved 2 items"), "caption={caption}");
        assert!(
            caption.contains("1 item cannot be reversed"),
            "caption={caption}"
        );
    }
}
