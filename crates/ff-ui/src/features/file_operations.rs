//! Dedicated STA COM `FileOperations` worker (`CLSID_FileOperation` +
//! `IFileOperationProgressSink`), `PreMutationHook`, two-phase replacement
//! safety, long-path fallbacks, `MoveFileExW(..., 0)` non-replacing rename,
//! two-phase `.ff_batch_<pid>_<seq>.tmp` `BatchRename` with swap/chain
//! rollback, `RestartManagerAttribution`, and `OperationHistory` Undo/Redo
//! (`FileOperations.*`).

use crate::app_messages::{
    K_WM_APP_FILE_OPERATION_AVAILABILITY, K_WM_APP_FILE_OPERATION_CONFLICT,
    K_WM_APP_FILE_OPERATION_EVENT, K_WM_APP_FILE_OPERATION_REQUEST,
};
use std::collections::{BTreeSet, VecDeque};
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ff_protocol::windows_path::{
    case_insensitive_path_less, strip_windows_path_prefix, windows_path_equal,
};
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
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{
    E_ACCESSDENIED, E_FAIL, E_UNEXPECTED, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BUSY,
    ERROR_CANCELLED, ERROR_CANNOT_MAKE, ERROR_DIR_NOT_EMPTY, ERROR_DISK_FULL, ERROR_FILE_EXISTS,
    ERROR_FILE_NOT_FOUND, ERROR_FILENAME_EXCED_RANGE, ERROR_HANDLE_DISK_FULL, ERROR_HANDLE_EOF,
    ERROR_INVALID_FUNCTION, ERROR_INVALID_LEVEL, ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER,
    ERROR_LOCK_VIOLATION, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, ERROR_NOT_ENOUGH_MEMORY,
    ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED, ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND,
    ERROR_SHARING_VIOLATION, ERROR_TOO_MANY_OPEN_FILES, FILETIME, GENERIC_READ, GENERIC_WRITE,
    GetLastError, HANDLE, HGLOBAL, HWND, INVALID_HANDLE_VALUE, LPARAM, MAX_PATH, S_OK, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE, DeleteFileW,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_BASIC_INFO,
    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_FLAGS_AND_ATTRIBUTES, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_RENAME_INFO_0, FILE_SHARE_DELETE, FILE_SHARE_MODE,
    FILE_SHARE_NONE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STREAM_INFO, FILE_WRITE_ATTRIBUTES,
    FIND_FIRST_EX_LARGE_FETCH, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx,
    FileRenameInfo, FileStreamInfo, FindClose, FindExInfoBasic, FindExSearchNameMatch,
    FindFirstFileExW, FindNextFileW, GetFileAttributesW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFullPathNameW, GetVolumeInformationByHandleW,
    INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING, MoveFileExW, OPEN_EXISTING,
    RemoveDirectoryW, SetFileInformationByHandle, WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistStream, IStream,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, GetCurrentThreadId, INFINITE, SetEvent,
};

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
    COPYENGINE_E_SHARING_VIOLATION_DEST, COPYENGINE_E_SHARING_VIOLATION_SRC, FOF_ALLOWUNDO,
    FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_RENAMEONCOLLISION, FOF_SILENT, FOF_WANTNUKEWARNING,
    FOFX_ADDUNDORECORD, FOFX_RECYCLEONDELETE, FileOperation, GPFIDL_DEFAULT, IFileOperation,
    IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem, IShellLinkW,
    SHCreateItemFromIDList, SHCreateItemFromParsingName, SHGetIDListFromObject,
    SHGetPathFromIDListEx, SICHINT_CANONICAL, SIGDN_FILESYSPATH, ShellLink,
    TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
    PostMessageW, PostThreadMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT, WM_USER,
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

const K_PROGRESS_POST_INTERVAL: Duration = Duration::from_millis(34);
const K_DEFAULT_MAX_QUEUED_FILE_OPS: usize = 256;
const K_WORKER_RETRY_POLL_MS: u32 = 25;

const K_COPYENGINE_E_SHARING_VIOLATION_SRC: i32 = COPYENGINE_E_SHARING_VIOLATION_SRC.0;
const K_COPYENGINE_E_SHARING_VIOLATION_DEST: i32 = COPYENGINE_E_SHARING_VIOLATION_DEST.0;

const fn hresult_from_win32(err: u32) -> i32 {
    if err == 0 {
        0
    } else {
        ((err & 0x0000_FFFF) | (7 << 16) | 0x8000_0000) as i32
    }
}

/// Full event payload posted (`Box::into_raw`) to `event_window` on
/// `K_WM_APP_FILE_OPERATION_EVENT` (includes `operation_id`, `reversible_operation`,
/// and per-root `history_outcomes` for idempotent Undo/Redo reconciliation).
#[derive(Debug, Clone, PartialEq)]
pub struct FileOpPostedEvent {
    pub operation_id: u64,
    pub bridge: BridgeFileOpEvent,
    pub reversible_operation: Option<ReversibleOperation>,
    pub history_outcomes: Vec<HistoryRootOutcome>,
}

#[doc(hidden)]
pub type BatchRenamePhase1Hook = Arc<dyn Fn(&[(String, String, String)]) + Send + Sync>;
#[doc(hidden)]
pub type BatchRenamePhase2Hook = Arc<dyn Fn(usize, &str, &str, &str) + Send + Sync>;
#[doc(hidden)]
pub type BatchRenameUncommitHook = Arc<dyn Fn(usize, &str, &str) -> Option<i32> + Send + Sync>;

/// Deterministic fault-injection hooks for `FileOperations` integration & unit tests.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct FileOpsTestHooks {
    pub com_init_error: Option<i32>,
    pub fail_worker_wakes: Option<Arc<AtomicU32>>,
    pub fail_terminal_posts: Option<Arc<AtomicU32>>,
    pub max_queued_override: Option<usize>,
    pub after_batch_rename_phase1: Option<BatchRenamePhase1Hook>,
    pub after_batch_rename_phase2_commit: Option<BatchRenamePhase2Hook>,
    pub before_batch_rename_uncommit: Option<BatchRenameUncommitHook>,
    /// Number of upcoming requests that panic inside the worker.
    pub panic_in_requests: Option<Arc<AtomicU32>>,
}

/// Internal request queued onto the STA worker.
#[derive(Debug, Clone)]
struct QueuedRequest {
    operation_id: u64,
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
            operation_id: 0,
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

/// `true` when a failure is an actual error. With its error dialogs off, the Shell reports a
/// phase as aborted for any failed item, so an abort alone does not mean the user cancelled.
fn has_real_failure(failures: &[BridgeFileOpFailure]) -> bool {
    failures
        .iter()
        .any(|f| !is_requested_cancellation_failure(f.hresult, true))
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
    strip_windows_path_prefix(&norm_dst, &prefix).is_some_and(|rest| !rest.is_empty())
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

/// `true` when the ordinary Win32 form of `path` names a different object: Windows drops a
/// trailing period or space, and turns names such as `NUL` into a device. Only the
/// extended-length form reaches such an entry.
pub(crate) fn win32_form_names_another_object(path: &str) -> bool {
    let clean = strip_extended_length_prefix(path);
    if extended_length_path(&clean) == clean {
        return false; // Not a full drive or share path, so it has no extended-length form.
    }
    if clean
        .split('\\')
        .any(|part| part.ends_with(['.', ' ']) && part != "." && part != "..")
    {
        return true;
    }
    let clean_w = to_wide_null(&clean);
    let mut full = [0u16; 16];
    // SAFETY: `clean_w` is NUL-terminated and `full` is a writable buffer of the passed length.
    // A result that does not fit leaves `full` unused, and a device path always fits.
    let len = unsafe { GetFullPathNameW(PCWSTR(clean_w.as_ptr()), Some(&mut full), None) } as usize;
    len < full.len() && String::from_utf16_lossy(&full[..len]).starts_with(r"\\.\")
}

/// `path` as it is handed to another program. A name that Windows would change is given in the
/// extended-length form: that either reaches exactly this item or is refused, but never means
/// another one.
pub(crate) fn path_for_other_programs(path: &str) -> String {
    if win32_form_names_another_object(path) {
        extended_length_path(path)
    } else {
        path.to_owned()
    }
}

/// `true` when the Shell cannot be trusted with `path`: it is too long for it, or the Shell
/// would act on another object.
fn needs_extended_path(path: &str) -> bool {
    is_long_win32_path(path) || win32_form_names_another_object(path)
}

const K_RECYCLE_NAME_REFUSED: &str = "The Recycle Bin cannot take an item whose path has a name ending in a period or space, or a name reserved by Windows. Rename it first, or delete it permanently.";
const K_NO_RECYCLE_BIN: &str = "There is no Recycle Bin for this location, or it is turned off, so the item was not deleted. Delete it permanently if you do not need it.";
const K_LINK_NAME_REFUSED: &str = "A shortcut cannot point to a path with a name ending in a period or space, or a name reserved by Windows.";

fn make_shell_item(path: &str) -> Option<IShellItem> {
    if path.is_empty() || win32_form_names_another_object(path) {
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

const K_LEFT_RECYCLE_BIN: &str = "No longer in the Recycle Bin";

/// Whether a recycled item has certainly left the Recycle Bin of a drive that is still there.
fn recycled_item_is_gone(pidl_bytes: &[u8]) -> bool {
    recycled_path_is_gone(&get_path_from_idlist_bytes(pidl_bytes))
}

fn recycled_path_is_gone(path: &str) -> bool {
    let mut parts = path.split('\\');
    let (Some(drive), Some(bin)) = (parts.next(), parts.next()) else {
        return false;
    };
    if !bin.eq_ignore_ascii_case("$Recycle.Bin") || !path_exists_win32(&format!("{drive}\\")) {
        return false;
    }
    matches!(
        Win32ExtendedFs.get_file_attributes(&extended_length_path(path)),
        Err(err) if err == ERROR_FILE_NOT_FOUND.0 || err == ERROR_PATH_NOT_FOUND.0
    )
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
const K_FILE_NAMED_STREAMS: u32 = 0x0004_0000;
const K_FILE_DISPOSITION_DO_NOT_DELETE: u32 = 0x0000_0000;
/// `FILE_DISPOSITION_FLAG_DELETE | _POSIX_SEMANTICS | _IGNORE_READONLY_ATTRIBUTE`.
const K_FILE_DISPOSITION_DELETE_VERIFIED: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0010;
/// Named streams guarded per file or directory side while its original is being removed. Items
/// beyond this budget are refused before copying so evidence never depends on closed handles.
const K_MAX_GUARDED_NAMED_STREAMS: usize = 128;
const K_STREAM_INFO_INITIAL_BYTES: usize = 4 * 1024;
const K_STREAM_INFO_MAX_BYTES: usize = 4 * 1024 * 1024;
const K_STAGE_PREFIX: &str = ".ff_stage_";
/// Name an approved destination holds between being set aside and the publication that replaces it.
const K_PRIOR_PREFIX: &str = ".ff_prior_";

static K_EXTENDED_STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtendedOpError {
    hresult: i32,
    cleanup_hresult: i32,
    path: String,
    details: String,
    extra_failures: Vec<BridgeFileOpFailure>,
}

impl ExtendedOpError {
    fn add_note(&mut self, note: &str) {
        if self.details.is_empty() {
            self.details = note.to_owned();
        } else {
            self.details = format!("{}; {note}", self.details);
        }
    }

    fn into_failure(self) -> BridgeFileOpFailure {
        BridgeFileOpFailure {
            path: self.path,
            hresult: self.hresult,
            cleanup_hresult: self.cleanup_hresult,
            details: self.details,
        }
    }

    fn new(hresult: i32, path: &str) -> Self {
        Self {
            hresult,
            cleanup_hresult: S_OK.0,
            path: strip_extended_length_prefix(path),
            details: String::new(),
            extra_failures: Vec::new(),
        }
    }

    fn with_details(hresult: i32, cleanup_hresult: i32, path: &str, details: String) -> Self {
        Self {
            hresult,
            cleanup_hresult,
            path: strip_extended_length_prefix(path),
            details,
            extra_failures: Vec::new(),
        }
    }
}

/// Bounded per-worker scratch buffers reused across all files in an extended fallback transfer.
struct TransferScratch {
    copy_buf: Vec<u8>,
    stream_info_buf: Vec<u8>,
    #[cfg(test)]
    buffer_allocs: u64,
    #[cfg(test)]
    bytes_checksummed: u64,
    #[cfg(test)]
    bytes_reread: u64,
    /// Largest number of file, directory and stream handles pinned at one removal.
    #[cfg(test)]
    peak_guard_handles: usize,
}

impl TransferScratch {
    fn new() -> Self {
        Self {
            copy_buf: Vec::new(),
            stream_info_buf: Vec::new(),
            #[cfg(test)]
            buffer_allocs: 0,
            #[cfg(test)]
            bytes_checksummed: 0,
            #[cfg(test)]
            bytes_reread: 0,
            #[cfg(test)]
            peak_guard_handles: 0,
        }
    }

    fn copy_buffer(&mut self) -> &mut [u8] {
        if self.copy_buf.is_empty() {
            #[cfg(test)]
            {
                self.buffer_allocs += 1;
            }
            self.copy_buf.resize(K_EXTENDED_COPY_BUFFER_BYTES, 0);
        }
        &mut self.copy_buf
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn note_guard_handles(&mut self, _held: usize) {
        #[cfg(test)]
        {
            self.peak_guard_handles = self.peak_guard_handles.max(_held);
        }
    }

    fn stream_info_buffer(&mut self, min_bytes: usize) -> &mut [u8] {
        let target = min_bytes.max(K_STREAM_INFO_INITIAL_BYTES);
        if self.stream_info_buf.len() < target {
            self.stream_info_buf.resize(target, 0);
        }
        &mut self.stream_info_buf
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NamedStreamSpec {
    /// Win32 stream suffix including leading colon and type, e.g. `:secret:$DATA`.
    name: String,
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CopiedStreamIdentity {
    name: Box<str>,
    size: u64,
    content_hash: u64,
    hash_valid: bool,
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
    hash_valid: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CopiedFilePair {
    src: CopiedFileIdentity,
    dst: CopiedFileIdentity,
    named_streams: Vec<CopiedStreamIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ApprovedTargetSnapshot {
    volume_serial: u32,
    file_index_high: u32,
    file_index_low: u32,
    file_size: u64,
    last_write_time: u64,
    change_time: i64,
    change_time_valid: bool,
    file_attributes: u32,
    content_hash: u64,
    hash_valid: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovedTargetState {
    Absent,
    Existing(ApprovedTargetSnapshot),
}

#[derive(Debug, Clone)]
struct CopiedFileEntry {
    parent_dir_idx: Option<u32>,
    name_or_src_path: Box<str>,
    dst_full_path: Option<Box<str>>,
    src_identity: CopiedFileIdentity,
    dst_identity: CopiedFileIdentity,
    named_streams: Vec<CopiedStreamIdentity>,
}

/// Stable identity of a directory. Timestamps are excluded because copying and cleaning up
/// children legitimately changes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirectoryIdentity {
    volume_serial: u32,
    file_index_high: u32,
    file_index_low: u32,
    creation_time: u64,
}

/// Evidence recorded while a directory pair was held open during the copy phase.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CopiedDirPair {
    src: DirectoryIdentity,
    dst: DirectoryIdentity,
    named_streams: Vec<CopiedStreamIdentity>,
}

#[derive(Debug, Clone)]
struct CopiedDirEntry {
    src_ext: String,
    dst_ext: String,
    pair: CopiedDirPair,
}

fn stream_identity_bytes(streams: &[CopiedStreamIdentity]) -> usize {
    streams
        .iter()
        .map(|s| std::mem::size_of::<CopiedStreamIdentity>() + s.name.len())
        .sum()
}

#[derive(Debug, Clone)]
struct CopyManifest {
    dirs: Vec<CopiedDirEntry>,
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

    fn push_dir(
        &mut self,
        src_dir_ext: String,
        dst_dir_ext: String,
        pair: CopiedDirPair,
    ) -> std::result::Result<u32, ExtendedOpError> {
        let add = std::mem::size_of::<CopiedDirEntry>()
            + src_dir_ext.capacity()
            + dst_dir_ext.capacity()
            + stream_identity_bytes(&pair.named_streams);
        if self.estimated_bytes.saturating_add(add) > self.max_bytes {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_NOT_ENOUGH_MEMORY.0),
                &src_dir_ext,
            ));
        }
        let idx = u32::try_from(self.dirs.len()).map_err(|_| {
            ExtendedOpError::new(hresult_from_win32(ERROR_NOT_ENOUGH_MEMORY.0), &src_dir_ext)
        })?;
        self.dirs.push(CopiedDirEntry {
            src_ext: src_dir_ext,
            dst_ext: dst_dir_ext,
            pair,
        });
        self.estimated_bytes += add;
        Ok(idx)
    }

    fn push_file(
        &mut self,
        parent_dir_idx: Option<u32>,
        name_or_src_path: &str,
        dst_full_path: Option<&str>,
        pair: CopiedFilePair,
    ) -> std::result::Result<(), ExtendedOpError> {
        let boxed_name: Box<str> = name_or_src_path.into();
        let boxed_dst: Option<Box<str>> = dst_full_path.map(Into::into);
        let stream_bytes = stream_identity_bytes(&pair.named_streams);
        let add = std::mem::size_of::<CopiedFileEntry>()
            + boxed_name.len()
            + boxed_dst.as_ref().map_or(0, |d| d.len())
            + stream_bytes;
        if self.estimated_bytes.saturating_add(add) > self.max_bytes {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_NOT_ENOUGH_MEMORY.0),
                name_or_src_path,
            ));
        }
        self.files.push(CopiedFileEntry {
            parent_dir_idx,
            name_or_src_path: boxed_name,
            dst_full_path: boxed_dst,
            src_identity: pair.src,
            dst_identity: pair.dst,
            named_streams: pair.named_streams,
        });
        self.estimated_bytes += add;
        Ok(())
    }

    fn resolve_file_paths(&self, entry: &CopiedFileEntry) -> (String, String) {
        match entry.parent_dir_idx {
            Some(idx) => {
                let dir = &self.dirs[idx as usize];
                (
                    join_win32_path(&dir.src_ext, &entry.name_or_src_path),
                    join_win32_path(&dir.dst_ext, &entry.name_or_src_path),
                )
            }
            None => (
                entry.name_or_src_path.to_string(),
                entry
                    .dst_full_path
                    .as_deref()
                    .unwrap_or_default()
                    .to_owned(),
            ),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BasicInfoPurpose {
    /// Every timestamp plus attributes on the staged file.
    PublishAll,
    /// Last-write time and attributes only, once the backend refused the full set.
    PublishRequired,
    /// Clears read-only on a verified original for backends without a read-only aware unlink.
    ClearReadOnly,
    /// Puts the original attributes back after a refused unlink.
    RestoreAttributes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposition {
    /// Atomic unlink on close that ignores the read-only attribute.
    DeleteVerified,
    /// Plain delete-on-close for backends without the extended information class.
    DeleteClassic,
    /// Withdraws a pending unlink before the handle closes.
    Keep { extended: bool },
}

trait ExtendedFsOps {
    fn get_file_attributes(&self, path_ext: &str) -> std::result::Result<u32, u32>;
    fn open_dir_enum(&self, dir_ext: &str) -> std::result::Result<Box<dyn DirEnum>, u32>;
    fn create_dir_all(&self, dir_ext: &str) -> i32;
    fn destination_supports_named_streams(
        &self,
        _dst_ext: &str,
        stage_handle: HANDLE,
    ) -> std::result::Result<bool, u32> {
        query_volume_supports_named_streams(stage_handle)
    }
    fn write_staged_chunk(
        &self,
        stage_handle: HANDLE,
        _dst_ext: &str,
        _stage_ext: &str,
        chunk: &[u8],
    ) -> std::result::Result<u32, u32> {
        write_file_chunk_win32(stage_handle, chunk)
    }
    fn before_publish_staged(&self, _src_ext: &str, _dst_ext: &str, _stage_ext: &str) {}
    /// Diagnostic barrier after the approved occupant was validated and before the name exchange.
    fn before_publish_commit(&self, _src_ext: &str, _dst_ext: &str) {}
    /// Diagnostic barrier while the approved occupant is set aside and its name is vacant.
    fn before_publish_into_vacancy(&self, _dst_ext: &str) {}
    fn enumerate_streams(
        &self,
        _path_ext: &str,
        handle: HANDLE,
        scratch: &mut TransferScratch,
    ) -> std::result::Result<Vec<NamedStreamSpec>, u32> {
        enumerate_named_streams(handle, scratch)
    }
    fn set_basic_info(
        &self,
        handle: HANDLE,
        info: &FILE_BASIC_INFO,
        _purpose: BasicInfoPurpose,
    ) -> std::result::Result<(), u32> {
        set_handle_basic_info(handle, info)
    }
    fn set_disposition(
        &self,
        handle: HANDLE,
        _path_ext: &str,
        disposition: Disposition,
    ) -> std::result::Result<(), u32> {
        set_handle_disposition(handle, disposition)
    }
    /// Gives the staged file its final name. Never replaces an existing occupant.
    fn publish_staged(&self, stage_handle: HANDLE, dst_ext: &str) -> std::result::Result<(), u32> {
        rename_open_handle(stage_handle, dst_ext)
    }
    /// Diagnostic barrier after both sides were verified and before the source is unlinked.
    fn before_unlink_verified(&self, _src_ext: &str, _dst_ext: &str) {}
    fn mark_staging_for_cleanup(
        &self,
        stage_handle: HANDLE,
        _stage_ext: &str,
    ) -> std::result::Result<(), u32> {
        mark_handle_for_deletion(stage_handle)
    }
    fn copy_file_and_identify(
        &self,
        src_ext: &str,
        dst_ext: &str,
        replace_existing: bool,
        need_manifest: bool,
        cancelled: &AtomicBool,
        scratch: &mut TransferScratch,
    ) -> std::result::Result<CopiedFilePair, ExtendedOpError>;
    fn delete_verified_file(
        &self,
        src_ext: &str,
        dst_ext: &str,
        expected_src: &CopiedFileIdentity,
        expected_dst: &CopiedFileIdentity,
        expected_streams: &[CopiedStreamIdentity],
        scratch: &mut TransferScratch,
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

fn filetime_to_i64(ft: FILETIME) -> i64 {
    filetime_to_u64(ft) as i64
}

fn write_file_chunk_win32(handle: HANDLE, chunk: &[u8]) -> std::result::Result<u32, u32> {
    let mut written = 0u32;
    // SAFETY: Writing slice bytes to open file handle.
    let ok = unsafe {
        WriteFile(
            handle,
            chunk.as_ptr(),
            chunk.len() as u32,
            &raw mut written,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || written == 0 {
        // SAFETY: Capturing immediate Win32 error.
        let err = unsafe { GetLastError().0 };
        Err(if err == 0 { ERROR_DISK_FULL.0 } else { err })
    } else {
        Ok(written)
    }
}

fn query_volume_supports_named_streams(handle: HANDLE) -> std::result::Result<bool, u32> {
    let mut fs_flags = 0u32;
    // SAFETY: Querying volume capability flags on an open file handle.
    if unsafe {
        GetVolumeInformationByHandleW(handle, None, None, None, Some(&raw mut fs_flags), None)
            .is_ok()
    } {
        Ok((fs_flags & K_FILE_NAMED_STREAMS) != 0)
    } else {
        // SAFETY: Capturing immediate Win32 error.
        Err(unsafe { GetLastError().0 })
    }
}

fn enumerate_named_streams(
    handle: HANDLE,
    scratch: &mut TransferScratch,
) -> std::result::Result<Vec<NamedStreamSpec>, u32> {
    let mut cap = scratch
        .stream_info_buf
        .len()
        .max(K_STREAM_INFO_INITIAL_BYTES);
    loop {
        let buf = scratch.stream_info_buffer(cap);
        let init_clear = std::mem::size_of::<FILE_STREAM_INFO>().min(buf.len());
        buf[..init_clear].fill(0);
        // SAFETY: Querying `FileStreamInfo` on the open handle into a valid scratch buffer.
        let res = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileStreamInfo,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
            )
        };
        match res {
            Ok(()) => break,
            Err(_) => {
                // SAFETY: Capturing immediate Win32 error.
                let err = unsafe { GetLastError().0 };
                if err == ERROR_MORE_DATA.0 {
                    if cap >= K_STREAM_INFO_MAX_BYTES {
                        return Err(ERROR_NOT_ENOUGH_MEMORY.0);
                    }
                    cap = (cap * 2).min(K_STREAM_INFO_MAX_BYTES);
                    continue;
                }
                if err == ERROR_HANDLE_EOF.0 {
                    return Ok(Vec::new());
                }
                if err == ERROR_INVALID_FUNCTION.0
                    || err == ERROR_NOT_SUPPORTED.0
                    || err == ERROR_INVALID_PARAMETER.0
                {
                    return match query_volume_supports_named_streams(handle) {
                        Ok(false) => Ok(Vec::new()),
                        Ok(true) | Err(_) => Err(ERROR_NOT_SUPPORTED.0),
                    };
                }
                return Err(err);
            }
        }
    }

    let buf = &scratch.stream_info_buf;
    let name_field_offset = std::mem::offset_of!(FILE_STREAM_INFO, StreamName);
    let mut offset = 0usize;
    let mut streams = Vec::new();
    while offset + name_field_offset <= buf.len() {
        // SAFETY: `offset + size_of::<FILE_STREAM_INFO>()` may exceed `buf.len()` only in the
        // trailing `StreamName` array, so we read the fixed fields individually via unaligned reads.
        let (next_entry_offset, name_len_bytes, stream_size) = unsafe {
            let base = buf.as_ptr().add(offset);
            let next = std::ptr::read_unaligned(base.cast::<u32>());
            let name_len = std::ptr::read_unaligned(base.add(4).cast::<u32>());
            let size = std::ptr::read_unaligned(base.add(8).cast::<i64>());
            (next, name_len, size)
        };
        if name_len_bytes == 0 {
            break;
        }
        let name_bytes = name_len_bytes as usize;
        if !name_bytes.is_multiple_of(2) || offset + name_field_offset + name_bytes > buf.len() {
            return Err(ERROR_NOT_SUPPORTED.0);
        }
        if stream_size < 0 {
            return Err(ERROR_NOT_SUPPORTED.0);
        }
        let unit_count = name_bytes / 2;
        let mut units = Vec::with_capacity(unit_count);
        for i in 0..unit_count {
            // SAFETY: Bounds checked above (`offset + name_field_offset + name_bytes <= buf.len()`).
            let unit = unsafe {
                std::ptr::read_unaligned(
                    buf.as_ptr()
                        .add(offset + name_field_offset + i * 2)
                        .cast::<u16>(),
                )
            };
            units.push(unit);
        }
        let name = String::from_utf16(&units).map_err(|_| ERROR_NOT_SUPPORTED.0)?;
        if !name.eq_ignore_ascii_case("::$DATA") {
            let is_named_data = name.starts_with(':')
                && name.len() > ":$DATA".len() + 1
                && name[name.len() - ":$DATA".len()..].eq_ignore_ascii_case(":$DATA");
            if !is_named_data {
                return Err(ERROR_NOT_SUPPORTED.0);
            }
            streams.push(NamedStreamSpec {
                name,
                size: stream_size as u64,
            });
        }
        if next_entry_offset == 0 {
            break;
        }
        let Some(next_off) = offset.checked_add(next_entry_offset as usize) else {
            return Err(ERROR_NOT_SUPPORTED.0);
        };
        if next_off <= offset {
            return Err(ERROR_NOT_SUPPORTED.0);
        }
        offset = next_off;
    }

    streams.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    Ok(streams)
}

/// Renames the open file to `dst_ext`, failing when any occupant already holds that name.
fn rename_open_handle(handle: HANDLE, dst_ext: &str) -> std::result::Result<(), u32> {
    let name_units: Vec<u16> = dst_ext.encode_utf16().collect();
    if name_units.is_empty() {
        return Err(ERROR_INVALID_NAME.0);
    }
    let header_bytes = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let name_bytes = name_units.len() * std::mem::size_of::<u16>();
    let total_bytes = header_bytes + name_bytes + std::mem::size_of::<u16>();
    let qwords = total_bytes.div_ceil(std::mem::size_of::<u64>());
    let mut storage = vec![0u64; qwords];

    // SAFETY: `storage` is 8-byte aligned and large enough for `FILE_RENAME_INFO` plus `name_units` + NUL.
    unsafe {
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*info).Anonymous = FILE_RENAME_INFO_0 { ReplaceIfExists: 0 };
        (*info).RootDirectory = HANDLE::default();
        (*info).FileNameLength = name_bytes as u32;
        let dst_name = storage
            .as_mut_ptr()
            .cast::<u8>()
            .add(header_bytes)
            .cast::<u16>();
        std::ptr::copy_nonoverlapping(name_units.as_ptr(), dst_name, name_units.len());

        if SetFileInformationByHandle(
            handle,
            FileRenameInfo,
            storage.as_ptr().cast::<c_void>(),
            total_bytes as u32,
        )
        .is_ok()
        {
            Ok(())
        } else {
            Err(GetLastError().0)
        }
    }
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

fn approved_target_matches(
    info: &BY_HANDLE_FILE_INFORMATION,
    basic: Option<&FILE_BASIC_INFO>,
    expected: &ApprovedTargetSnapshot,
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
        || info.dwFileAttributes != expected.file_attributes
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

fn hash_open_file_handle(
    handle: HANDLE,
    expected_size: u64,
    scratch: &mut TransferScratch,
) -> std::result::Result<u64, u32> {
    let mut hash = K_FNV1A_OFFSET_BASIS;
    let mut total = 0u64;
    loop {
        let mut read = 0u32;
        let read_ok = {
            let buf = scratch.copy_buffer();
            // SAFETY: Reading from open file handle into valid reusable buffer.
            unsafe {
                ReadFile(
                    handle.0,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf.len() as u32,
                    &raw mut read,
                    std::ptr::null_mut(),
                )
            }
        };
        if read_ok == 0 {
            // SAFETY: Capturing immediate Win32 error.
            return Err(unsafe { GetLastError().0 });
        }
        if read == 0 {
            break;
        }
        #[cfg(test)]
        {
            scratch.bytes_reread += u64::from(read);
            scratch.bytes_checksummed += u64::from(read);
        }
        total = total.saturating_add(u64::from(read));
        if total > expected_size {
            return Err(ERROR_OPERATION_ABORTED.0);
        }
        hash = fnv1a_update(hash, &scratch.copy_buf[..read as usize]);
    }
    if total != expected_size {
        return Err(ERROR_OPERATION_ABORTED.0);
    }
    Ok(hash)
}

fn set_handle_basic_info(handle: HANDLE, info: &FILE_BASIC_INFO) -> std::result::Result<(), u32> {
    // SAFETY: `handle` has `FILE_WRITE_ATTRIBUTES` access and `info` is valid for its full size.
    if unsafe {
        SetFileInformationByHandle(
            handle,
            FileBasicInfo,
            std::ptr::from_ref(info).cast::<c_void>(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
        .is_ok()
    } {
        Ok(())
    } else {
        // SAFETY: Capturing immediate Win32 error.
        Err(unsafe { GetLastError().0 })
    }
}

fn set_handle_disposition(
    handle: HANDLE,
    disposition: Disposition,
) -> std::result::Result<(), u32> {
    let extended_flags = match disposition {
        Disposition::DeleteVerified => Some(K_FILE_DISPOSITION_DELETE_VERIFIED),
        Disposition::Keep { extended: true } => Some(K_FILE_DISPOSITION_DO_NOT_DELETE),
        Disposition::DeleteClassic | Disposition::Keep { extended: false } => None,
    };
    let applied = if let Some(flags) = extended_flags {
        // SAFETY: `FILE_DISPOSITION_INFO_EX` is a single `u32` flags field, `handle` has `DELETE`.
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfoEx,
                (&raw const flags).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
        }
    } else {
        let info = FILE_DISPOSITION_INFO {
            DeleteFile: (disposition == Disposition::DeleteClassic).into(),
        };
        // SAFETY: `handle` was opened with `DELETE` access and `info` is valid stack storage.
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                (&raw const info).cast::<c_void>(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
            .is_ok()
        }
    };
    if applied {
        Ok(())
    } else {
        // SAFETY: Capturing immediate Win32 error.
        Err(unsafe { GetLastError().0 })
    }
}

fn is_unsupported_info_class(err: u32) -> bool {
    [
        ERROR_INVALID_PARAMETER.0,
        ERROR_INVALID_FUNCTION.0,
        ERROR_NOT_SUPPORTED.0,
        ERROR_INVALID_LEVEL.0,
    ]
    .contains(&err)
}

/// Attribute-only update: zero timestamps mean "leave unchanged", and an empty attribute set has to
/// be spelled `FILE_ATTRIBUTE_NORMAL` because zero also means "leave unchanged".
fn attributes_only(file_attributes: u32) -> FILE_BASIC_INFO {
    FILE_BASIC_INFO {
        FileAttributes: if file_attributes == 0 {
            FILE_ATTRIBUTE_NORMAL.0
        } else {
            file_attributes
        },
        ..Default::default()
    }
}

/// Marks our own staging file for deletion, whatever attributes were already staged on it.
fn mark_handle_for_deletion(handle: HANDLE) -> std::result::Result<(), u32> {
    match set_handle_disposition(handle, Disposition::DeleteVerified) {
        Err(err) if is_unsupported_info_class(err) => {
            let _ = set_handle_basic_info(handle, &attributes_only(0));
            set_handle_disposition(handle, Disposition::DeleteClassic)
        }
        res => res,
    }
}

/// Deletes a file or an empty folder that `refused` came from being read-only, as deleting on a
/// short path does. Links are deleted themselves, never what they point to.
fn delete_if_read_only(path_ext: &str, refused: u32) -> i32 {
    let refused_hr = hresult_from_win32(refused);
    if refused != ERROR_ACCESS_DENIED.0
        || !Win32ExtendedFs
            .get_file_attributes(path_ext)
            .is_ok_and(|attributes| (attributes & FILE_ATTRIBUTE_READONLY.0) != 0)
    {
        return refused_hr;
    }
    let Ok(handle) = open_for_transfer(
        path_ext,
        DELETE.0 | FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    ) else {
        return refused_hr;
    };
    match mark_handle_for_deletion(handle.as_raw()) {
        Ok(()) => S_OK.0,
        Err(err) => hresult_from_win32(err),
    }
}

/// A pending unlink of a verified original. It commits when the handle closes and can be withdrawn
/// until then.
struct PendingUnlink {
    extended: bool,
    restore_attributes: Option<u32>,
}

impl PendingUnlink {
    /// Marks the verified handle for deletion. A refused unlink leaves the attributes as they were
    /// or reports that they could not be restored.
    fn mark(
        ops: &dyn ExtendedFsOps,
        handle: HANDLE,
        path_ext: &str,
        attributes: u32,
    ) -> std::result::Result<Self, ExtendedOpError> {
        match ops.set_disposition(handle, path_ext, Disposition::DeleteVerified) {
            Ok(()) => {
                return Ok(Self {
                    extended: true,
                    restore_attributes: None,
                });
            }
            Err(err) if is_unsupported_info_class(err) => {}
            Err(err) => return Err(ExtendedOpError::new(hresult_from_win32(err), path_ext)),
        }
        let mut pending = Self {
            extended: false,
            restore_attributes: None,
        };
        if (attributes & FILE_ATTRIBUTE_READONLY.0) != 0 {
            ops.set_basic_info(
                handle,
                &attributes_only(attributes & !FILE_ATTRIBUTE_READONLY.0),
                BasicInfoPurpose::ClearReadOnly,
            )
            .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), path_ext))?;
            pending.restore_attributes = Some(attributes);
        }
        if let Err(err) = ops.set_disposition(handle, path_ext, Disposition::DeleteClassic) {
            let mut out = ExtendedOpError::new(hresult_from_win32(err), path_ext);
            pending.restore(ops, handle, &mut out);
            return Err(out);
        }
        Ok(pending)
    }

    fn restore(&self, ops: &dyn ExtendedFsOps, handle: HANDLE, err: &mut ExtendedOpError) {
        if let Some(attributes) = self.restore_attributes
            && let Err(e) = ops.set_basic_info(
                handle,
                &attributes_only(attributes),
                BasicInfoPurpose::RestoreAttributes,
            )
        {
            err.cleanup_hresult = hresult_from_win32(e);
            err.add_note("The original's attributes could not be restored");
        }
    }

    fn withdraw(
        &self,
        ops: &dyn ExtendedFsOps,
        handle: HANDLE,
        path_ext: &str,
        err: &mut ExtendedOpError,
    ) {
        if let Err(e) = ops.set_disposition(
            handle,
            path_ext,
            Disposition::Keep {
                extended: self.extended,
            },
        ) {
            err.cleanup_hresult = hresult_from_win32(e);
            err.add_note("The pending removal could not be withdrawn");
        }
        self.restore(ops, handle, err);
    }
}

fn abort_with_staging_cleanup(
    ops: &dyn ExtendedFsOps,
    stage_handle: OwnedHandle,
    stage_ext: &str,
    mut err: ExtendedOpError,
) -> ExtendedOpError {
    let cleanup_res = ops.mark_staging_for_cleanup(stage_handle.as_raw(), stage_ext);
    drop(stage_handle);
    if let Err(del_err) = cleanup_res {
        let fallback_hr = ops.delete_file(stage_ext);
        if fallback_hr < 0 || path_exists_win32(stage_ext) {
            let cleanup_hr = if fallback_hr < 0 {
                fallback_hr
            } else {
                hresult_from_win32(del_err)
            };
            err.cleanup_hresult = cleanup_hr;
            let residue = strip_extended_length_prefix(stage_ext);
            err.add_note(&format!("Owned staging residue remains at {residue}"));
        }
    }
    err
}

fn create_staging_sibling(
    dst_ext: &str,
    allow_stream_handles: bool,
) -> std::result::Result<(OwnedHandle, String), ExtendedOpError> {
    let clean = strip_extended_length_prefix(dst_ext);
    let parent_clean = parent_dir_trimmed(&clean);
    let parent_ext = extended_length_path(&parent_clean);
    // SAFETY: Querying process ID for unique staging sibling names.
    let pid = unsafe { GetCurrentProcessId() };
    let share_mode = if allow_stream_handles {
        // Opening alternate data streams on the same file requires compatible read/write sharing;
        // omitting `FILE_SHARE_DELETE` prevents any external unlink/rename while staged.
        FILE_SHARE_READ | FILE_SHARE_WRITE
    } else {
        FILE_SHARE_NONE
    };
    let mut last_err = ERROR_FILE_EXISTS.0;
    for _ in 0..64 {
        let seq = K_EXTENDED_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_name = format!("{K_STAGE_PREFIX}{pid}_{seq}.tmp");
        let stage_ext = join_win32_path(&parent_ext, &stage_name);
        let stage_w = to_wide_null(&stage_ext);
        // SAFETY: Creating exclusive operation-owned staging sibling with `CREATE_NEW`.
        match unsafe {
            CreateFileW(
                PCWSTR(stage_w.as_ptr()),
                GENERIC_READ.0
                    | GENERIC_WRITE.0
                    | DELETE.0
                    | FILE_READ_ATTRIBUTES.0
                    | FILE_WRITE_ATTRIBUTES.0,
                share_mode,
                None,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        } {
            Ok(raw) => {
                let handle = OwnedHandle::from_raw(raw).ok_or_else(|| {
                    // SAFETY: Capturing immediate Win32 error.
                    ExtendedOpError::new(
                        hresult_from_win32(unsafe { GetLastError().0 }),
                        &stage_ext,
                    )
                })?;
                return Ok((handle, stage_ext));
            }
            Err(e) => {
                let win32 = (e.code().0 as u32) & 0xFFFF;
                last_err = win32;
                if win32 != ERROR_FILE_EXISTS.0 && win32 != ERROR_ALREADY_EXISTS.0 {
                    return Err(ExtendedOpError::new(e.code().0, &stage_ext));
                }
            }
        }
    }
    Err(ExtendedOpError::new(hresult_from_win32(last_err), dst_ext))
}

struct StreamCopyArgs<'a> {
    src_handle: HANDLE,
    stage_handle: HANDLE,
    src_label: &'a str,
    dst_ext: &'a str,
    stage_ext: &'a str,
    compute_hash: bool,
}

fn stream_handle_to_staged(
    ops: &dyn ExtendedFsOps,
    args: &StreamCopyArgs<'_>,
    cancelled: &AtomicBool,
    scratch: &mut TransferScratch,
) -> std::result::Result<(u64, u64), ExtendedOpError> {
    let mut content_hash = K_FNV1A_OFFSET_BASIS;
    let mut copied_bytes = 0u64;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(ExtendedOpError::new(
                hresult_from_win32(ERROR_CANCELLED.0),
                args.src_label,
            ));
        }
        let mut bytes_read = 0u32;
        let read_ok = {
            let buf = scratch.copy_buffer();
            // SAFETY: Reading from open `src_handle` into reusable `buf`.
            unsafe {
                ReadFile(
                    args.src_handle.0,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf.len() as u32,
                    &raw mut bytes_read,
                    std::ptr::null_mut(),
                )
            }
        };
        if read_ok == 0 {
            // SAFETY: Capturing immediate Win32 error.
            let err = unsafe { GetLastError().0 };
            return Err(ExtendedOpError::new(
                hresult_from_win32(err),
                args.src_label,
            ));
        }
        if bytes_read == 0 {
            break;
        }
        let n = bytes_read as usize;
        if args.compute_hash {
            #[cfg(test)]
            {
                scratch.bytes_checksummed += u64::from(bytes_read);
            }
            content_hash = fnv1a_update(content_hash, &scratch.copy_buf[..n]);
        }
        copied_bytes = copied_bytes.saturating_add(u64::from(bytes_read));

        let mut offset = 0usize;
        while offset < n {
            let written = ops
                .write_staged_chunk(
                    args.stage_handle,
                    args.dst_ext,
                    args.stage_ext,
                    &scratch.copy_buf[offset..n],
                )
                .map_err(|err| ExtendedOpError::new(hresult_from_win32(err), args.dst_ext))?;
            if written == 0 {
                return Err(ExtendedOpError::new(
                    hresult_from_win32(ERROR_DISK_FULL.0),
                    args.dst_ext,
                ));
            }
            offset += written as usize;
        }
    }
    Ok((copied_bytes, content_hash))
}

fn open_for_transfer(
    path_ext: &str,
    access: u32,
    share: FILE_SHARE_MODE,
    flags: FILE_FLAGS_AND_ATTRIBUTES,
) -> std::result::Result<OwnedHandle, ExtendedOpError> {
    let path_w = to_wide_null(path_ext);
    // SAFETY: Opening an existing entry by NUL-terminated extended-length path.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(path_w.as_ptr()),
            access,
            share,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    }
    .map_err(|e| ExtendedOpError::new(e.code().0, path_ext))?;
    OwnedHandle::from_raw(raw).ok_or_else(|| {
        // SAFETY: Capturing immediate Win32 error.
        ExtendedOpError::new(hresult_from_win32(unsafe { GetLastError().0 }), path_ext)
    })
}

fn drift_error(path_ext: &str, details: String) -> ExtendedOpError {
    ExtendedOpError::with_details(
        hresult_from_win32(ERROR_OPERATION_ABORTED.0),
        S_OK.0,
        path_ext,
        details,
    )
}

/// Opens every expected named stream while refusing writers.
///
/// Windows tracks sharing per stream, so a handle on the base file or directory does not exclude an
/// independent writer of `name:stream`. Callers keep these handles until the unlink is committed.
/// `share_delete` is only needed when the caller's own base handle holds `DELETE` access.
fn guard_named_streams(
    base_ext: &str,
    expected: &[CopiedStreamIdentity],
    share_delete: bool,
) -> std::result::Result<Vec<OwnedHandle>, ExtendedOpError> {
    if expected.len() > K_MAX_GUARDED_NAMED_STREAMS {
        return Err(too_many_streams_error(base_ext, expected.len()));
    }
    let share = if share_delete {
        FILE_SHARE_READ | FILE_SHARE_DELETE
    } else {
        FILE_SHARE_READ
    };
    expected
        .iter()
        .map(|stream| {
            open_for_transfer(
                &format!("{base_ext}{}", stream.name),
                GENERIC_READ.0 | FILE_READ_ATTRIBUTES.0,
                share,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
            )
        })
        .collect()
}

fn too_many_streams_error(path_ext: &str, count: usize) -> ExtendedOpError {
    ExtendedOpError::with_details(
        hresult_from_win32(ERROR_TOO_MANY_OPEN_FILES.0),
        S_OK.0,
        path_ext,
        format!(
            "{count} named data streams exceed the {K_MAX_GUARDED_NAMED_STREAMS} that can be \
             protected while the original is removed"
        ),
    )
}

/// Requires the complete named-stream inventory of `handle` to match the copied one.
fn verify_stream_inventory(
    ops: &dyn ExtendedFsOps,
    base_ext: &str,
    handle: HANDLE,
    expected: &[CopiedStreamIdentity],
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    let actual = ops
        .enumerate_streams(base_ext, handle, scratch)
        .map_err(|e| {
            ExtendedOpError::with_details(
                hresult_from_win32(e),
                S_OK.0,
                base_ext,
                "Named streams could not be enumerated, so preservation is unproven".to_owned(),
            )
        })?;
    if actual.len() != expected.len() {
        return Err(drift_error(
            base_ext,
            "Named stream inventory drifted before cleanup".to_owned(),
        ));
    }
    for (actual, expected) in actual.iter().zip(expected) {
        if !actual.name.eq_ignore_ascii_case(&expected.name) || actual.size != expected.size {
            return Err(drift_error(
                base_ext,
                format!("Named stream {} drifted before cleanup", expected.name),
            ));
        }
    }
    Ok(())
}

/// Compares the guarded streams with the hashes captured while copying.
fn verify_guarded_stream_contents(
    base_ext: &str,
    guards: &[OwnedHandle],
    expected: &[CopiedStreamIdentity],
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    for (guard, stream) in guards.iter().zip(expected) {
        if !stream.hash_valid {
            continue;
        }
        let stream_path = format!("{base_ext}{}", stream.name);
        let actual_hash = hash_open_file_handle(guard.as_raw(), stream.size, scratch)
            .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), &stream_path))?;
        if actual_hash != stream.content_hash {
            return Err(drift_error(
                &stream_path,
                format!(
                    "Named stream {} contents changed before cleanup",
                    stream.name
                ),
            ));
        }
    }
    Ok(())
}

fn copy_file_and_identify_staged(
    ops: &dyn ExtendedFsOps,
    src_ext: &str,
    dst_ext: &str,
    replace_existing: bool,
    need_manifest: bool,
    cancelled: &AtomicBool,
    scratch: &mut TransferScratch,
) -> std::result::Result<CopiedFilePair, ExtendedOpError> {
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

    let source_streams = ops
        .enumerate_streams(src_ext, src_handle.as_raw(), scratch)
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;
    if need_manifest && source_streams.len() > K_MAX_GUARDED_NAMED_STREAMS {
        return Err(too_many_streams_error(src_ext, source_streams.len()));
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

    // Snapshot approved destination state WITHOUT modifying attributes or truncating it.
    let dst_w = to_wide_null(dst_ext);
    // SAFETY: Probing existing destination read-only without following reparse points.
    let existing_probe = unsafe {
        CreateFileW(
            PCWSTR(dst_w.as_ptr()),
            GENERIC_READ.0 | FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
            None,
        )
    };
    let approved_target = match existing_probe {
        Ok(raw) => {
            let existing_handle = OwnedHandle::from_raw(raw).ok_or_else(|| {
                // SAFETY: Capturing immediate Win32 error.
                ExtendedOpError::new(hresult_from_win32(unsafe { GetLastError().0 }), dst_ext)
            })?;
            if !replace_existing {
                return Err(ExtendedOpError::new(
                    hresult_from_win32(ERROR_FILE_EXISTS.0),
                    dst_ext,
                ));
            }
            let (dst_info, dst_basic) = query_handle_file_info(existing_handle.as_raw())
                .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), dst_ext))?;
            if (dst_info.dwFileAttributes
                & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0))
                != 0
            {
                return Err(ExtendedOpError::new(
                    hresult_from_win32(ERROR_ACCESS_DENIED.0),
                    dst_ext,
                ));
            }
            let dst_size =
                (u64::from(dst_info.nFileSizeHigh) << 32) | u64::from(dst_info.nFileSizeLow);
            let (content_hash, hash_valid) = if dst_size <= K_EXTENDED_HASH_VERIFY_MAX_BYTES {
                let h = hash_open_file_handle(existing_handle.as_raw(), dst_size, scratch)
                    .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), dst_ext))?;
                (h, true)
            } else {
                (0, false)
            };
            ApprovedTargetState::Existing(ApprovedTargetSnapshot {
                volume_serial: dst_info.dwVolumeSerialNumber,
                file_index_high: dst_info.nFileIndexHigh,
                file_index_low: dst_info.nFileIndexLow,
                file_size: dst_size,
                last_write_time: filetime_to_u64(dst_info.ftLastWriteTime),
                change_time: dst_basic.as_ref().map_or(0, |b| b.ChangeTime),
                change_time_valid: dst_basic.is_some(),
                file_attributes: dst_info.dwFileAttributes,
                content_hash,
                hash_valid,
            })
        }
        Err(e) => {
            let win32 = (e.code().0 as u32) & 0xFFFF;
            if win32 == ERROR_FILE_NOT_FOUND.0 {
                ApprovedTargetState::Absent
            } else {
                // Retry attribute-only probe if `GENERIC_READ` was denied on an existing destination
                // (e.g. write-only/directory/reparse target).
                // SAFETY: Attribute-only probe on existing destination without following reparse points.
                let attr_probe = unsafe {
                    CreateFileW(
                        PCWSTR(dst_w.as_ptr()),
                        FILE_READ_ATTRIBUTES.0,
                        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                        None,
                        OPEN_EXISTING,
                        FILE_FLAG_OPEN_REPARSE_POINT,
                        None,
                    )
                };
                match attr_probe {
                    Ok(raw) => {
                        let existing_handle = OwnedHandle::from_raw(raw).ok_or_else(|| {
                            // SAFETY: Capturing immediate Win32 error.
                            ExtendedOpError::new(
                                hresult_from_win32(unsafe { GetLastError().0 }),
                                dst_ext,
                            )
                        })?;
                        if !replace_existing {
                            return Err(ExtendedOpError::new(
                                hresult_from_win32(ERROR_FILE_EXISTS.0),
                                dst_ext,
                            ));
                        }
                        let (dst_info, dst_basic) =
                            query_handle_file_info(existing_handle.as_raw()).map_err(|er| {
                                ExtendedOpError::new(hresult_from_win32(er), dst_ext)
                            })?;
                        if (dst_info.dwFileAttributes
                            & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0))
                            != 0
                        {
                            return Err(ExtendedOpError::new(
                                hresult_from_win32(ERROR_ACCESS_DENIED.0),
                                dst_ext,
                            ));
                        }
                        let dst_size = (u64::from(dst_info.nFileSizeHigh) << 32)
                            | u64::from(dst_info.nFileSizeLow);
                        ApprovedTargetState::Existing(ApprovedTargetSnapshot {
                            volume_serial: dst_info.dwVolumeSerialNumber,
                            file_index_high: dst_info.nFileIndexHigh,
                            file_index_low: dst_info.nFileIndexLow,
                            file_size: dst_size,
                            last_write_time: filetime_to_u64(dst_info.ftLastWriteTime),
                            change_time: dst_basic.as_ref().map_or(0, |b| b.ChangeTime),
                            change_time_valid: dst_basic.is_some(),
                            file_attributes: dst_info.dwFileAttributes,
                            content_hash: 0,
                            hash_valid: false,
                        })
                    }
                    Err(e2) => return Err(ExtendedOpError::new(e2.code().0, dst_ext)),
                }
            }
        }
    };

    // Reserve an exclusive, operation-owned staging sibling in the destination directory.
    let (stage_handle, stage_ext) = create_staging_sibling(dst_ext, !source_streams.is_empty())?;

    // Check destination named-stream support BEFORE writing or removing anything when source has ADS.
    if !source_streams.is_empty() {
        let supported = match ops.destination_supports_named_streams(dst_ext, stage_handle.as_raw())
        {
            Ok(true) => true,
            Ok(false) | Err(_) => false,
        };
        if !supported {
            return Err(abort_with_staging_cleanup(
                ops,
                stage_handle,
                &stage_ext,
                ExtendedOpError::with_details(
                    hresult_from_win32(ERROR_NOT_SUPPORTED.0),
                    S_OK.0,
                    src_ext,
                    "Destination volume cannot preserve named data streams".to_owned(),
                ),
            ));
        }
    }

    let expected_size =
        (u64::from(info_before.nFileSizeHigh) << 32) | u64::from(info_before.nFileSizeLow);
    let need_primary_hash = need_manifest && expected_size <= K_EXTENDED_HASH_VERIFY_MAX_BYTES;

    let (copied_bytes, content_hash) = match stream_handle_to_staged(
        ops,
        &StreamCopyArgs {
            src_handle: src_handle.as_raw(),
            stage_handle: stage_handle.as_raw(),
            src_label: src_ext,
            dst_ext,
            stage_ext: &stage_ext,
            compute_hash: need_primary_hash,
        },
        cancelled,
        scratch,
    ) {
        Ok(res) => res,
        Err(err) => {
            return Err(abort_with_staging_cleanup(
                ops,
                stage_handle,
                &stage_ext,
                err,
            ));
        }
    };

    // Copy every named data stream onto the exclusive staging sibling.
    let mut copied_streams = Vec::with_capacity(source_streams.len());
    for stream in &source_streams {
        let src_stream_path = format!("{src_ext}{}", stream.name);
        let stage_stream_path = format!("{stage_ext}{}", stream.name);
        let src_stream_w = to_wide_null(&src_stream_path);
        // SAFETY: Opening named stream on source without following reparse points.
        let src_stream_raw = match unsafe {
            CreateFileW(
                PCWSTR(src_stream_w.as_ptr()),
                GENERIC_READ.0 | FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
                None,
            )
        } {
            Ok(raw) => raw,
            Err(e) => {
                return Err(abort_with_staging_cleanup(
                    ops,
                    stage_handle,
                    &stage_ext,
                    ExtendedOpError::new(e.code().0, &src_stream_path),
                ));
            }
        };
        let Some(src_stream_handle) = OwnedHandle::from_raw(src_stream_raw) else {
            // SAFETY: Capturing immediate Win32 error.
            let err = unsafe { GetLastError().0 };
            return Err(abort_with_staging_cleanup(
                ops,
                stage_handle,
                &stage_ext,
                ExtendedOpError::new(hresult_from_win32(err), &src_stream_path),
            ));
        };

        let stage_stream_w = to_wide_null(&stage_stream_path);
        // SAFETY: Creating named stream on our owned staging file; sharing `FILE_SHARE_DELETE`
        // is required because `stage_handle` holds `DELETE` access on the same file, while
        // `stage_handle`'s share mode (`FILE_SHARE_READ | FILE_SHARE_WRITE`) still blocks external
        // deletes/renames.
        let stage_stream_raw = match unsafe {
            CreateFileW(
                PCWSTR(stage_stream_w.as_ptr()),
                GENERIC_WRITE.0 | FILE_WRITE_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                CREATE_NEW,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        } {
            Ok(raw) => raw,
            Err(e) => {
                return Err(abort_with_staging_cleanup(
                    ops,
                    stage_handle,
                    &stage_ext,
                    ExtendedOpError::with_details(
                        e.code().0,
                        S_OK.0,
                        &src_stream_path,
                        format!("Destination rejected named data stream {}", stream.name),
                    ),
                ));
            }
        };
        let Some(stage_stream_handle) = OwnedHandle::from_raw(stage_stream_raw) else {
            // SAFETY: Capturing immediate Win32 error.
            let err = unsafe { GetLastError().0 };
            return Err(abort_with_staging_cleanup(
                ops,
                stage_handle,
                &stage_ext,
                ExtendedOpError::new(hresult_from_win32(err), &stage_stream_path),
            ));
        };

        let need_stream_hash = need_manifest && stream.size <= K_EXTENDED_HASH_VERIFY_MAX_BYTES;
        let (stream_copied, stream_hash) = match stream_handle_to_staged(
            ops,
            &StreamCopyArgs {
                src_handle: src_stream_handle.as_raw(),
                stage_handle: stage_stream_handle.as_raw(),
                src_label: &src_stream_path,
                dst_ext,
                stage_ext: &stage_stream_path,
                compute_hash: need_stream_hash,
            },
            cancelled,
            scratch,
        ) {
            Ok(res) => res,
            Err(err) => {
                drop(stage_stream_handle);
                drop(src_stream_handle);
                return Err(abort_with_staging_cleanup(
                    ops,
                    stage_handle,
                    &stage_ext,
                    err,
                ));
            }
        };
        drop(stage_stream_handle);
        drop(src_stream_handle);

        if stream_copied != stream.size {
            return Err(abort_with_staging_cleanup(
                ops,
                stage_handle,
                &stage_ext,
                ExtendedOpError::with_details(
                    hresult_from_win32(ERROR_OPERATION_ABORTED.0),
                    S_OK.0,
                    &src_stream_path,
                    format!("Named stream {} changed size during copy", stream.name),
                ),
            ));
        }
        copied_streams.push(CopiedStreamIdentity {
            name: stream.name.as_str().into(),
            size: stream_copied,
            content_hash: if need_stream_hash { stream_hash } else { 0 },
            hash_valid: need_stream_hash,
        });
    }

    // Re-verify source metadata & named stream inventory did not drift during streaming.
    match query_handle_file_info(src_handle.as_raw()) {
        Ok((info_after, basic_after)) => {
            let after_size =
                (u64::from(info_after.nFileSizeHigh) << 32) | u64::from(info_after.nFileSizeLow);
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
                return Err(abort_with_staging_cleanup(
                    ops,
                    stage_handle,
                    &stage_ext,
                    ExtendedOpError::new(hresult_from_win32(ERROR_OPERATION_ABORTED.0), src_ext),
                ));
            }
        }
        Err(e) => {
            return Err(abort_with_staging_cleanup(
                ops,
                stage_handle,
                &stage_ext,
                ExtendedOpError::new(hresult_from_win32(e), src_ext),
            ));
        }
    }
    if need_manifest || !source_streams.is_empty() {
        match ops.enumerate_streams(src_ext, src_handle.as_raw(), scratch) {
            Ok(after_streams) if after_streams == source_streams => {}
            Ok(_) => {
                return Err(abort_with_staging_cleanup(
                    ops,
                    stage_handle,
                    &stage_ext,
                    ExtendedOpError::with_details(
                        hresult_from_win32(ERROR_OPERATION_ABORTED.0),
                        S_OK.0,
                        src_ext,
                        "Source named streams changed during copy".to_owned(),
                    ),
                ));
            }
            Err(e) => {
                return Err(abort_with_staging_cleanup(
                    ops,
                    stage_handle,
                    &stage_ext,
                    ExtendedOpError::new(hresult_from_win32(e), src_ext),
                ));
            }
        }
    }

    // Stage metadata before publication so a refusal leaves the destination name untouched.
    if let Err(e) = stage_metadata(ops, stage_handle.as_raw(), &info_before) {
        return Err(abort_with_staging_cleanup(
            ops,
            stage_handle,
            &stage_ext,
            ExtendedOpError::with_details(
                hresult_from_win32(e),
                S_OK.0,
                dst_ext,
                "Destination refused the last-write time or attributes; nothing was published"
                    .to_owned(),
            ),
        ));
    }

    // Test/diagnostic hook right before publication.
    ops.before_publish_staged(src_ext, dst_ext, &stage_ext);
    if cancelled.load(Ordering::Acquire) {
        return Err(abort_with_staging_cleanup(
            ops,
            stage_handle,
            &stage_ext,
            ExtendedOpError::new(hresult_from_win32(ERROR_CANCELLED.0), src_ext),
        ));
    }

    let published = match approved_target {
        ApprovedTargetState::Absent => ops
            .publish_staged(stage_handle.as_raw(), dst_ext)
            .map_err(|err| publication_error(err, dst_ext)),
        ApprovedTargetState::Existing(expected_dst) => replace_approved_target(
            ops,
            stage_handle.as_raw(),
            src_ext,
            dst_ext,
            &expected_dst,
            scratch,
        ),
    };
    let prior_residue = match published {
        Ok(()) => None,
        Err(PublishError::NotPublished(err)) => {
            return Err(abort_with_staging_cleanup(
                ops,
                stage_handle,
                &stage_ext,
                *err,
            ));
        }
        Err(PublishError::PriorResidue(err)) => Some(*err),
    };

    // NTFS name tunneling can hand the previous occupant's creation time to the published file.
    // Creation time is optional metadata, so a refusal here is not a failed copy.
    let _ = ops.set_basic_info(
        stage_handle.as_raw(),
        &FILE_BASIC_INFO {
            CreationTime: filetime_to_i64(info_before.ftCreationTime),
            ..Default::default()
        },
        BasicInfoPurpose::PublishAll,
    );
    if let Some(err) = prior_residue {
        return Err(err);
    }

    let dst_identity = if need_manifest {
        let (dst_info, dst_basic) = query_handle_file_info(stage_handle.as_raw()).map_err(|e| {
            ExtendedOpError::with_details(
                hresult_from_win32(e),
                S_OK.0,
                dst_ext,
                "The copy was published but could not be identified; the source was kept"
                    .to_owned(),
            )
        })?;
        CopiedFileIdentity {
            volume_serial: dst_info.dwVolumeSerialNumber,
            file_index_high: dst_info.nFileIndexHigh,
            file_index_low: dst_info.nFileIndexLow,
            file_size: copied_bytes,
            last_write_time: filetime_to_u64(dst_info.ftLastWriteTime),
            change_time: dst_basic.as_ref().map_or(0, |b| b.ChangeTime),
            change_time_valid: dst_basic.is_some(),
            content_hash: if need_primary_hash { content_hash } else { 0 },
            hash_valid: need_primary_hash,
        }
    } else {
        CopiedFileIdentity {
            volume_serial: 0,
            file_index_high: 0,
            file_index_low: 0,
            file_size: copied_bytes,
            last_write_time: 0,
            change_time: 0,
            change_time_valid: false,
            content_hash: 0,
            hash_valid: false,
        }
    };

    drop(stage_handle);
    drop(src_handle);

    let src_identity = CopiedFileIdentity {
        volume_serial: info_before.dwVolumeSerialNumber,
        file_index_high: info_before.nFileIndexHigh,
        file_index_low: info_before.nFileIndexLow,
        file_size: copied_bytes,
        last_write_time: filetime_to_u64(info_before.ftLastWriteTime),
        change_time: basic_before.as_ref().map_or(0, |b| b.ChangeTime),
        change_time_valid: basic_before.is_some(),
        content_hash: if need_primary_hash { content_hash } else { 0 },
        hash_valid: need_primary_hash,
    };

    Ok(CopiedFilePair {
        src: src_identity,
        dst: dst_identity,
        named_streams: copied_streams,
    })
}

enum PublishError {
    /// The destination name holds what it held before (or a competitor's file).
    NotPublished(Box<ExtendedOpError>),
    /// The copy is published, but the previous occupant could not be removed from its spare name.
    PriorResidue(Box<ExtendedOpError>),
}

fn publication_error(err: u32, dst_ext: &str) -> PublishError {
    let details = if err == ERROR_ALREADY_EXISTS.0 || err == ERROR_FILE_EXISTS.0 {
        "Destination appeared before publication; preserving current occupant"
    } else if is_unsupported_info_class(err) {
        "Destination filesystem does not support conditional publication"
    } else {
        ""
    };
    PublishError::NotPublished(Box::new(ExtendedOpError::with_details(
        hresult_from_win32(err),
        S_OK.0,
        dst_ext,
        details.to_owned(),
    )))
}

const K_COPIED_ATTRIBUTES: u32 =
    FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;

/// Writes the source's timestamps and safe attributes to the staged file. Creation and last-access
/// times are optional; last-write time and attributes are required.
fn stage_metadata(
    ops: &dyn ExtendedFsOps,
    stage_handle: HANDLE,
    source: &BY_HANDLE_FILE_INFORMATION,
) -> std::result::Result<(), u32> {
    let mut info = FILE_BASIC_INFO {
        CreationTime: filetime_to_i64(source.ftCreationTime),
        LastAccessTime: filetime_to_i64(source.ftLastAccessTime),
        LastWriteTime: filetime_to_i64(source.ftLastWriteTime),
        ChangeTime: 0,
        FileAttributes: source.dwFileAttributes & K_COPIED_ATTRIBUTES,
    };
    if ops
        .set_basic_info(stage_handle, &info, BasicInfoPurpose::PublishAll)
        .is_ok()
    {
        return Ok(());
    }
    info.CreationTime = 0;
    info.LastAccessTime = 0;
    ops.set_basic_info(stage_handle, &info, BasicInfoPurpose::PublishRequired)
}

/// Replaces the approved occupant of `dst_ext` without ever overwriting another file.
///
/// A replace-by-path rename destroys whatever holds the name at that instant, and it cannot target a
/// file that is pinned against rename. So the approved file is pinned and verified, moved aside
/// through the verified handle, and the staged file then takes the vacant name without replacement.
/// Every step is conditional on an identity we hold open: a competitor that claims the vacant name
/// wins, and the approved file is put back or reported under its spare name.
fn replace_approved_target(
    ops: &dyn ExtendedFsOps,
    stage_handle: HANDLE,
    src_ext: &str,
    dst_ext: &str,
    expected: &ApprovedTargetSnapshot,
    scratch: &mut TransferScratch,
) -> std::result::Result<(), PublishError> {
    let not_published = |err: ExtendedOpError| PublishError::NotPublished(Box::new(err));
    let read_access = if expected.hash_valid {
        GENERIC_READ.0
    } else {
        0
    };
    // `DELETE` access makes this open count for sharing (attribute-only opens do not), and omitting
    // `FILE_SHARE_DELETE` keeps the name bound to this file until we move it ourselves.
    let guard = open_for_transfer(
        dst_ext,
        read_access | DELETE.0 | FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0,
        FILE_SHARE_READ,
        FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
    )
    .map_err(|mut err| {
        err.add_note("Approved destination changed or became unavailable before publication");
        not_published(err)
    })?;
    let (info, basic) = query_handle_file_info(guard.as_raw())
        .map_err(|e| not_published(ExtendedOpError::new(hresult_from_win32(e), dst_ext)))?;
    let unchanged = approved_target_matches(&info, basic.as_ref(), expected)
        && (!expected.hash_valid
            || hash_open_file_handle(guard.as_raw(), expected.file_size, scratch)
                .is_ok_and(|hash| hash == expected.content_hash));
    if !unchanged {
        return Err(not_published(ExtendedOpError::with_details(
            hresult_from_win32(ERROR_ALREADY_EXISTS.0),
            S_OK.0,
            dst_ext,
            "Approved destination changed before publication; preserving current occupant"
                .to_owned(),
        )));
    }
    ops.before_publish_commit(src_ext, dst_ext);

    let prior_ext = set_approved_target_aside(guard.as_raw(), dst_ext).map_err(|err| {
        let mut out = ExtendedOpError::new(hresult_from_win32(err), dst_ext);
        if is_unsupported_info_class(err) {
            out.hresult = hresult_from_win32(ERROR_NOT_SUPPORTED.0);
            out.add_note("Destination filesystem does not support safe replacement");
        }
        not_published(out)
    })?;
    ops.before_publish_into_vacancy(dst_ext);
    if let Err(err) = ops.publish_staged(stage_handle, dst_ext) {
        let mut failure = publication_error(err, dst_ext);
        if let Err(restore_err) = rename_open_handle(guard.as_raw(), dst_ext)
            && let PublishError::NotPublished(out) = &mut failure
        {
            out.cleanup_hresult = hresult_from_win32(restore_err);
            out.add_note(&format!(
                "The previous destination file is preserved at {}",
                strip_extended_length_prefix(&prior_ext)
            ));
        }
        return Err(failure);
    }

    match PendingUnlink::mark(ops, guard.as_raw(), &prior_ext, info.dwFileAttributes) {
        Ok(_) => Ok(()),
        Err(err) => {
            let mut out = ExtendedOpError::with_details(
                err.hresult,
                err.hresult,
                dst_ext,
                format!(
                    "The copy was published, but the file it replaced remains at {}",
                    strip_extended_length_prefix(&prior_ext)
                ),
            );
            if !err.details.is_empty() {
                out.add_note(&err.details);
            }
            Err(PublishError::PriorResidue(Box::new(out)))
        }
    }
}

/// Moves the verified, pinned occupant to a spare sibling name and returns that name.
fn set_approved_target_aside(guard: HANDLE, dst_ext: &str) -> std::result::Result<String, u32> {
    let parent_ext =
        extended_length_path(&parent_dir_trimmed(&strip_extended_length_prefix(dst_ext)));
    // SAFETY: Querying process ID for unique sibling names.
    let pid = unsafe { GetCurrentProcessId() };
    let mut last_err = ERROR_FILE_EXISTS.0;
    for _ in 0..64 {
        let seq = K_EXTENDED_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let prior_ext = join_win32_path(&parent_ext, &format!("{K_PRIOR_PREFIX}{pid}_{seq}.tmp"));
        match rename_open_handle(guard, &prior_ext) {
            Ok(()) => return Ok(prior_ext),
            Err(err) if err == ERROR_FILE_EXISTS.0 || err == ERROR_ALREADY_EXISTS.0 => {
                last_err = err;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err)
}

/// Opens a directory so that its name stays bound to it. `FILE_LIST_DIRECTORY` makes the open count
/// for sharing; children can still be created and removed.
fn open_pinned_directory(
    dir_ext: &str,
    extra_access: u32,
    follow_reparse: bool,
) -> std::result::Result<(OwnedHandle, DirectoryIdentity, u32), ExtendedOpError> {
    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
    if !follow_reparse {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    let handle = open_for_transfer(
        dir_ext,
        FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0 | extra_access,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        flags,
    )?;
    let (info, _) = query_handle_file_info(handle.as_raw())
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), dir_ext))?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
        || (!follow_reparse && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0)
    {
        return Err(drift_error(
            dir_ext,
            "Expected an ordinary directory at this path".to_owned(),
        ));
    }
    let identity = DirectoryIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index_high: info.nFileIndexHigh,
        file_index_low: info.nFileIndexLow,
        creation_time: filetime_to_u64(info.ftCreationTime),
    };
    Ok((handle, identity, info.dwFileAttributes))
}

struct PinnedDirectories {
    pair: CopiedDirPair,
    src: OwnedHandle,
    dst: OwnedHandle,
    /// This copy made the destination; a folder that was there keeps its own times.
    created: bool,
}

impl PinnedDirectories {
    /// Gives a new folder the write time and attributes of the original. That comes after its
    /// children, whose creation changes its time. A copy without them is still a good copy.
    fn finish(&self, ops: &dyn ExtendedFsOps) {
        if self.created
            && let Ok((source, _)) = query_handle_file_info(self.src.as_raw())
        {
            let info = FILE_BASIC_INFO {
                LastWriteTime: filetime_to_i64(source.ftLastWriteTime),
                FileAttributes: source.dwFileAttributes & K_COPIED_ATTRIBUTES,
                ..Default::default()
            };
            let _ = ops.set_basic_info(self.dst.as_raw(), &info, BasicInfoPurpose::PublishRequired);
        }
    }
}

/// Creates the destination directory, copies directory-owned named streams and records the evidence
/// that later allows the original to be removed.
fn copy_directory_shell(
    ctx: &ExtendedCopyCtx<'_>,
    src_ext: &str,
    dst_ext: &str,
    need_manifest: bool,
    scratch: &mut TransferScratch,
) -> std::result::Result<PinnedDirectories, ExtendedOpError> {
    let (src_handle, src_identity, _) = open_pinned_directory(src_ext, 0, false)?;
    let streams = ctx
        .ops
        .enumerate_streams(src_ext, src_handle.as_raw(), scratch)
        .map_err(|e| {
            ExtendedOpError::with_details(
                hresult_from_win32(e),
                S_OK.0,
                src_ext,
                "Named streams of this directory could not be enumerated".to_owned(),
            )
        })?;
    if need_manifest && streams.len() > K_MAX_GUARDED_NAMED_STREAMS {
        return Err(too_many_streams_error(src_ext, streams.len()));
    }

    let dst_existed = ctx.ops.get_file_attributes(dst_ext).is_ok();
    let dir_hr = ctx.ops.create_dir_all(dst_ext);
    if dir_hr < 0 {
        return Err(ExtendedOpError::new(dir_hr, dst_ext));
    }
    // The right to change attributes is only needed for the metadata, which is optional.
    let (dst_handle, mut dst_identity, _) =
        open_pinned_directory(dst_ext, FILE_WRITE_ATTRIBUTES.0, true)
            .or_else(|_| open_pinned_directory(dst_ext, 0, true))?;
    if !dst_existed {
        // Now rather than at the end, because the creation time is part of the identity that is
        // checked before the original is removed.
        let creation_time = FILE_BASIC_INFO {
            CreationTime: src_identity.creation_time as i64,
            ..Default::default()
        };
        if ctx
            .ops
            .set_basic_info(
                dst_handle.as_raw(),
                &creation_time,
                BasicInfoPurpose::PublishAll,
            )
            .is_ok()
        {
            let (info, _) = query_handle_file_info(dst_handle.as_raw())
                .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), dst_ext))?;
            dst_identity.creation_time = filetime_to_u64(info.ftCreationTime);
        }
    }

    if !streams.is_empty()
        && !matches!(
            ctx.ops
                .destination_supports_named_streams(dst_ext, dst_handle.as_raw()),
            Ok(true)
        )
    {
        drop(dst_handle);
        if !dst_existed {
            let _ = ctx.ops.remove_empty_dir(dst_ext);
        }
        return Err(ExtendedOpError::with_details(
            hresult_from_win32(ERROR_NOT_SUPPORTED.0),
            S_OK.0,
            src_ext,
            "Destination volume cannot preserve named data streams".to_owned(),
        ));
    }
    let named_streams = streams
        .iter()
        .map(|stream| copy_directory_stream(ctx, src_ext, dst_ext, stream, scratch))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(PinnedDirectories {
        pair: CopiedDirPair {
            src: src_identity,
            dst: dst_identity,
            named_streams,
        },
        src: src_handle,
        dst: dst_handle,
        created: !dst_existed,
    })
}

/// Copies one directory-owned stream. The content is always hashed: a directory's timestamps move
/// whenever its children do, so they cannot reveal a later edit of a large stream.
fn copy_directory_stream(
    ctx: &ExtendedCopyCtx<'_>,
    src_ext: &str,
    dst_ext: &str,
    stream: &NamedStreamSpec,
    scratch: &mut TransferScratch,
) -> std::result::Result<CopiedStreamIdentity, ExtendedOpError> {
    let src_path = format!("{src_ext}{}", stream.name);
    let dst_path = format!("{dst_ext}{}", stream.name);
    let read_flags = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN;
    let src_handle = open_for_transfer(&src_path, GENERIC_READ.0, FILE_SHARE_READ, read_flags)?;
    let identity = |content_hash| CopiedStreamIdentity {
        name: stream.name.as_str().into(),
        size: stream.size,
        content_hash,
        hash_valid: true,
    };

    let dst_w = to_wide_null(&dst_path);
    // SAFETY: Creating a new named stream on the pinned destination directory.
    let created = unsafe {
        CreateFileW(
            PCWSTR(dst_w.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            CREATE_NEW,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    };
    let dst_handle = match created {
        Ok(raw) => OwnedHandle::from_raw(raw).ok_or_else(|| {
            // SAFETY: Capturing immediate Win32 error.
            ExtendedOpError::new(hresult_from_win32(unsafe { GetLastError().0 }), &dst_path)
        })?,
        Err(e) => {
            let win32 = (e.code().0 as u32) & 0xFFFF;
            if win32 != ERROR_FILE_EXISTS.0 && win32 != ERROR_ALREADY_EXISTS.0 {
                return Err(ExtendedOpError::new(e.code().0, &dst_path));
            }
            // Merging into an existing directory (for example a retried move) is fine when the
            // stream already matches. Anything else belongs to the destination's owner.
            let hash = hash_open_file_handle(src_handle.as_raw(), stream.size, scratch)
                .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), &src_path))?;
            let existing =
                open_for_transfer(&dst_path, GENERIC_READ.0, FILE_SHARE_READ, read_flags)?;
            return match hash_open_file_handle(existing.as_raw(), stream.size, scratch) {
                Ok(existing_hash) if existing_hash == hash => Ok(identity(hash)),
                _ => Err(ExtendedOpError::with_details(
                    hresult_from_win32(ERROR_ALREADY_EXISTS.0),
                    S_OK.0,
                    &dst_path,
                    "The destination directory already owns a different stream with this name"
                        .to_owned(),
                )),
            };
        }
    };
    let copied = stream_handle_to_staged(
        ctx.ops,
        &StreamCopyArgs {
            src_handle: src_handle.as_raw(),
            stage_handle: dst_handle.as_raw(),
            src_label: &src_path,
            dst_ext,
            stage_ext: &dst_path,
            compute_hash: true,
        },
        ctx.cancelled,
        scratch,
    )
    .and_then(|(size, hash)| {
        if size == stream.size {
            Ok(identity(hash))
        } else {
            Err(drift_error(
                &src_path,
                "Directory stream changed size during copy".to_owned(),
            ))
        }
    });
    drop(dst_handle);
    if copied.is_err() {
        // This call created the partial stream, so removing it cannot touch anyone else's data.
        let _ = ctx.ops.delete_file(&dst_path);
    }
    copied
}

/// Removes one source directory while both identities and all directory-owned data are pinned.
fn remove_verified_dir(
    ops: &dyn ExtendedFsOps,
    entry: &CopiedDirEntry,
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    let (src_ext, dst_ext) = (entry.src_ext.as_str(), entry.dst_ext.as_str());
    let expected = &entry.pair;
    let unproven = |mut err: ExtendedOpError| {
        err.add_note(&format!(
            "The original directory was kept because {} could not be verified",
            strip_extended_length_prefix(dst_ext)
        ));
        err.path = strip_extended_length_prefix(src_ext);
        err
    };

    let (_dst_handle, dst_identity, _) =
        open_pinned_directory(dst_ext, 0, true).map_err(unproven)?;
    if dst_identity != expected.dst {
        return Err(unproven(drift_error(
            dst_ext,
            "The destination directory was replaced".to_owned(),
        )));
    }
    let dst_guards =
        guard_named_streams(dst_ext, &expected.named_streams, false).map_err(unproven)?;
    verify_guarded_stream_contents(dst_ext, &dst_guards, &expected.named_streams, scratch)
        .map_err(unproven)?;

    let (src_handle, src_identity, src_attributes) =
        open_pinned_directory(src_ext, DELETE.0 | FILE_WRITE_ATTRIBUTES.0, false)?;
    if src_identity != expected.src {
        return Err(drift_error(
            src_ext,
            "This directory replaced the one that was copied, so it was kept".to_owned(),
        ));
    }
    let src_guards = guard_named_streams(src_ext, &expected.named_streams, true)?;
    verify_stream_inventory(
        ops,
        src_ext,
        src_handle.as_raw(),
        &expected.named_streams,
        scratch,
    )?;
    verify_guarded_stream_contents(src_ext, &src_guards, &expected.named_streams, scratch)?;
    scratch.note_guard_handles(2 + dst_guards.len() + src_guards.len());
    ops.before_unlink_verified(src_ext, dst_ext);
    commit_verified_unlink(
        ops,
        src_ext,
        src_handle,
        src_attributes,
        &expected.named_streams,
        scratch,
    )
}

/// Unlinks a verified original. A new stream can be attached until the unlink is pending, so the
/// inventory is checked again afterwards and the removal withdrawn if anything was added.
fn commit_verified_unlink(
    ops: &dyn ExtendedFsOps,
    src_ext: &str,
    src_handle: OwnedHandle,
    src_attributes: u32,
    expected_streams: &[CopiedStreamIdentity],
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    let pending = PendingUnlink::mark(ops, src_handle.as_raw(), src_ext, src_attributes)?;
    if let Err(mut err) =
        verify_stream_inventory(ops, src_ext, src_handle.as_raw(), expected_streams, scratch)
    {
        pending.withdraw(ops, src_handle.as_raw(), src_ext, &mut err);
        return Err(err);
    }
    drop(src_handle);
    Ok(())
}

fn delete_verified_file_win32(
    ops: &dyn ExtendedFsOps,
    src_ext: &str,
    dst_ext: &str,
    expected_src: &CopiedFileIdentity,
    expected_dst: &CopiedFileIdentity,
    expected_streams: &[CopiedStreamIdentity],
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    let preserving = format!(
        "preserving source {}",
        strip_extended_length_prefix(src_ext)
    );
    // Streams too large to hash are covered by the file's change time. Without one there is no
    // evidence that they still match.
    if expected_streams.iter().any(|s| !s.hash_valid)
        && !(expected_src.change_time_valid && expected_dst.change_time_valid)
    {
        return Err(ExtendedOpError::with_details(
            hresult_from_win32(ERROR_NOT_SUPPORTED.0),
            S_OK.0,
            src_ext,
            "A large named stream cannot be verified on this filesystem; the source was kept"
                .to_owned(),
        ));
    }

    // 1. Pin the published destination and each of its streams FIRST, then compare. Pinning before
    //    reading the timestamps means any earlier writer has closed and is visible in them.
    let read_flags = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN;
    let dst_guard = open_for_transfer(
        dst_ext,
        GENERIC_READ.0 | FILE_READ_ATTRIBUTES.0,
        FILE_SHARE_READ,
        read_flags,
    )
    .map_err(|mut err| {
        err.add_note(&format!(
            "Published destination missing or inaccessible before cleanup; {preserving}"
        ));
        err
    })?;
    let dst_stream_guards = guard_named_streams(dst_ext, expected_streams, false)?;
    let (dst_info, dst_basic) = query_handle_file_info(dst_guard.as_raw())
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), dst_ext))?;
    if !handle_identity_matches(&dst_info, dst_basic.as_ref(), expected_dst) {
        return Err(drift_error(
            dst_ext,
            format!("Published destination changed before cleanup; {preserving}"),
        ));
    }
    if expected_dst.hash_valid {
        let actual_dst_hash =
            hash_open_file_handle(dst_guard.as_raw(), expected_dst.file_size, scratch)
                .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), dst_ext))?;
        if actual_dst_hash != expected_dst.content_hash {
            return Err(drift_error(
                dst_ext,
                format!("Published destination content changed before cleanup; {preserving}"),
            ));
        }
    }
    verify_stream_inventory(ops, dst_ext, dst_guard.as_raw(), expected_streams, scratch)?;
    verify_guarded_stream_contents(dst_ext, &dst_stream_guards, expected_streams, scratch)?;

    // 2. With the destination pinned, open the exact source exclusively. Verification and unlink run
    //    on this handle, so the path is never resolved again.
    let handle = open_for_transfer(
        src_ext,
        GENERIC_READ.0 | DELETE.0 | FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0,
        FILE_SHARE_NONE,
        read_flags,
    )?;
    let src_stream_guards = guard_named_streams(src_ext, expected_streams, true)?;
    let (info, basic) = query_handle_file_info(handle.as_raw())
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;
    if !handle_identity_matches(&info, basic.as_ref(), expected_src) {
        return Err(drift_error(
            src_ext,
            "The source changed after it was copied, so it was kept".to_owned(),
        ));
    }
    if expected_src.hash_valid {
        let actual_hash = hash_open_file_handle(handle.as_raw(), expected_src.file_size, scratch)
            .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;
        if actual_hash != expected_src.content_hash {
            return Err(drift_error(
                src_ext,
                "The source changed after it was copied, so it was kept".to_owned(),
            ));
        }
    }
    verify_stream_inventory(ops, src_ext, handle.as_raw(), expected_streams, scratch)?;
    verify_guarded_stream_contents(src_ext, &src_stream_guards, expected_streams, scratch)?;
    scratch.note_guard_handles(2 + dst_stream_guards.len() + src_stream_guards.len());

    ops.before_unlink_verified(src_ext, dst_ext);
    // The source handle closes (committing the unlink) before any destination guard is released.
    commit_verified_unlink(
        ops,
        src_ext,
        handle,
        info.dwFileAttributes,
        expected_streams,
        scratch,
    )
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
        need_manifest: bool,
        cancelled: &AtomicBool,
        scratch: &mut TransferScratch,
    ) -> std::result::Result<CopiedFilePair, ExtendedOpError> {
        copy_file_and_identify_staged(
            self,
            src_ext,
            dst_ext,
            replace_existing,
            need_manifest,
            cancelled,
            scratch,
        )
    }

    fn delete_verified_file(
        &self,
        src_ext: &str,
        dst_ext: &str,
        expected_src: &CopiedFileIdentity,
        expected_dst: &CopiedFileIdentity,
        expected_streams: &[CopiedStreamIdentity],
        scratch: &mut TransferScratch,
    ) -> std::result::Result<(), ExtendedOpError> {
        delete_verified_file_win32(
            self,
            src_ext,
            dst_ext,
            expected_src,
            expected_dst,
            expected_streams,
            scratch,
        )
    }

    fn delete_file(&self, path_ext: &str) -> i32 {
        let ext_w = to_wide_null(path_ext);
        // SAFETY: Deleting extended-length file path.
        if unsafe { DeleteFileW(PCWSTR(ext_w.as_ptr())).is_ok() } {
            S_OK.0
        } else {
            // SAFETY: Capturing immediate Win32 error.
            delete_if_read_only(path_ext, unsafe { GetLastError().0 })
        }
    }

    fn remove_empty_dir(&self, dir_ext: &str) -> i32 {
        let ext_w = to_wide_null(dir_ext);
        // SAFETY: Removing emptied directory (or directory reparse point itself without recursion).
        if unsafe { RemoveDirectoryW(PCWSTR(ext_w.as_ptr())).is_ok() } {
            S_OK.0
        } else {
            // SAFETY: Capturing immediate Win32 error.
            delete_if_read_only(dir_ext, unsafe { GetLastError().0 })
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
        // Preserve same-volume fast rename while routing cross-volume file moves (`ERROR_NOT_SAME_DEVICE`)
        // through our staged, stream-preserving, destination-verified transfer path.
        let flags = if replace_existing {
            MOVEFILE_REPLACE_EXISTING
        } else {
            Default::default()
        };
        // SAFETY: Attempting same-volume move on extended-length paths.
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
    scratch: &mut TransferScratch,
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
        let need_manifest = manifest.is_some();
        let pair = ctx.ops.copy_file_and_identify(
            src_ext,
            dst_ext,
            ctx.replace_existing,
            need_manifest,
            ctx.cancelled,
            scratch,
        )?;
        if let Some(m) = manifest.as_deref_mut() {
            match parent_dir {
                Some((idx, name)) => m.push_file(Some(idx), name, None, pair)?,
                None => m.push_file(None, src_ext, Some(dst_ext), pair)?,
            }
        }
        return Ok(());
    }

    // Open enumeration before creating destination so first-read denial fails before side effects.
    let mut dir_enum = ctx
        .ops
        .open_dir_enum(src_ext)
        .map_err(|e| ExtendedOpError::new(hresult_from_win32(e), src_ext))?;

    // Both directories stay pinned against rename and removal until their children are copied.
    let pinned = copy_directory_shell(ctx, src_ext, dst_ext, manifest.is_some(), scratch)?;
    let this_dir_idx = if let Some(m) = manifest.as_deref_mut() {
        Some(m.push_dir(src_ext.to_owned(), dst_ext.to_owned(), pinned.pair.clone())?)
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
                        scratch,
                    )?;
                }
            }
            Err(e) => {
                return Err(ExtendedOpError::new(hresult_from_win32(e), src_ext));
            }
        }
    }
    pinned.finish(ctx.ops);
    Ok(())
}

fn copy_tree_extended_with_ops_scratch(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
    manifest: Option<&mut CopyManifest>,
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    let src_ext = extended_length_path(src_path);
    let dst_ext = extended_length_path(dst_path);
    let ctx = ExtendedCopyCtx {
        replace_existing,
        cancelled,
        ops,
    };
    copy_tree_extended_inner(&src_ext, &dst_ext, None, &ctx, manifest, scratch)
}

#[cfg(test)]
fn copy_tree_extended_with_ops(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
    manifest: Option<&mut CopyManifest>,
) -> std::result::Result<(), ExtendedOpError> {
    let mut scratch = TransferScratch::new();
    copy_tree_extended_with_ops_scratch(
        src_path,
        dst_path,
        replace_existing,
        cancelled,
        ops,
        manifest,
        &mut scratch,
    )
}

fn copy_tree_extended(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    copy_tree_extended_with_ops_scratch(
        src_path,
        dst_path,
        replace_existing,
        cancelled,
        &Win32ExtendedFs,
        None,
        scratch,
    )
}

fn cleanup_copied_manifest(
    manifest: &CopyManifest,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    fn record(first_err: &mut Option<ExtendedOpError>, err: ExtendedOpError) {
        if let Some(primary) = first_err.as_mut() {
            primary.extra_failures.push(err.into_failure());
        } else {
            *first_err = Some(err);
        }
    }
    // Cancelling part-way leaves a mix of moved and kept items, so say what already happened.
    fn interrupted(
        path_ext: &str,
        removed: usize,
        first_err: Option<ExtendedOpError>,
    ) -> ExtendedOpError {
        let mut err = ExtendedOpError::new(hresult_from_win32(ERROR_CANCELLED.0), path_ext);
        if removed > 0 {
            err.add_note(&format!(
                "Cancelled after {removed} verified originals were removed; their copies remain \
                 at the destination"
            ));
        }
        if let Some(mut prior) = first_err {
            let extra = std::mem::take(&mut prior.extra_failures);
            err.extra_failures.push(prior.into_failure());
            err.extra_failures.extend(extra);
        }
        err
    }

    let mut first_err: Option<ExtendedOpError> = None;
    let mut removed = 0usize;

    for entry in &manifest.files {
        let (src_ext, dst_ext) = manifest.resolve_file_paths(entry);
        if cancelled.load(Ordering::Acquire) {
            return Err(interrupted(&src_ext, removed, first_err));
        }
        match ops.delete_verified_file(
            &src_ext,
            &dst_ext,
            &entry.src_identity,
            &entry.dst_identity,
            &entry.named_streams,
            scratch,
        ) {
            Ok(()) => removed += 1,
            Err(err) => record(&mut first_err, err),
        }
    }

    // Remove directories in reverse (post-order) only when completely empty.
    for entry in manifest.dirs.iter().rev() {
        if cancelled.load(Ordering::Acquire) {
            return Err(interrupted(&entry.src_ext, removed, first_err));
        }
        match remove_verified_dir(ops, entry, scratch) {
            Ok(()) => removed += 1,
            // An ancestor that still holds an already reported item adds no information.
            Err(err)
                if first_err.is_some()
                    && err.hresult == hresult_from_win32(ERROR_DIR_NOT_EMPTY.0) => {}
            Err(err) => record(&mut first_err, err),
        }
    }

    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn move_extended_with_ops_scratch(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
    manifest_max_bytes: usize,
    scratch: &mut TransferScratch,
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
            copy_tree_extended_with_ops_scratch(
                &src_ext,
                &dst_ext,
                replace_existing,
                cancelled,
                ops,
                Some(&mut manifest),
                scratch,
            )?;
            ops.before_move_cleanup(&src_ext, &dst_ext);
            cleanup_copied_manifest(&manifest, cancelled, ops, scratch).map_err(|mut err| {
                if err.details.is_empty() {
                    err.add_note(&format!(
                        "The copy at {} is complete; items that could not be verified were kept",
                        strip_extended_length_prefix(&dst_ext)
                    ));
                }
                err
            })?;
            Ok(Some(manifest))
        }
        Err(err) => Err(ExtendedOpError::new(hresult_from_win32(err), &src_ext)),
    }
}

#[cfg(test)]
fn move_extended_with_ops(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
    ops: &dyn ExtendedFsOps,
    manifest_max_bytes: usize,
) -> std::result::Result<Option<CopyManifest>, ExtendedOpError> {
    let mut scratch = TransferScratch::new();
    move_extended_with_ops_scratch(
        src_path,
        dst_path,
        replace_existing,
        cancelled,
        ops,
        manifest_max_bytes,
        &mut scratch,
    )
}

fn move_extended(
    src_path: &str,
    dst_path: &str,
    replace_existing: bool,
    cancelled: &AtomicBool,
    scratch: &mut TransferScratch,
) -> std::result::Result<(), ExtendedOpError> {
    move_extended_with_ops_scratch(
        src_path,
        dst_path,
        replace_existing,
        cancelled,
        &Win32ExtendedFs,
        K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        scratch,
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
            f.details = if f.details.is_empty() {
                msg.clone()
            } else {
                format!("{}; {msg}", f.details)
            };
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
    /// The Shell was stopped because it would have deleted an item instead of recycling it.
    recycling_refused: bool,
}

#[implement(IFileOperationProgressSink)]
struct ProgressSink {
    event_poster: Arc<EventPoster>,
    operation_id: u64,
    operation: BridgeFileOpKind,
    cancelled: Arc<AtomicBool>,
    recycle: bool,
    state: Mutex<SinkState>,
}

impl ProgressSink {
    fn new(
        event_poster: Arc<EventPoster>,
        operation_id: u64,
        operation: BridgeFileOpKind,
        cancelled: Arc<AtomicBool>,
        recycle: bool,
    ) -> Self {
        Self {
            event_poster,
            operation_id,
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
                recycling_refused: false,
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
            self.operation_id,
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
                let mut st = self.state.lock();
                let details = if st.recycling_refused {
                    K_NO_RECYCLE_BIN.to_owned()
                } else {
                    String::new()
                };
                st.failures.push(BridgeFileOpFailure {
                    path: p,
                    hresult: hr.0,
                    cleanup_hresult: S_OK.0,
                    details,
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

    fn PreDeleteItem(&self, dwflags: u32, psiitem: Ref<'_, IShellItem>) -> Result<()> {
        if self.recycle && dwflags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            // The Shell is about to delete this for good, and with its dialogs off it does not
            // ask. An error is the only answer that stops it; it also ends the whole phase.
            // `PostDeleteItem` then records the failure.
            self.state.lock().recycling_refused = true;
            return Err(windows_core::Error::from_hresult(HRESULT(
                hresult_from_win32(ERROR_NOT_SUPPORTED.0),
            )));
        }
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
            self.operation_id,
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

struct PendingTerminal {
    event: FileOpPostedEvent,
    dispatched: bool,
}

struct DeliveryInbox {
    latest_progress: Option<FileOpPostedEvent>,
    pending_terminals: VecDeque<PendingTerminal>,
}

struct EventPoster {
    event_window: Mutex<BridgeHwnd>,
    throttle: Mutex<ProgressThrottle>,
    inbox: Mutex<DeliveryInbox>,
    test_hooks: Arc<Mutex<FileOpsTestHooks>>,
}

impl EventPoster {
    fn new(test_hooks: Arc<Mutex<FileOpsTestHooks>>) -> Self {
        Self {
            event_window: Mutex::new(BridgeHwnd(0)),
            throttle: Mutex::new(ProgressThrottle {
                last_post: None,
                posted: false,
                quantified_posted: false,
            }),
            inbox: Mutex::new(DeliveryInbox {
                latest_progress: None,
                pending_terminals: VecDeque::new(),
            }),
            test_hooks,
        }
    }

    fn set_hwnd(&self, hwnd: BridgeHwnd) {
        *self.event_window.lock() = hwnd;
    }

    fn hwnd(&self) -> HWND {
        HWND(self.event_window.lock().0 as *mut c_void)
    }

    fn try_post_to_window(&self, event: &FileOpPostedEvent, is_terminal: bool) -> bool {
        let target = self.hwnd();
        if target.0.is_null() {
            return false;
        }
        if is_terminal {
            let injected_fail = {
                let hooks = self.test_hooks.lock();
                hooks.fail_terminal_posts.as_ref().is_some_and(|counter| {
                    counter
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                        .is_ok()
                })
            };
            if injected_fail {
                return false;
            }
        }
        let payload = Box::new(event.clone());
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
            return false;
        }
        true
    }

    fn post(
        &self,
        operation_id: u64,
        event: BridgeFileOpEvent,
        reversible: Option<ReversibleOperation>,
    ) {
        self.post_with_outcomes(operation_id, event, reversible, Vec::new());
    }

    /// Posts an event and returns `true` when `PostMessageW` delivered it.
    /// Terminal events are retained durably in `inbox.pending_terminals` until consumed
    /// or reconciled on teardown; non-terminal progress retains at most one latest snapshot.
    fn post_with_outcomes(
        &self,
        operation_id: u64,
        event: BridgeFileOpEvent,
        reversible: Option<ReversibleOperation>,
        history_outcomes: Vec<HistoryRootOutcome>,
    ) -> bool {
        let is_terminal = matches!(
            event.kind,
            BridgeFileOpEventKind::Completed | BridgeFileOpEventKind::Cancelled
        );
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
                    return false;
                }
                th.last_post = Some(now);
                th.posted = true;
                th.quantified_posted |= event.total > 0;
            }
            _ => {}
        }

        let posted = FileOpPostedEvent {
            operation_id,
            bridge: event,
            reversible_operation: reversible,
            history_outcomes,
        };

        if !is_terminal {
            // Overwrite any superseded progress snapshot; never accumulate progress backlog.
            self.inbox.lock().latest_progress = Some(posted.clone());
            return self.try_post_to_window(&posted, false);
        }

        // Terminal outcome: drop superseded progress and retain terminal durably until consumed.
        {
            let mut inbox = self.inbox.lock();
            inbox.latest_progress = None;
            inbox.pending_terminals.push_back(PendingTerminal {
                event: posted.clone(),
                dispatched: false,
            });
        }
        let delivered = self.try_post_to_window(&posted, true);
        if delivered {
            let mut inbox = self.inbox.lock();
            if let Some(entry) = inbox
                .pending_terminals
                .iter_mut()
                .rev()
                .find(|e| e.event.operation_id == operation_id && !e.dispatched)
            {
                entry.dispatched = true;
            }
        }
        delivered
    }

    fn has_undispatched_terminals(&self) -> bool {
        self.inbox
            .lock()
            .pending_terminals
            .iter()
            .any(|e| !e.dispatched)
    }

    fn flush_undispatched(&self) -> usize {
        let to_retry: Vec<FileOpPostedEvent> = {
            let inbox = self.inbox.lock();
            inbox
                .pending_terminals
                .iter()
                .filter(|e| !e.dispatched)
                .map(|e| e.event.clone())
                .collect()
        };
        let mut sent = 0usize;
        for ev in to_retry {
            if self.try_post_to_window(&ev, true) {
                sent += 1;
                let mut inbox = self.inbox.lock();
                if let Some(entry) = inbox
                    .pending_terminals
                    .iter_mut()
                    .find(|e| e.event.operation_id == ev.operation_id && !e.dispatched)
                {
                    entry.dispatched = true;
                }
            }
        }
        sent
    }

    fn redeliver_pending_terminals(&self) -> usize {
        let snapshot: Vec<FileOpPostedEvent> = {
            let inbox = self.inbox.lock();
            inbox
                .pending_terminals
                .iter()
                .map(|e| e.event.clone())
                .collect()
        };
        let mut sent = 0usize;
        for ev in snapshot {
            if self.try_post_to_window(&ev, true) {
                sent += 1;
                let mut inbox = self.inbox.lock();
                if let Some(entry) = inbox
                    .pending_terminals
                    .iter_mut()
                    .find(|e| e.event.operation_id == ev.operation_id)
                {
                    entry.dispatched = true;
                }
            }
        }
        sent
    }

    fn mark_consumed(&self, event: &FileOpPostedEvent) {
        let mut inbox = self.inbox.lock();
        if event.operation_id != 0 {
            inbox
                .pending_terminals
                .retain(|e| e.event.operation_id != event.operation_id);
        } else if event.bridge.undo_token != 0 {
            inbox
                .pending_terminals
                .retain(|e| e.event.bridge.undo_token != event.bridge.undo_token);
        }
    }

    fn drain_all_pending_terminals(&self) -> Vec<FileOpPostedEvent> {
        let mut inbox = self.inbox.lock();
        inbox.latest_progress = None;
        inbox.pending_terminals.drain(..).map(|e| e.event).collect()
    }

    fn drain_undispatched_terminals(&self) -> Vec<FileOpPostedEvent> {
        let mut inbox = self.inbox.lock();
        let mut drained = Vec::new();
        let mut remaining = VecDeque::new();
        while let Some(entry) = inbox.pending_terminals.pop_front() {
            if entry.dispatched {
                remaining.push_back(entry);
            } else {
                drained.push(entry.event);
            }
        }
        inbox.pending_terminals = remaining;
        drained
    }

    fn pending_terminal_count(&self) -> usize {
        self.inbox.lock().pending_terminals.len()
    }

    fn has_retained_progress(&self) -> bool {
        self.inbox.lock().latest_progress.is_some()
    }
}

struct WorkerWakeEvent(OwnedHandle);

// SAFETY: Win32 Event handles are thread-safe kernel objects (`SetEvent` / `MsgWaitForMultipleObjects`).
unsafe impl Send for WorkerWakeEvent {}
// SAFETY: Win32 Event handles are thread-safe kernel objects (`SetEvent` / `MsgWaitForMultipleObjects`).
unsafe impl Sync for WorkerWakeEvent {}

impl WorkerWakeEvent {
    fn new() -> Option<Self> {
        // SAFETY: Creating an unnamed auto-reset kernel event for durable worker wakeup.
        let raw = unsafe { CreateEventW(None, false, false, None).ok()? };
        OwnedHandle::from_raw(raw).map(Self)
    }

    fn signal(&self) {
        // SAFETY: Signaling owned Win32 Event handle.
        unsafe {
            let _ = SetEvent(self.0.as_raw());
        }
    }

    fn as_raw(&self) -> HANDLE {
        self.0.as_raw()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerLifecycle {
    NotStarted,
    Starting,
    Ready { thread_id: u32 },
    Failed { hresult: i32 },
    Stopped,
}

struct QueueState {
    queue: VecDeque<QueuedRequest>,
    executing: bool,
    lifecycle: WorkerLifecycle,
    max_queued: usize,
    wake_needed: bool,
}

fn settle_rejected_request(
    poster: &EventPoster,
    req: &QueuedRequest,
    kind: BridgeFileOpEventKind,
    hresult: i32,
    details: String,
) -> (FileOpPostedEvent, bool) {
    let failures = if kind == BridgeFileOpEventKind::Cancelled {
        Vec::new()
    } else if req.bridge.sources.is_empty() {
        vec![BridgeFileOpFailure {
            path: req.bridge.destination.clone(),
            hresult,
            cleanup_hresult: S_OK.0,
            details,
        }]
    } else {
        req.bridge
            .sources
            .iter()
            .map(|s| BridgeFileOpFailure {
                path: s.clone(),
                hresult,
                cleanup_hresult: S_OK.0,
                details: details.clone(),
            })
            .collect()
    };
    let total = req
        .history_root_count
        .max(req.restore_paths.len())
        .max(req.bridge.batch_rename_pairs.len())
        .max(req.bridge.sources.len()) as u32;
    let outcomes = retryable_outcomes(req);
    let ev = BridgeFileOpEvent {
        kind,
        operation: req.bridge.kind,
        current_item: String::new(),
        completed: 0,
        total,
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
    };
    let posted_copy = FileOpPostedEvent {
        operation_id: req.operation_id,
        bridge: ev.clone(),
        reversible_operation: None,
        history_outcomes: outcomes.clone(),
    };
    let delivered = poster.post_with_outcomes(req.operation_id, ev, None, outcomes);
    (posted_copy, delivered)
}

/// STA COM file operations controller with Undo/Redo history reconciliation.
pub struct FileOperations {
    poster: Arc<EventPoster>,
    worker_thread_id: Arc<AtomicU32>,
    worker: Mutex<Option<JoinHandle<()>>>,
    pre_mutation_hook: Arc<Mutex<Option<BridgePreMutationHook>>>,
    queue_state: Arc<Mutex<QueueState>>,
    ready_cv: Arc<Condvar>,
    wake_event: Arc<Option<WorkerWakeEvent>>,
    stopping: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
    history: Mutex<UndoRedoReconciler>,
    next_operation_id: AtomicU64,
    test_hooks: Arc<Mutex<FileOpsTestHooks>>,
}

impl Default for FileOperations {
    fn default() -> Self {
        Self::new()
    }
}

impl FileOperations {
    #[must_use]
    pub fn new() -> Self {
        let test_hooks = Arc::new(Mutex::new(FileOpsTestHooks::default()));
        Self {
            poster: Arc::new(EventPoster::new(Arc::clone(&test_hooks))),
            worker_thread_id: Arc::new(AtomicU32::new(0)),
            worker: Mutex::new(None),
            pre_mutation_hook: Arc::new(Mutex::new(None)),
            queue_state: Arc::new(Mutex::new(QueueState {
                queue: VecDeque::new(),
                executing: false,
                lifecycle: WorkerLifecycle::NotStarted,
                max_queued: K_DEFAULT_MAX_QUEUED_FILE_OPS,
                wake_needed: false,
            })),
            ready_cv: Arc::new(Condvar::new()),
            wake_event: Arc::new(WorkerWakeEvent::new()),
            stopping: Arc::new(AtomicBool::new(false)),
            cancel_requested: Arc::new(AtomicBool::new(false)),
            history: Mutex::new(UndoRedoReconciler::new()),
            next_operation_id: AtomicU64::new(1),
            test_hooks,
        }
    }

    #[doc(hidden)]
    pub fn set_test_hooks(&self, hooks: FileOpsTestHooks) {
        if let Some(cap) = hooks.max_queued_override {
            self.queue_state.lock().max_queued = cap;
        }
        *self.test_hooks.lock() = hooks;
    }

    #[must_use]
    pub fn pending_terminal_count(&self) -> usize {
        self.poster.pending_terminal_count()
    }

    #[must_use]
    pub fn has_retained_progress(&self) -> bool {
        self.poster.has_retained_progress()
    }

    #[must_use]
    pub fn pending_history_token_count(&self) -> usize {
        self.history.lock().pending_token_count()
    }

    /// Retries any terminal notifications whose prior `PostMessageW` failed.
    pub fn retry_pending_notifications(&self) -> usize {
        self.poster.flush_undispatched()
    }

    /// Re-dispatches all unconsumed terminal notifications to the UI HWND (idempotent).
    #[doc(hidden)]
    pub fn redeliver_pending_terminals(&self) -> usize {
        self.poster.redeliver_pending_terminals()
    }

    pub fn record_completed_event(&self, event: &FileOpPostedEvent) -> HistoryReconcileResult {
        if !matches!(
            event.bridge.kind,
            BridgeFileOpEventKind::Completed | BridgeFileOpEventKind::Cancelled
        ) {
            return HistoryReconcileResult::default();
        }
        self.poster.mark_consumed(event);
        let mut hist = self.history.lock();
        if event.bridge.undo_token != 0 {
            let cancelled = event.bridge.kind == BridgeFileOpEventKind::Cancelled;
            return hist.reconcile_terminal_outcomes(
                event.bridge.undo_token,
                cancelled,
                &event.history_outcomes,
            );
        }
        // A cancelled operation still moved, renamed or recycled whatever it lists here.
        if let Some(op) = &event.reversible_operation {
            let _ = hist.record_completed_normal_with_id(event.operation_id, op.clone());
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

    fn alloc_operation_id(&self) -> u64 {
        let id = self.next_operation_id.fetch_add(1, Ordering::Relaxed);
        if id == 0 {
            self.next_operation_id.fetch_add(1, Ordering::Relaxed)
        } else {
            id
        }
    }

    fn wake_worker(&self, tid: u32) {
        let injected_wake_fail = {
            let hooks = self.test_hooks.lock();
            hooks.fail_worker_wakes.as_ref().is_some_and(|counter| {
                counter
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                    .is_ok()
            })
        };
        let post_ok = if injected_wake_fail || tid == 0 {
            false
        } else {
            // SAFETY: Waking the STA worker thread's message loop with our custom request ID.
            unsafe {
                PostThreadMessageW(tid, K_WM_APP_FILE_OPERATION_REQUEST, WPARAM(0), LPARAM(0))
                    .is_ok()
            }
        };
        // Always signal durable kernel wake event when `PostThreadMessageW` fails (or as backup).
        if !post_ok && let Some(ev) = self.wake_event.as_ref() {
            ev.signal();
        }
    }

    fn enqueue_internal(&self, mut req: QueuedRequest) {
        req.operation_id = self.alloc_operation_id();
        let op_id = req.operation_id;
        let op_kind = req.bridge.kind;

        enum Admission {
            Admitted(Option<u32>),
            Rejected {
                kind: BridgeFileOpEventKind,
                hresult: i32,
                details: String,
                worker_absent: bool,
            },
        }

        let decision = {
            let mut qs = self.queue_state.lock();
            if self.stopping.load(Ordering::Acquire) {
                Admission::Rejected {
                    kind: BridgeFileOpEventKind::Cancelled,
                    hresult: hresult_from_win32(ERROR_CANCELLED.0),
                    details: "File operations worker is stopping".to_owned(),
                    worker_absent: true,
                }
            } else {
                match qs.lifecycle {
                    WorkerLifecycle::Failed { hresult } => Admission::Rejected {
                        kind: BridgeFileOpEventKind::Completed,
                        hresult,
                        details: "File operations worker failed to initialize".to_owned(),
                        worker_absent: true,
                    },
                    WorkerLifecycle::Stopped => Admission::Rejected {
                        kind: BridgeFileOpEventKind::Cancelled,
                        hresult: hresult_from_win32(ERROR_CANCELLED.0),
                        details: "File operations worker is stopped".to_owned(),
                        worker_absent: true,
                    },
                    WorkerLifecycle::NotStarted
                    | WorkerLifecycle::Starting
                    | WorkerLifecycle::Ready { .. } => {
                        if qs.queue.len() >= qs.max_queued {
                            Admission::Rejected {
                                kind: BridgeFileOpEventKind::Completed,
                                hresult: hresult_from_win32(ERROR_BUSY.0),
                                details: "File operation queue is full".to_owned(),
                                worker_absent: !matches!(
                                    qs.lifecycle,
                                    WorkerLifecycle::Ready { .. }
                                ),
                            }
                        } else {
                            let tid = match qs.lifecycle {
                                WorkerLifecycle::Ready { thread_id } => Some(thread_id),
                                _ => None,
                            };
                            qs.queue.push_back(req.clone());
                            qs.wake_needed = true;
                            Admission::Admitted(tid)
                        }
                    }
                }
            }
        };

        match decision {
            Admission::Admitted(tid_opt) => {
                self.poster.post(
                    op_id,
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
                if let Some(tid) = tid_opt {
                    self.wake_worker(tid);
                }
            }
            Admission::Rejected {
                kind,
                hresult,
                details,
                worker_absent,
            } => {
                let (posted, delivered) =
                    settle_rejected_request(&self.poster, &req, kind, hresult, details);
                if !delivered && worker_absent {
                    // No live worker will retry delivery, so reconcile history immediately
                    // rather than stranding pending undo/redo tokens.
                    let _ = self.record_completed_event(&posted);
                }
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
        if let Some(existing) = worker_slot.take() {
            let active = matches!(
                self.queue_state.lock().lifecycle,
                WorkerLifecycle::Starting | WorkerLifecycle::Ready { .. }
            );
            if active {
                *worker_slot = Some(existing);
                return false;
            }
            let _ = existing.join();
        }

        self.poster.set_hwnd(event_window);
        self.stopping.store(false, Ordering::Release);
        self.cancel_requested.store(false, Ordering::Release);
        self.worker_thread_id.store(0, Ordering::Release);
        {
            let mut qs = self.queue_state.lock();
            qs.lifecycle = WorkerLifecycle::Starting;
        }

        let poster = Arc::clone(&self.poster);
        let worker_tid = Arc::clone(&self.worker_thread_id);
        let hook = Arc::clone(&self.pre_mutation_hook);
        let queue_state = Arc::clone(&self.queue_state);
        let ready_cv = Arc::clone(&self.ready_cv);
        let wake_event = Arc::clone(&self.wake_event);
        let stopping = Arc::clone(&self.stopping);
        let cancel_requested = Arc::clone(&self.cancel_requested);
        let test_hooks = Arc::clone(&self.test_hooks);

        let handle = thread::spawn(move || {
            worker_main(WorkerMainArgs {
                poster,
                worker_tid,
                pre_mutation_hook: hook,
                queue_state,
                ready_cv,
                wake_event,
                stopping,
                cancel_requested,
                test_hooks,
            });
        });

        let final_state = {
            let mut qs = self.queue_state.lock();
            while qs.lifecycle == WorkerLifecycle::Starting {
                self.ready_cv.wait(&mut qs);
            }
            qs.lifecycle
        };

        match final_state {
            WorkerLifecycle::Ready { .. } => {
                *worker_slot = Some(handle);
                true
            }
            WorkerLifecycle::Failed { .. }
            | WorkerLifecycle::Stopped
            | WorkerLifecycle::NotStarted
            | WorkerLifecycle::Starting => {
                let _ = handle.join();
                self.worker_thread_id.store(0, Ordering::Release);
                // Reconcile any undispatched failed-start settlements so no history tokens strand.
                for ev in self.poster.drain_undispatched_terminals() {
                    let _ = self.record_completed_event(&ev);
                }
                false
            }
        }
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
        if let Some(ev) = self.wake_event.as_ref() {
            ev.signal();
        }

        let handle = self.worker.lock().take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        self.worker_thread_id.store(0, Ordering::Release);

        // Drain any unexecuted queued requests and mark worker stopped.
        let leftover: Vec<QueuedRequest> = {
            let mut qs = self.queue_state.lock();
            qs.executing = false;
            qs.wake_needed = false;
            if !matches!(qs.lifecycle, WorkerLifecycle::Failed { .. }) {
                qs.lifecycle = WorkerLifecycle::Stopped;
            }
            qs.queue.drain(..).collect()
        };
        for req in leftover {
            let _ = settle_rejected_request(
                &self.poster,
                &req,
                BridgeFileOpEventKind::Cancelled,
                hresult_from_win32(ERROR_CANCELLED.0),
                String::new(),
            );
        }

        // Safely reconcile any unconsumed terminal outcomes on teardown so committed
        // mutations and undo/redo tokens are never lost even when PostMessageW failed.
        for ev in self.poster.drain_all_pending_terminals() {
            let _ = self.record_completed_event(&ev);
        }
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
    test_hooks: Arc<Mutex<FileOpsTestHooks>>,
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

struct WorkerMainArgs {
    poster: Arc<EventPoster>,
    worker_tid: Arc<AtomicU32>,
    pre_mutation_hook: Arc<Mutex<Option<BridgePreMutationHook>>>,
    queue_state: Arc<Mutex<QueueState>>,
    ready_cv: Arc<Condvar>,
    wake_event: Arc<Option<WorkerWakeEvent>>,
    stopping: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
    test_hooks: Arc<Mutex<FileOpsTestHooks>>,
}

fn worker_main(args: WorkerMainArgs) {
    let WorkerMainArgs {
        poster,
        worker_tid,
        pre_mutation_hook,
        queue_state,
        ready_cv,
        wake_event,
        stopping,
        cancel_requested,
        test_hooks,
    } = args;

    let injected_com_err = test_hooks.lock().com_init_error;
    let co_guard = if injected_com_err.is_none() {
        Some(CoInitGuard::sta())
    } else {
        None
    };
    let com_failure_hr = if let Some(hr) = injected_com_err {
        Some(hr)
    } else if let Some(ref guard) = co_guard
        && !guard.is_valid()
    {
        Some(guard.hr().0)
    } else {
        None
    };

    if let Some(hr) = com_failure_hr {
        let pre_queued: Vec<QueuedRequest> = {
            let mut qs = queue_state.lock();
            qs.lifecycle = WorkerLifecycle::Failed { hresult: hr };
            qs.wake_needed = false;
            qs.queue.drain(..).collect()
        };
        for req in pre_queued {
            let _ = settle_rejected_request(
                &poster,
                &req,
                BridgeFileOpEventKind::Completed,
                hr,
                "COM STA initialization failed".to_owned(),
            );
        }
        ready_cv.notify_all();
        return;
    }

    // SAFETY: Querying current OS thread ID and creating its Win32 message queue BEFORE publishing Ready.
    let tid = unsafe { GetCurrentThreadId() };
    // SAFETY: Ensuring the message queue exists before signalling readiness to `start()`.
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
    }
    worker_tid.store(tid, Ordering::Release);
    {
        let mut qs = queue_state.lock();
        qs.lifecycle = WorkerLifecycle::Ready { thread_id: tid };
        if !qs.queue.is_empty() {
            qs.wake_needed = true;
            if let Some(ev) = wake_event.as_ref() {
                ev.signal();
            }
        }
    }
    ready_cv.notify_all();

    let ctx = WorkerCtx {
        poster: Arc::clone(&poster),
        pre_mutation_hook,
        stopping: Arc::clone(&stopping),
        cancel_requested: Arc::clone(&cancel_requested),
        test_hooks,
    };

    let wait_handles: [HANDLE; 1] = match wake_event.as_ref() {
        Some(ev) => [ev.as_raw()],
        None => [HANDLE::default()],
    };
    let has_wake_handle = wake_event.is_some();

    let mut quit_seen = false;
    while !stopping.load(Ordering::Acquire) && !quit_seen {
        // 1. Pump all pending STA/COM messages without blocking.
        let mut msg = MSG::default();
        // SAFETY: Draining STA thread message queue via `PeekMessageW`.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            if msg.message == WM_QUIT {
                quit_seen = true;
                break;
            }
            if msg.message != K_WM_APP_FILE_OPERATION_REQUEST {
                // SAFETY: Dispatching COM STA RPC/window messages on the worker apartment.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        if stopping.load(Ordering::Acquire) || quit_seen {
            break;
        }

        // 2. Retry any previously failed terminal PostMessageW deliveries.
        let _ = poster.flush_undispatched();

        // 3. Execute all queued file operations in FIFO order.
        loop {
            if stopping.load(Ordering::Acquire) {
                break;
            }
            let next_req = {
                let mut qs = queue_state.lock();
                let Some(req) = qs.queue.pop_front() else {
                    qs.wake_needed = false;
                    cancel_requested.store(false, Ordering::Release);
                    break;
                };
                qs.executing = true;
                req
            };
            execute_request_contained(&ctx, next_req);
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

        if stopping.load(Ordering::Acquire) || quit_seen {
            break;
        }

        // 4. Wait durably for either a Win32 message, our kernel wake event, or retry timeout.
        let needs_retry = poster.has_undispatched_terminals() || queue_state.lock().wake_needed;
        let timeout_ms = if needs_retry || !has_wake_handle {
            K_WORKER_RETRY_POLL_MS
        } else {
            INFINITE
        };
        // SAFETY: Sleeping alertably on both `wake_event` and STA `QS_ALLINPUT` messages.
        unsafe {
            let handles = if has_wake_handle {
                Some(&wait_handles[..])
            } else {
                None
            };
            let _ = MsgWaitForMultipleObjects(handles, false, timeout_ms, QS_ALLINPUT);
        }
    }

    drop(co_guard);
}

/// For a request that was not carried out.
fn retryable_outcomes(req: &QueuedRequest) -> Vec<HistoryRootOutcome> {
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

/// Everything can be tried again, except what has left the Recycle Bin: an undo that can never
/// work would block the ones before it. Looks at the disk, so not for the UI thread.
fn all_retryable_outcomes(req: &QueuedRequest) -> Vec<HistoryRootOutcome> {
    let mut outcomes = retryable_outcomes(req);
    if req.bridge.kind == BridgeFileOpKind::Restore {
        for (entry, item) in outcomes.iter_mut().zip(&req.restore_paths) {
            if recycled_item_is_gone(&item.shell_item_id) {
                entry.outcome = HistoryItemOutcome::Irreversible {
                    reason: K_LEFT_RECYCLE_BIN.to_owned(),
                };
            }
        }
    }
    outcomes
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
            let mut text = "Operation cancelled".to_owned();
            if event.completed > 0 {
                text.push_str(&format!(
                    " ({} of {} completed)",
                    event.completed, event.total
                ));
            }
            // An item that was refused before the cancel would otherwise go unnoticed.
            if let Some(refused) = event.failures.iter().find(|f| !f.details.is_empty()) {
                text.push_str(&format!(". {}", refused.details));
            }
            text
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

/// Runs one request. A panic ends that request with a reported failure instead of
/// ending the worker, which would leave every later file operation waiting forever.
fn execute_request_contained(ctx: &WorkerCtx, req: QueuedRequest) {
    let settle_copy = req.clone();
    let outcome =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_request(ctx, req)));
    if outcome.is_err() {
        let _ = settle_rejected_request(
            &ctx.poster,
            &settle_copy,
            BridgeFileOpEventKind::Completed,
            E_UNEXPECTED.0,
            "The operation stopped unexpectedly and may be partly done".to_owned(),
        );
    }
}

fn execute_request(ctx: &WorkerCtx, mut req: QueuedRequest) {
    if let Some(remaining) = ctx.test_hooks.lock().panic_in_requests.clone()
        && remaining
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
    {
        panic!("injected file operation panic");
    }
    if req.cancelled_before_start {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = req.bridge.sources.len().max(1) as u32;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster
            .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(&req));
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
                .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(&req));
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
                .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(&req));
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
                .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(&req));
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
            ev.total = (planned_src_count + rejected_sources.len()).max(1) as u32;
            ev.failures = rejected_sources;
            ctx.poster.post(req.operation_id, ev, None);
            return;
        };
        req.bridge.sources = plan.iter().map(|i| i.source.clone()).collect();
        req.transfer_plan = plan;
        skipped = (planned_src_count - req.bridge.sources.len()) as u32 + same_folder_move_noops;
        if req.bridge.sources.is_empty() {
            let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
            ev.total = (planned_src_count
                + same_folder_move_noops as usize
                + rejected_sources.len()) as u32;
            ev.percent = if rejected_sources.is_empty() { 100 } else { 0 };
            ev.failures = rejected_sources;
            ev.skipped = skipped;
            ctx.poster.post(req.operation_id, ev, None);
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
        // Nothing is asked about an item that has left the Recycle Bin: there is nothing to put in
        // the place of the file that is there now.
        let gone: Vec<bool> = req
            .restore_paths
            .iter()
            .map(|item| recycled_item_is_gone(&item.shell_item_id))
            .collect();
        let is_in_the_way =
            |original: &str| {
                path_exists_win32(original)
                    && !req.restore_paths.iter().zip(&gone).any(|(item, gone)| {
                        *gone && windows_path_equal(&item.original_path, original)
                    })
            };
        let Some(mut plan) = build_restore_plan(&req.restore_paths, is_in_the_way, |src, dst| {
            ctx.request_conflict_decision(&resolve_restore_src(src), dst)
        }) else {
            let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
            ev.total = req.restore_paths.len().max(1) as u32;
            ev.undo_token = req.bridge.undo_token;
            ctx.poster
                .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(&req));
            return;
        };
        skipped = (req.restore_paths.len() - plan.len()) as u32;
        plan.retain(|p| !gone[p.restore_index]);
        rejected_sources.extend(
            req.restore_paths
                .iter()
                .zip(&gone)
                .filter(|(_, gone)| **gone)
                .map(|(item, _)| BridgeFileOpFailure {
                    path: item.original_path.clone(),
                    hresult: hresult_from_win32(ERROR_FILE_NOT_FOUND.0),
                    cleanup_hresult: S_OK.0,
                    details: K_LEFT_RECYCLE_BIN.to_owned(),
                }),
        );
        req.bridge.sources = plan
            .iter()
            .map(|p| req.restore_paths[p.restore_index].original_path.clone())
            .collect();
        restore_plan = plan;
        if restore_plan.is_empty() {
            let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
            ev.total = req.restore_paths.len() as u32;
            ev.percent = if rejected_sources.is_empty() { 100 } else { 0 };
            ev.failures = rejected_sources;
            ev.skipped = skipped;
            ev.undo_token = req.bridge.undo_token;
            ctx.poster
                .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(&req));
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
    ctx.poster.post(req.operation_id, start_ev, None);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileObjectId {
    volume_serial: u32,
    file_index_high: u32,
    file_index_low: u32,
}

fn query_path_file_id(path: &str) -> Option<FileObjectId> {
    let w = extended_length_path_wide(path);
    // SAFETY: Opening path for attribute query only without following reparse points.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            // Without backup semantics a folder cannot be opened and would have no identity.
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .ok()?
    };
    let handle = OwnedHandle::from_raw(raw)?;
    let (info, _) = query_handle_file_info(handle.as_raw()).ok()?;
    Some(FileObjectId {
        volume_serial: info.dwVolumeSerialNumber,
        file_index_high: info.nFileIndexHigh,
        file_index_low: info.nFileIndexLow,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagedItemState {
    Staged,
    Committed,
    /// Was renamed, but something else has its new name by now. The rename cannot be undone: that
    /// would move the other item.
    Displaced,
    Restored,
    StrandedAtStaging {
        restore_hr: i32,
    },
}

struct StagedRename {
    root_index: usize,
    source: String,
    staging: String,
    target: String,
    file_id: Option<FileObjectId>,
    state: StagedItemState,
}

fn displaced_rename_reason(item: &StagedRename) -> String {
    format!(
        "{} was renamed to {}, but another program has moved or replaced it since",
        item.source, item.target
    )
}

fn rollback_staged_renames(
    items: &mut [StagedRename],
    before_uncommit: Option<&BatchRenameUncommitHook>,
) {
    // Pass 1: Attempt restoring every non-committed staged file directly to its original path.
    let mut any_blocked = false;
    for item in items.iter_mut().rev() {
        if item.state == StagedItemState::Staged {
            let rb_hr = rename_without_replacement(&item.staging, &item.source);
            if rb_hr >= 0 {
                item.state = StagedItemState::Restored;
            } else {
                item.state = StagedItemState::StrandedAtStaging { restore_hr: rb_hr };
                any_blocked = true;
            }
        }
    }

    if !any_blocked {
        return;
    }

    let has_committed = items
        .iter()
        .any(|it| it.state == StagedItemState::Committed);
    if has_committed {
        // Pass 2: Uncommit committed items in reverse ONLY when `target` still matches the
        // file identity we staged, never displacing an external writer's replacement.
        for (idx, item) in items.iter_mut().enumerate().rev() {
            if item.state != StagedItemState::Committed {
                continue;
            }
            let identity_ok = match (item.file_id, query_path_file_id(&item.target)) {
                (Some(expected), Some(actual)) => expected == actual,
                (None, _) => true,
                (Some(_), None) => false,
            };
            if !identity_ok {
                item.state = StagedItemState::Displaced;
                continue;
            }
            let uncommit_hr = if let Some(hook) = before_uncommit
                && let Some(injected_hr) = hook(idx, &item.target, &item.staging)
            {
                injected_hr
            } else {
                rename_without_replacement(&item.target, &item.staging)
            };
            if uncommit_hr >= 0 {
                item.state = StagedItemState::Staged;
            }
        }

        // Pass 3: Iteratively restore remaining staged/blocked items until no further progress
        // can be made (resolves arbitrary-length chains/cycles cleanly without overwriting occupants).
        loop {
            let mut progressed = false;
            for item in items.iter_mut().rev() {
                if matches!(
                    item.state,
                    StagedItemState::Staged | StagedItemState::StrandedAtStaging { .. }
                ) {
                    let rb_hr = rename_without_replacement(&item.staging, &item.source);
                    if rb_hr >= 0 {
                        item.state = StagedItemState::Restored;
                        progressed = true;
                    } else {
                        item.state = StagedItemState::StrandedAtStaging { restore_hr: rb_hr };
                    }
                }
            }
            if !progressed {
                break;
            }
        }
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
            .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(req));
        return;
    }

    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = total;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster
            .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(req));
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
                .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(req));
            return;
        }
    }

    let (after_phase1_hook, after_phase2_commit_hook, before_uncommit_hook) = {
        let hooks = ctx.test_hooks.lock();
        (
            hooks.after_batch_rename_phase1.clone(),
            hooks.after_batch_rename_phase2_commit.clone(),
            hooks.before_batch_rename_uncommit.clone(),
        )
    };

    let mut items: Vec<StagedRename> = Vec::with_capacity(pairs.len());
    let mut failures: Vec<BridgeFileOpFailure> = Vec::new();
    let mut extra_locked_paths: Vec<String> = Vec::new();
    let mut staging_seq: u64 = 0;
    // SAFETY: Querying process ID for `.ff_batch_<pid>_<seq>.tmp`.
    let pid = unsafe { GetCurrentProcessId() };

    // Phase 1: Stage each valid source to `.ff_batch_<pid>_<seq>.tmp` and capture file identity.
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

        let mut staging_path = String::new();
        let mut phase1_hr = E_FAIL.0;
        for _ in 0..64 {
            staging_seq += 1;
            let temp_name = format!(".ff_batch_{pid}_{staging_seq}.tmp");
            let candidate = join_win32_path(&parent_dir, &temp_name);
            phase1_hr = rename_without_replacement(src, &candidate);
            if phase1_hr >= 0 {
                staging_path = candidate;
                break;
            }
            if phase1_hr != hresult_from_win32(ERROR_ALREADY_EXISTS.0)
                && phase1_hr != hresult_from_win32(ERROR_FILE_EXISTS.0)
            {
                break;
            }
        }
        if staging_path.is_empty() {
            failures.push(BridgeFileOpFailure {
                path: src.clone(),
                hresult: phase1_hr,
                cleanup_hresult: S_OK.0,
                details: String::new(),
            });
            continue;
        }
        let file_id = query_path_file_id(&staging_path);
        items.push(StagedRename {
            root_index: pair_index,
            source: src.clone(),
            staging: staging_path,
            target,
            file_id,
            state: StagedItemState::Staged,
        });
    }

    if let Some(ref hook) = after_phase1_hook {
        let staged_triples: Vec<(String, String, String)> = items
            .iter()
            .map(|it| (it.source.clone(), it.staging.clone(), it.target.clone()))
            .collect();
        hook(&staged_triples);
    }

    let mut need_rollback = ctx.cancel_requested.load(Ordering::Acquire);

    // Phase 2: Move each staged item to its final target unless cancelled during/after staging.
    if !need_rollback {
        for (i, item) in items.iter_mut().enumerate() {
            if ctx.cancel_requested.load(Ordering::Acquire) {
                need_rollback = true;
                break;
            }
            let phase2_hr = rename_without_replacement(&item.staging, &item.target);
            if phase2_hr >= 0 {
                item.state = StagedItemState::Committed;
                if let Some(ref hook) = after_phase2_commit_hook {
                    hook(i, &item.source, &item.staging, &item.target);
                }
                let mut prog = empty_event(BridgeFileOpEventKind::Progress, req.bridge.kind);
                prog.current_item = item.target.clone();
                prog.completed = (i + 1) as u32;
                prog.total = total;
                prog.percent = ((100u64 * (i as u64 + 1)) / u64::from(total)) as u32;
                ctx.poster.post(req.operation_id, prog, None);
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
                need_rollback = true;
                break;
            }
        }
    }

    if need_rollback {
        rollback_staged_renames(&mut items, before_uncommit_hook.as_ref());
    }

    let mut committed_paths = Vec::new();
    let mut affected = Vec::new();
    for item in &items {
        match item.state {
            StagedItemState::Committed => {
                committed_paths.push(ReversiblePath {
                    original_path: item.source.clone(),
                    resulting_path: item.target.clone(),
                    shell_item_id: Vec::new(),
                });
                affected.push(item.source.clone());
                affected.push(item.target.clone());
            }
            StagedItemState::Displaced => {
                failures.push(BridgeFileOpFailure {
                    path: item.target.clone(),
                    hresult: hresult_from_win32(ERROR_FILE_NOT_FOUND.0),
                    cleanup_hresult: S_OK.0,
                    details: displaced_rename_reason(item),
                });
                affected.push(item.source.clone());
                affected.push(item.target.clone());
            }
            StagedItemState::StrandedAtStaging { restore_hr } => {
                failures.push(BridgeFileOpFailure {
                    path: item.staging.clone(),
                    hresult: restore_hr,
                    cleanup_hresult: restore_hr,
                    details: format!(
                        "Rollback of {} was blocked; original file remains recoverable at {}",
                        item.source, item.staging
                    ),
                });
                affected.push(item.source.clone());
                affected.push(item.staging.clone());
            }
            StagedItemState::Restored | StagedItemState::Staged => {}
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
            if item.root_index >= outcomes.len() {
                continue;
            }
            match item.state {
                StagedItemState::Committed => {
                    outcomes[item.root_index].outcome = HistoryItemOutcome::Committed {
                        resulting_path: item.target.clone(),
                        shell_item_id: Vec::new(),
                        replaced_existing: false,
                    };
                }
                StagedItemState::Displaced => {
                    outcomes[item.root_index].outcome = HistoryItemOutcome::Irreversible {
                        reason: displaced_rename_reason(item),
                    };
                }
                StagedItemState::StrandedAtStaging { .. } => {
                    // Suppress automatic retry against any replacement occupant at `item.source`.
                    outcomes[item.root_index].outcome = HistoryItemOutcome::Irreversible {
                        reason: format!(
                            "Rollback blocked for {}; original file remains recoverable at {}",
                            item.source, item.staging
                        ),
                    };
                }
                StagedItemState::Restored | StagedItemState::Staged => {}
            }
        }
        outcomes
    } else {
        Vec::new()
    };
    ctx.poster
        .post_with_outcomes(req.operation_id, ev, reversible, history_outcomes);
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
            .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(req));
        return;
    }

    let src = &req.bridge.sources[0];
    let sibling = format!("{}{}", parent_path_with_sep(src), req.bridge.new_name);
    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = 1;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster
            .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(req));
        return;
    }
    ctx.invoke_pre_mutation_hook(&[src.clone(), sibling.clone()]);
    if ctx.cancel_requested.load(Ordering::Acquire) || ctx.stopping.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = 1;
        ev.undo_token = req.bridge.undo_token;
        ctx.poster
            .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(req));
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
        .post_with_outcomes(req.operation_id, ev, reversible, history_outcomes);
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
        ctx.poster.post(req.operation_id, ev, None);
        return;
    }
    if ctx.cancel_requested.load(Ordering::Acquire) {
        let mut ev = empty_event(BridgeFileOpEventKind::Cancelled, req.bridge.kind);
        ev.total = 1;
        ctx.poster.post(req.operation_id, ev, None);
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
    ctx.poster.post(req.operation_id, ev, None);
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
        if win32_form_names_another_object(src) {
            failures.push(BridgeFileOpFailure {
                path: src.clone(),
                hresult: hresult_from_win32(ERROR_INVALID_NAME.0),
                cleanup_hresult: S_OK.0,
                details: K_LINK_NAME_REFUSED.to_owned(),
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
        ctx.poster.post(req.operation_id, prog, None);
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
    ctx.poster.post(req.operation_id, ev, None);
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
        post_setup_failure(ctx, req, skipped, &rejected_sources, err);
        return;
    };
    // SAFETY: Setting Shell operation flags.
    if let Err(e) = unsafe { operation.SetOperationFlags(op_flags) } {
        post_setup_failure(ctx, req, skipped, &rejected_sources, e.code().0);
        return;
    }

    let replacement_operation = if transfer && has_replacement {
        // SAFETY: Creating second `IFileOperation` for approved replacements only.
        let Ok(rep_op): Result<IFileOperation> =
            (unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) })
        else {
            post_setup_failure(ctx, req, skipped, &rejected_sources, E_FAIL.0);
            return;
        };
        // SAFETY: Setting non-colliding replacement flags.
        if let Err(e) = unsafe { rep_op.SetOperationFlags(base_flags) } {
            post_setup_failure(ctx, req, skipped, &rejected_sources, e.code().0);
            return;
        }
        Some(rep_op)
    } else {
        None
    };

    let sink_impl = ProgressSink::new(
        Arc::clone(&ctx.poster),
        req.operation_id,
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
            post_setup_failure(ctx, req, skipped, &rejected_sources, e.code().0);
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
        && needs_extended_path(&req.bridge.destination)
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
                if (needs_extended_path(&restore.resulting_path)
                    || needs_extended_path(&restore_folder_path)
                    || needs_extended_path(&target_path))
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
                        || needs_extended_path(source_path)
                        || needs_extended_path(&req.bridge.destination));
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
                let (code, details) = if win32_form_names_another_object(source_path) {
                    (ERROR_INVALID_NAME.0, K_RECYCLE_NAME_REFUSED.to_owned())
                } else {
                    (ERROR_FILE_NOT_FOUND.0, String::new())
                };
                submission_failures.push(BridgeFileOpFailure {
                    path: source_path.clone(),
                    hresult: hresult_from_win32(code),
                    cleanup_hresult: S_OK.0,
                    details,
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
            operations_aborted =
                (aborted.as_bool() && !has_real_failure(&sink_ref.state.lock().failures)).into();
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
        let mut fallback_scratch = TransferScratch::new();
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
            ctx.poster.post(req.operation_id, prog, None);

            let res = match req.bridge.kind {
                BridgeFileOpKind::Copy => copy_tree_extended(
                    &item.source_path,
                    &item.destination_path,
                    item.replace_existing,
                    &ctx.cancel_requested,
                    &mut fallback_scratch,
                ),
                BridgeFileOpKind::Move => move_extended(
                    &item.source_path,
                    &item.destination_path,
                    item.replace_existing,
                    &ctx.cancel_requested,
                    &mut fallback_scratch,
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
                    let has_residue = op_err.cleanup_hresult < 0 || !op_err.details.is_empty();
                    if !is_requested_cancellation_failure(
                        op_err.hresult,
                        ctx.cancel_requested.load(Ordering::Acquire),
                    ) || has_residue
                    {
                        submission_failures.push(BridgeFileOpFailure {
                            path: if op_err.path.is_empty() {
                                item.source_path.clone()
                            } else {
                                op_err.path
                            },
                            hresult: op_err.hresult,
                            cleanup_hresult: op_err.cleanup_hresult,
                            details: op_err.details,
                        });
                        submission_failures.extend(op_err.extra_failures);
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

    let (
        mut failures,
        mut all_completed_paths,
        mut all_completed_roots,
        sink_completed,
        recycling_refused,
    ) = {
        let mut st = sink_ref.state.lock();
        (
            std::mem::take(&mut st.failures),
            std::mem::take(&mut st.completed_paths),
            std::mem::take(&mut st.completed_roots),
            st.completed,
            st.recycling_refused,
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
    if recycling_refused {
        // The refusal ended the phase, so later items were not tried.
        let settled: BTreeSet<PathKey> = failures
            .iter()
            .map(|f| PathKey(f.path.clone()))
            .chain(
                all_completed_paths
                    .iter()
                    .map(|p| PathKey(p.original_path.clone())),
            )
            .collect();
        for source in &req.bridge.sources {
            if !settled.contains(&PathKey(source.clone())) {
                failures.push(BridgeFileOpFailure {
                    path: source.clone(),
                    hresult: hresult_from_win32(ERROR_OPERATION_ABORTED.0),
                    cleanup_hresult: S_OK.0,
                    details: String::new(),
                });
            }
        }
    }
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

    let cancelled = ctx.cancel_requested.load(Ordering::Acquire)
        || ((operations_aborted.as_bool() || submit_hr == hresult_from_win32(ERROR_CANCELLED.0))
            && !has_real_failure(&failures));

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
        .post_with_outcomes(req.operation_id, ev, reversible, history_outcomes);
}

fn post_setup_failure(
    ctx: &WorkerCtx,
    req: &QueuedRequest,
    skipped: u32,
    rejected: &[BridgeFileOpFailure],
    err: i32,
) {
    let total = (req.bridge.sources.len() + rejected.len() + skipped as usize).max(1) as u32;
    let mut failures = if req.bridge.sources.is_empty() {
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
    failures.extend_from_slice(rejected);
    let mut ev = empty_event(BridgeFileOpEventKind::Completed, req.bridge.kind);
    ev.total = total;
    ev.skipped = skipped;
    ev.failures = failures;
    ev.affected_paths = req.bridge.sources.clone();
    ev.undo_token = req.bridge.undo_token;
    ctx.poster
        .post_with_outcomes(req.operation_id, ev, None, all_retryable_outcomes(req));
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use windows::Win32::Storage::FileSystem::SetFileAttributesW;

    use super::*;

    fn count_stage_files_in(dir_ext: &str) -> usize {
        std::fs::read_dir(dir_ext)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(K_STAGE_PREFIX))
            .count()
    }

    /// A folder put at a renamed folder's new name by someone else is not ours to move.
    #[test]
    fn rename_rollback_leaves_a_foreign_folder_where_it_is() {
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        for name in ["ours", "blocked_staging", "blocked_source"] {
            std::fs::create_dir(at(name)).expect("folder");
        }
        let ours_id = query_path_file_id(&at("ours"));
        assert!(ours_id.is_some(), "folders have an identity too");
        std::fs::create_dir(at("target")).expect("foreign folder");
        std::fs::write(dir.path().join("target").join("foreign.txt"), b"x").expect("foreign");

        let mut items = vec![
            StagedRename {
                root_index: 0,
                source: at("source"),
                staging: at("staging"),
                target: at("target"),
                file_id: ours_id,
                state: StagedItemState::Committed,
            },
            StagedRename {
                root_index: 1,
                source: at("blocked_source"),
                staging: at("blocked_staging"),
                target: at("unused"),
                file_id: query_path_file_id(&at("blocked_staging")),
                state: StagedItemState::Staged,
            },
        ];
        rollback_staged_renames(&mut items, None);
        // Not `Committed`, or Undo would move the foreign folder after all.
        assert_eq!(items[0].state, StagedItemState::Displaced);
        assert!(dir.path().join("target").join("foreign.txt").is_file());
        assert!(!dir.path().join("source").exists());
    }

    #[test]
    fn items_moved_before_a_cancel_can_be_undone() {
        let ops = FileOperations::new();
        ops.record_completed_event(&FileOpPostedEvent {
            operation_id: 5,
            bridge: empty_event(BridgeFileOpEventKind::Cancelled, BridgeFileOpKind::Move),
            reversible_operation: Some(ReversibleOperation {
                kind: ReversibleOperationKind::Move,
                paths: vec![ReversiblePath {
                    original_path: r"C:\from\a.txt".to_owned(),
                    resulting_path: r"C:\to\a.txt".to_owned(),
                    shell_item_id: Vec::new(),
                }],
            }),
            history_outcomes: Vec::new(),
        });
        assert!(ops.can_undo());
    }

    #[test]
    fn names_windows_would_change_are_recognised() {
        for path in [
            r"C:\d\note.txt.",
            r"C:\d\note.txt ",
            r"\\?\C:\d\note.txt.",
            r"C:\box.\a.txt",
            "C:/box /a.txt",
            r"\\server\share\x.",
            r"C:\d\...",
            r"C:\d\NUL",
        ] {
            assert!(win32_form_names_another_object(path), "{path}");
            assert!(path_for_other_programs(path).starts_with(r"\\?\"), "{path}");
        }
        for path in [
            r"C:\",
            r"C:\d\note.txt",
            r"C:\d\.gitignore",
            r"C:\d\..\x",
            r"\\server\share\a b.txt",
            r"C:\d\NULL",
            "",
            "https://example.com/a.",
        ] {
            assert!(!win32_form_names_another_object(path), "{path}");
            assert_eq!(path_for_other_programs(path), path);
        }
    }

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
        let mut scratch = TransferScratch::new();
        assert!(
            copy_tree_extended(
                &deep.to_string_lossy(),
                &dst_dir.to_string_lossy(),
                false,
                &cancel,
                &mut scratch,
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

    #[test]
    fn deleting_on_a_long_path_removes_read_only_items() {
        let dir = tempfile::tempdir().expect("tempdir");
        let top = dir.path().join("a".repeat(120)).join("b".repeat(120));
        let ext_top = extended_length_path(&top.to_string_lossy());
        let locked = format!(r"{ext_top}\locked");
        std::fs::create_dir_all(&locked).expect("mkdir");
        let file = format!(r"{locked}\file.txt");
        std::fs::write(&file, b"data").expect("write");
        // Another name of the same file, which must not lose its attribute.
        let twin = dir.path().join("twin.txt");
        std::fs::hard_link(&file, &twin).expect("link");
        for path in [&file, &locked] {
            let mut permissions = std::fs::metadata(path).expect("meta").permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).expect("read-only");
        }

        delete_tree_extended(&top.to_string_lossy(), &AtomicBool::new(false))
            .unwrap_or_else(|e| panic!("{:#x} at {}", e.hresult, e.path));
        assert!(!Path::new(&ext_top).exists());
        let twin_permissions = std::fs::metadata(&twin).expect("twin").permissions();
        assert!(twin_permissions.readonly());
        assert_eq!(Win32ExtendedFs.delete_file(&twin.to_string_lossy()), S_OK.0);
    }

    #[test]
    fn a_copied_folder_keeps_its_times_and_attributes_unless_it_was_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("m".repeat(120)).join("n".repeat(120));
        let src = base.join("src");
        let sub = src.join("sub");
        std::fs::create_dir_all(extended_length_path(&sub.to_string_lossy())).expect("mkdir");
        std::fs::write(
            extended_length_path(&sub.join("file.txt").to_string_lossy()),
            b"data",
        )
        .expect("write");
        let old = 130_000_000_000_000_000_i64;
        let set = |path: &Path, attributes: u32| {
            let ext = extended_length_path(&path.to_string_lossy());
            let (handle, ..) =
                open_pinned_directory(&ext, FILE_WRITE_ATTRIBUTES.0, false).expect("open");
            let info = FILE_BASIC_INFO {
                CreationTime: old,
                LastWriteTime: old + 10_000_000,
                FileAttributes: attributes,
                ..Default::default()
            };
            set_handle_basic_info(handle.as_raw(), &info).expect("set");
        };
        set(&sub, FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_READONLY.0);
        set(&src, 0);
        let times = |path: &Path| {
            use std::os::windows::fs::MetadataExt;
            let meta =
                std::fs::metadata(extended_length_path(&path.to_string_lossy())).expect("meta");
            (
                meta.creation_time() as i64,
                meta.last_write_time() as i64,
                meta.file_attributes() & K_COPIED_ATTRIBUTES,
            )
        };
        let cancel = AtomicBool::new(false);

        let existing = base.join("existing");
        std::fs::create_dir_all(extended_length_path(&existing.to_string_lossy())).expect("mkdir");
        copy_tree_extended(
            &src.to_string_lossy(),
            &existing.to_string_lossy(),
            false,
            &cancel,
            &mut TransferScratch::new(),
        )
        .unwrap_or_else(|e| panic!("{:#x} at {}", e.hresult, e.path));
        assert_ne!(times(&existing).0, old);

        // A move across volumes copies, checks the copies by identity and removes the originals.
        let moved = base.join("moved");
        let fs_ops = FaultInjectingExtendedFs {
            force_cross_device: true,
            ..Default::default()
        };
        move_extended_with_ops(
            &src.to_string_lossy(),
            &moved.to_string_lossy(),
            false,
            &cancel,
            &fs_ops,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .unwrap_or_else(|e| panic!("{:#x} at {}", e.hresult, e.path));
        assert!(!Path::new(&extended_length_path(&src.to_string_lossy())).exists());
        let hidden = FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_READONLY.0;
        for parent in [&existing, &moved] {
            assert_eq!(times(&parent.join("sub")), (old, old + 10_000_000, hidden));
        }
        assert_eq!(times(&moved), (old, old + 10_000_000, 0));
        // `tempfile` cannot remove read-only folders.
        for parent in [&existing, &moved] {
            assert!(delete_tree_extended(&parent.to_string_lossy(), &cancel).is_ok());
        }
    }

    #[test]
    fn only_an_item_missing_from_a_reachable_recycle_bin_is_gone() {
        let drive = std::env::var("SystemDrive").expect("SystemDrive");
        let missing = r"$Recycle.Bin\S-1-5-21-0\$RAAAAAA.txt";
        assert!(recycled_path_is_gone(&format!(r"{drive}\{missing}")));
        assert!(!recycled_path_is_gone(&format!(r"{drive}\$Recycle.Bin")));
        assert!(!recycled_path_is_gone(&format!(r"{drive}\ff-missing.txt")));
        assert!(!recycled_path_is_gone(&format!(
            r"\\server\share\{missing}"
        )));
        assert!(!recycled_path_is_gone(""));

        // Such an item is settled, however the undo ends; the others can be tried again.
        let restore_item = |path: &str| {
            // SAFETY: The path is NUL-terminated and the list is read up to its own size, then
            // freed once.
            let shell_item_id = unsafe {
                let list = windows::Win32::UI::Shell::SHSimpleIDListFromPath(PCWSTR(
                    to_wide_null(path).as_ptr(),
                ));
                assert!(!list.is_null());
                let size = windows::Win32::UI::Shell::ILGetSize(Some(list)) as usize;
                let bytes = std::slice::from_raw_parts(list.cast::<u8>(), size).to_vec();
                CoTaskMemFree(Some(list.cast()));
                bytes
            };
            ReversiblePath {
                original_path: format!(r"{drive}\ff-original.txt"),
                shell_item_id,
                ..Default::default()
            }
        };
        let mut req = QueuedRequest::from(BridgeFileOpRequest {
            kind: BridgeFileOpKind::Restore,
            sources: Vec::new(),
            destination: String::new(),
            new_name: String::new(),
            recycle: true,
            record_history: false,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token: 1,
            batch_rename_pairs: Vec::new(),
        });
        req.restore_paths = vec![
            restore_item(&format!(r"{drive}\{missing}")),
            restore_item(&format!(r"{drive}\Windows")),
        ];
        let outcomes = all_retryable_outcomes(&req);
        assert!(matches!(
            outcomes[0].outcome,
            HistoryItemOutcome::Irreversible { .. }
        ));
        assert!(matches!(outcomes[1].outcome, HistoryItemOutcome::Retryable));
        let absent = (b'D'..=b'Z')
            .map(|letter| format!(r"{}:\", letter as char))
            .find(|root| !path_exists_win32(root));
        if let Some(root) = absent {
            assert!(!recycled_path_is_gone(&format!("{root}{missing}")));
        }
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

    type VacancyHook = Box<dyn Fn(&str) + Send + Sync>;
    type CleanupHook = Box<dyn Fn(&str, &str) + Send + Sync>;
    type PublishHook = Box<dyn Fn(&str, &str, &str) + Send + Sync>;

    #[derive(Clone, Copy)]
    enum NamedStreamCapOverride {
        Unsupported,
        UnknownError,
    }

    struct FaultInjectingExtendedFs {
        force_cross_device: bool,
        deny_first_read_suffix: Option<String>,
        fail_next_read_suffix: Option<(String, usize, u32)>,
        reparse_suffix: Option<String>,
        cancel_during_copy_suffix: Option<(String, Arc<AtomicBool>)>,
        cancel_after_write_chunks: Option<(usize, Arc<AtomicBool>)>,
        fail_write_after_chunks: Option<(usize, u32)>,
        named_stream_cap: Option<NamedStreamCapOverride>,
        fail_staging_cleanup: bool,
        write_chunks_seen: AtomicUsize,
        before_publish: Option<PublishHook>,
        before_cleanup: Option<CleanupHook>,
        before_commit: Option<CleanupHook>,
        before_unlink: Option<CleanupHook>,
        in_vacancy: Option<VacancyHook>,
        fail_publish: Option<u32>,
        fail_streams_suffix: Option<String>,
        /// Refuses the listed metadata writes.
        fail_basic_info: Vec<BasicInfoPurpose>,
        /// Simulates a backend without `FileDispositionInfoEx`.
        no_extended_disposition: bool,
        /// Refuses unlinking paths with this suffix.
        fail_unlink_suffix: Option<String>,
    }

    impl Default for FaultInjectingExtendedFs {
        fn default() -> Self {
            Self {
                force_cross_device: true,
                deny_first_read_suffix: None,
                fail_next_read_suffix: None,
                reparse_suffix: None,
                cancel_during_copy_suffix: None,
                cancel_after_write_chunks: None,
                fail_write_after_chunks: None,
                named_stream_cap: None,
                fail_staging_cleanup: false,
                write_chunks_seen: AtomicUsize::new(0),
                before_publish: None,
                before_cleanup: None,
                before_commit: None,
                before_unlink: None,
                in_vacancy: None,
                fail_publish: None,
                fail_streams_suffix: None,
                fail_basic_info: Vec::new(),
                no_extended_disposition: false,
                fail_unlink_suffix: None,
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

        fn destination_supports_named_streams(
            &self,
            dst_ext: &str,
            stage_handle: HANDLE,
        ) -> std::result::Result<bool, u32> {
            match self.named_stream_cap {
                Some(NamedStreamCapOverride::Unsupported) => Ok(false),
                Some(NamedStreamCapOverride::UnknownError) => Err(ERROR_NOT_SUPPORTED.0),
                None => Win32ExtendedFs.destination_supports_named_streams(dst_ext, stage_handle),
            }
        }

        fn write_staged_chunk(
            &self,
            stage_handle: HANDLE,
            dst_ext: &str,
            stage_ext: &str,
            chunk: &[u8],
        ) -> std::result::Result<u32, u32> {
            let idx = self.write_chunks_seen.fetch_add(1, Ordering::SeqCst);
            if let Some((fail_after, code)) = self.fail_write_after_chunks
                && idx >= fail_after
            {
                return Err(code);
            }
            let res = Win32ExtendedFs.write_staged_chunk(stage_handle, dst_ext, stage_ext, chunk);
            if let Some((cancel_after, ref flag)) = self.cancel_after_write_chunks
                && idx + 1 >= cancel_after
            {
                flag.store(true, Ordering::Release);
            }
            res
        }

        fn before_publish_staged(&self, src_ext: &str, dst_ext: &str, stage_ext: &str) {
            if let Some(ref hook) = self.before_publish {
                hook(src_ext, dst_ext, stage_ext);
            }
        }

        fn mark_staging_for_cleanup(
            &self,
            stage_handle: HANDLE,
            stage_ext: &str,
        ) -> std::result::Result<(), u32> {
            if self.fail_staging_cleanup {
                return Err(ERROR_ACCESS_DENIED.0);
            }
            Win32ExtendedFs.mark_staging_for_cleanup(stage_handle, stage_ext)
        }

        fn copy_file_and_identify(
            &self,
            src_ext: &str,
            dst_ext: &str,
            replace_existing: bool,
            need_manifest: bool,
            cancelled: &AtomicBool,
            scratch: &mut TransferScratch,
        ) -> std::result::Result<CopiedFilePair, ExtendedOpError> {
            if let Some((ref suf, ref flag)) = self.cancel_during_copy_suffix
                && src_ext
                    .to_ascii_lowercase()
                    .ends_with(&suf.to_ascii_lowercase())
            {
                flag.store(true, Ordering::Release);
            }
            copy_file_and_identify_staged(
                self,
                src_ext,
                dst_ext,
                replace_existing,
                need_manifest,
                cancelled,
                scratch,
            )
        }

        fn delete_verified_file(
            &self,
            src_ext: &str,
            dst_ext: &str,
            expected_src: &CopiedFileIdentity,
            expected_dst: &CopiedFileIdentity,
            expected_streams: &[CopiedStreamIdentity],
            scratch: &mut TransferScratch,
        ) -> std::result::Result<(), ExtendedOpError> {
            delete_verified_file_win32(
                self,
                src_ext,
                dst_ext,
                expected_src,
                expected_dst,
                expected_streams,
                scratch,
            )
        }

        fn delete_file(&self, path_ext: &str) -> i32 {
            if self.fail_staging_cleanup && path_ext.contains(K_STAGE_PREFIX) {
                return hresult_from_win32(ERROR_ACCESS_DENIED.0);
            }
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

        fn before_publish_commit(&self, src_ext: &str, dst_ext: &str) {
            if let Some(ref hook) = self.before_commit {
                hook(src_ext, dst_ext);
            }
        }

        fn before_publish_into_vacancy(&self, dst_ext: &str) {
            if let Some(ref hook) = self.in_vacancy {
                hook(dst_ext);
            }
        }

        fn enumerate_streams(
            &self,
            path_ext: &str,
            handle: HANDLE,
            scratch: &mut TransferScratch,
        ) -> std::result::Result<Vec<NamedStreamSpec>, u32> {
            if self
                .fail_streams_suffix
                .as_ref()
                .is_some_and(|suffix| path_ext.ends_with(suffix.as_str()))
            {
                return Err(ERROR_ACCESS_DENIED.0);
            }
            enumerate_named_streams(handle, scratch)
        }

        fn set_basic_info(
            &self,
            handle: HANDLE,
            info: &FILE_BASIC_INFO,
            purpose: BasicInfoPurpose,
        ) -> std::result::Result<(), u32> {
            if self.fail_basic_info.contains(&purpose) {
                return Err(ERROR_NOT_SUPPORTED.0);
            }
            set_handle_basic_info(handle, info)
        }

        fn set_disposition(
            &self,
            handle: HANDLE,
            path_ext: &str,
            disposition: Disposition,
        ) -> std::result::Result<(), u32> {
            if disposition == Disposition::DeleteVerified && self.no_extended_disposition {
                return Err(ERROR_INVALID_PARAMETER.0);
            }
            if !matches!(disposition, Disposition::Keep { .. })
                && self
                    .fail_unlink_suffix
                    .as_ref()
                    .is_some_and(|suffix| path_ext.contains(suffix.as_str()))
            {
                return Err(ERROR_ACCESS_DENIED.0);
            }
            set_handle_disposition(handle, disposition)
        }

        fn publish_staged(
            &self,
            stage_handle: HANDLE,
            dst_ext: &str,
        ) -> std::result::Result<(), u32> {
            match self.fail_publish {
                Some(err) => Err(err),
                None => rename_open_handle(stage_handle, dst_ext),
            }
        }

        fn before_unlink_verified(&self, src_ext: &str, dst_ext: &str) {
            if let Some(ref hook) = self.before_unlink {
                hook(src_ext, dst_ext);
            }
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

    #[test]
    fn fallback_x1_staged_replacement_preserves_readonly_sentinel_and_detects_conflicts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_base = dir.path().join("x".repeat(115)).join("1".repeat(115));
        let ext_base = extended_length_path(&long_base.to_string_lossy());
        std::fs::create_dir_all(&ext_base).expect("mkdir base");

        let src = format!(r"{ext_base}\src_big.bin");
        let dst = format!(r"{ext_base}\ro_sentinel.bin");
        std::fs::write(&src, vec![0xAAu8; 256 * 1024]).expect("write src");
        std::fs::write(&dst, b"READONLY_SENTINEL_ORIGINAL").expect("write dst");
        let dst_w = to_wide_null(&dst);
        // SAFETY: Setting read-only attribute on test sentinel.
        unsafe {
            SetFileAttributesW(PCWSTR(dst_w.as_ptr()), FILE_ATTRIBUTE_READONLY)
                .expect("set readonly");
        }

        // 1. Mid-copy cancellation after first 64 KiB write preserves sentinel contents & read-only,
        //    and removes staging file cleanly.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let fs_cancel = FaultInjectingExtendedFs {
            cancel_after_write_chunks: Some((1, Arc::clone(&cancel_flag))),
            ..Default::default()
        };
        let err_cancel = copy_tree_extended_with_ops(
            &strip_extended_length_prefix(&src),
            &strip_extended_length_prefix(&dst),
            true,
            &cancel_flag,
            &fs_cancel,
            None,
        )
        .expect_err("mid-copy cancel must fail");
        assert_eq!(err_cancel.hresult, hresult_from_win32(ERROR_CANCELLED.0));
        assert_eq!(err_cancel.cleanup_hresult, S_OK.0);
        assert_eq!(
            std::fs::read(&dst).expect("read sentinel"),
            b"READONLY_SENTINEL_ORIGINAL"
        );
        // SAFETY: Checking read-only bit survived untouched.
        let attrs = unsafe { GetFileAttributesW(PCWSTR(dst_w.as_ptr())) };
        assert_ne!(attrs & FILE_ATTRIBUTE_READONLY.0, 0);
        assert_eq!(count_stage_files_in(&ext_base), 0);

        // 2. Disk-full after first write + failed staging cleanup preserves sentinel AND reports
        //    owned staging residue path + cleanup_hresult.
        let cancel_none = AtomicBool::new(false);
        let fs_disk_full = FaultInjectingExtendedFs {
            fail_write_after_chunks: Some((1, ERROR_DISK_FULL.0)),
            fail_staging_cleanup: true,
            ..Default::default()
        };
        let err_df = copy_tree_extended_with_ops(
            &strip_extended_length_prefix(&src),
            &strip_extended_length_prefix(&dst),
            true,
            &cancel_none,
            &fs_disk_full,
            None,
        )
        .expect_err("disk full must fail");
        assert_eq!(err_df.hresult, hresult_from_win32(ERROR_DISK_FULL.0));
        assert!(
            err_df.cleanup_hresult < 0,
            "cleanup_hresult must record failure"
        );
        assert!(
            err_df.details.contains(K_STAGE_PREFIX),
            "details must identify owned staging residue: {}",
            err_df.details
        );
        assert_eq!(
            std::fs::read(&dst).expect("sentinel intact after disk full"),
            b"READONLY_SENTINEL_ORIGINAL"
        );
        // SAFETY: Checking read-only bit survived untouched.
        let attrs2 = unsafe { GetFileAttributesW(PCWSTR(dst_w.as_ptr())) };
        assert_ne!(attrs2 & FILE_ATTRIBUTE_READONLY.0, 0);
        assert_eq!(count_stage_files_in(&ext_base), 1);
        // Clean up the intentionally retained staging file.
        for entry in std::fs::read_dir(&ext_base).expect("read_dir").flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(K_STAGE_PREFIX)
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }

        // 3. Conflicting destination: approved target changes before publication -> preserves new
        //    occupant, cleans up staging, reports conflict, and does NOT delete source on move!
        let conflict_src = format!(r"{ext_base}\conflict_src.txt");
        let conflict_dst = format!(r"{ext_base}\conflict_dst.txt");
        std::fs::write(&conflict_src, b"NEW_SOURCE_DATA").expect("write conflict_src");
        std::fs::write(&conflict_dst, b"OLD_APPROVED_DATA").expect("write conflict_dst");
        let conflict_dst_clone = conflict_dst.clone();
        let fs_conflict = FaultInjectingExtendedFs {
            before_publish: Some(Box::new(move |_s, _d, _st| {
                // External writer replaces approved target with same-length content in same tick!
                std::fs::write(&conflict_dst_clone, b"EXT_WRITER___DATA").expect("external write");
            })),
            ..Default::default()
        };
        let err_conf = move_extended_with_ops(
            &strip_extended_length_prefix(&conflict_src),
            &strip_extended_length_prefix(&conflict_dst),
            true,
            &cancel_none,
            &fs_conflict,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("changed target before publication must fail as conflict");
        assert_eq!(err_conf.hresult, hresult_from_win32(ERROR_ALREADY_EXISTS.0));
        assert_eq!(
            std::fs::read(&conflict_dst).expect("new occupant preserved"),
            b"EXT_WRITER___DATA"
        );
        assert_eq!(
            std::fs::read(&conflict_src).expect("source preserved on conflict"),
            b"NEW_SOURCE_DATA"
        );
        assert_eq!(count_stage_files_in(&ext_base), 0);

        // 4. Successful replacement of read-only sentinel publishes atomically and preserves source
        //    attributes (including FILE_ATTRIBUTE_READONLY) without leaving staging residue.
        let src_ro = format!(r"{ext_base}\src_ro.txt");
        std::fs::write(&src_ro, b"UPDATED_RO_PAYLOAD").expect("write src_ro");
        let src_ro_w = to_wide_null(&src_ro);
        // SAFETY: Marking source read-only to verify handle-based attribute preservation.
        unsafe {
            SetFileAttributesW(
                PCWSTR(src_ro_w.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0),
            )
            .expect("set src_ro attrs");
        }
        let fs_cross = FaultInjectingExtendedFs::default();
        move_extended_with_ops(
            &strip_extended_length_prefix(&src_ro),
            &strip_extended_length_prefix(&dst),
            true,
            &cancel_none,
            &fs_cross,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect("staged replacement of read-only sentinel must succeed");
        assert_eq!(
            std::fs::read(&dst).expect("read updated dst"),
            b"UPDATED_RO_PAYLOAD"
        );
        assert!(!Path::new(&src_ro).exists());
        // SAFETY: Checking preserved source attributes on published destination.
        let final_attrs = unsafe { GetFileAttributesW(PCWSTR(dst_w.as_ptr())) };
        assert_ne!(final_attrs & FILE_ATTRIBUTE_READONLY.0, 0);
        assert_ne!(final_attrs & FILE_ATTRIBUTE_HIDDEN.0, 0);
        assert_eq!(count_stage_files_in(&ext_base), 0);

        // Clear RO for tempdir cleanup.
        // SAFETY: Clearing read-only on temp file before drop.
        unsafe {
            let _ = SetFileAttributesW(PCWSTR(dst_w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
        }
    }

    #[test]
    fn fallback_x2_named_streams_preserve_or_refuse_before_source_removal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_base = dir.path().join("x".repeat(115)).join("2".repeat(115));
        let ext_base = extended_length_path(&long_base.to_string_lossy());
        std::fs::create_dir_all(&ext_base).expect("mkdir base");

        let src = format!(r"{ext_base}\empty_primary_with_ads.txt");
        let src_ads1 = format!(r"{src}:secret:$DATA");
        let src_ads2 = format!(r"{src}:meta:$DATA");
        std::fs::write(&src, b"").expect("write 0-byte primary");
        std::fs::write(&src_ads1, b"NAMED_STREAM_SECRET_DATA").expect("write secret ADS");
        std::fs::write(&src_ads2, b"META_V1").expect("write meta ADS");

        let cancel = AtomicBool::new(false);

        // 1. Destination without named-stream support fails before source removal.
        let dst_unsupported = format!(r"{ext_base}\dst_no_ads.txt");
        let fs_no_ads = FaultInjectingExtendedFs {
            named_stream_cap: Some(NamedStreamCapOverride::Unsupported),
            ..Default::default()
        };
        let err_unsup = move_extended_with_ops(
            &strip_extended_length_prefix(&src),
            &strip_extended_length_prefix(&dst_unsupported),
            false,
            &cancel,
            &fs_no_ads,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("unsupported destination must refuse named-stream move");
        assert_eq!(err_unsup.hresult, hresult_from_win32(ERROR_NOT_SUPPORTED.0));
        assert!(!Path::new(&dst_unsupported).exists());
        assert_eq!(std::fs::read(&src).expect("src primary intact"), b"");
        assert_eq!(
            std::fs::read(&src_ads1).expect("src secret ADS intact"),
            b"NAMED_STREAM_SECRET_DATA"
        );
        assert_eq!(count_stage_files_in(&ext_base), 0);

        // 2. Unknown destination capability also refuses conservatively.
        let fs_unknown_cap = FaultInjectingExtendedFs {
            named_stream_cap: Some(NamedStreamCapOverride::UnknownError),
            ..Default::default()
        };
        let err_unk = move_extended_with_ops(
            &strip_extended_length_prefix(&src),
            &strip_extended_length_prefix(&dst_unsupported),
            false,
            &cancel,
            &fs_unknown_cap,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("unknown capability must refuse named-stream move");
        assert_eq!(err_unk.hresult, hresult_from_win32(ERROR_NOT_SUPPORTED.0));
        assert!(Path::new(&src).exists());

        // 3. Supported NTFS destination: plain copy preserves all streams AND keeps original.
        let dst_copy = format!(r"{ext_base}\dst_copy_ads.txt");
        let mut scratch = TransferScratch::new();
        copy_tree_extended(
            &strip_extended_length_prefix(&src),
            &strip_extended_length_prefix(&dst_copy),
            false,
            &cancel,
            &mut scratch,
        )
        .expect("ADS plain copy must succeed");
        assert_eq!(std::fs::read(&dst_copy).expect("dst primary 0 bytes"), b"");
        assert_eq!(
            std::fs::read(format!(r"{dst_copy}:secret:$DATA")).expect("dst secret ADS"),
            b"NAMED_STREAM_SECRET_DATA"
        );
        assert_eq!(
            std::fs::read(format!(r"{dst_copy}:meta:$DATA")).expect("dst meta ADS"),
            b"META_V1"
        );
        assert!(Path::new(&src).exists());

        // 4. Destination named stream drifts before cleanup -> source MUST survive!
        let dst_drift = format!(r"{ext_base}\dst_drift_ads.txt");
        let dst_drift_ads1 = format!(r"{dst_drift}:secret:$DATA");
        let fs_ads_drift = FaultInjectingExtendedFs {
            before_cleanup: Some(Box::new(move |_s, _d| {
                std::fs::write(&dst_drift_ads1, b"CORRUPTED___SECRET__DATA").expect("tamper ADS");
            })),
            ..Default::default()
        };
        let err_drift = move_extended_with_ops(
            &strip_extended_length_prefix(&src),
            &strip_extended_length_prefix(&dst_drift),
            false,
            &cancel,
            &fs_ads_drift,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("drifted destination ADS must prevent source deletion");
        assert!(err_drift.hresult < 0);
        assert_eq!(
            std::fs::read(&src_ads1).expect("source ADS preserved after dst ADS drift"),
            b"NAMED_STREAM_SECRET_DATA"
        );

        // 5. Supported NTFS destination: verified cross-device move preserves all streams and
        //    removes the original.
        let dst_move = format!(r"{ext_base}\dst_move_ads.txt");
        let fs_cross = FaultInjectingExtendedFs::default();
        move_extended_with_ops(
            &strip_extended_length_prefix(&src),
            &strip_extended_length_prefix(&dst_move),
            false,
            &cancel,
            &fs_cross,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect("verified multi-stream cross-device move must succeed");
        assert!(!Path::new(&src).exists());
        assert_eq!(
            std::fs::read(&dst_move).expect("moved primary 0 bytes"),
            b""
        );
        assert_eq!(
            std::fs::read(format!(r"{dst_move}:secret:$DATA")).expect("moved secret ADS"),
            b"NAMED_STREAM_SECRET_DATA"
        );
        assert_eq!(
            std::fs::read(format!(r"{dst_move}:meta:$DATA")).expect("moved meta ADS"),
            b"META_V1"
        );
    }

    #[test]
    fn fallback_x3_destination_drift_preserves_corresponding_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_base = dir.path().join("x".repeat(115)).join("3".repeat(115));
        let src_dir = long_base.join("src");
        let dst_dir = long_base.join("dst");
        let ext_src = extended_length_path(&src_dir.to_string_lossy());
        let ext_dst = extended_length_path(&dst_dir.to_string_lossy());
        std::fs::create_dir_all(&ext_src).expect("mkdir src");
        std::fs::write(format!(r"{ext_src}\first.txt"), b"FIRST_ORIGINAL").expect("write first");
        std::fs::write(format!(r"{ext_src}\second.txt"), b"SECOND_ORIGINAL").expect("write second");
        std::fs::write(format!(r"{ext_src}\third.txt"), b"THIRD_ORIGINAL").expect("write third");

        // Remove `first.txt` and tamper `second.txt` (same length, same tick!) at destination
        // before source cleanup runs; leave `third.txt` intact.
        let dst_first = format!(r"{ext_dst}\first.txt");
        let dst_second = format!(r"{ext_dst}\second.txt");
        let fs_drift = FaultInjectingExtendedFs {
            before_cleanup: Some(Box::new(move |_s, _d| {
                std::fs::remove_file(&dst_first).expect("remove first dst");
                std::fs::write(&dst_second, b"SECOND_TAMPERED").expect("tamper second dst");
            })),
            ..Default::default()
        };

        let cancel = AtomicBool::new(false);
        let err = move_extended_with_ops(
            &src_dir.to_string_lossy(),
            &dst_dir.to_string_lossy(),
            false,
            &cancel,
            &fs_drift,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("destination drift must fail cleanup and preserve corresponding sources");
        assert!(err.hresult < 0);
        // Both drifted siblings reported (primary + extra_failures).
        assert_eq!(
            err.extra_failures.len(),
            1,
            "both drifted siblings must be reported"
        );

        // Sources whose destinations drifted MUST remain intact; verified `third.txt` was cleaned up.
        assert_eq!(
            std::fs::read(format!(r"{ext_src}\first.txt")).expect("first src preserved"),
            b"FIRST_ORIGINAL"
        );
        assert_eq!(
            std::fs::read(format!(r"{ext_src}\second.txt")).expect("second src preserved"),
            b"SECOND_ORIGINAL"
        );
        assert!(!Path::new(&format!(r"{ext_src}\third.txt")).exists());
        assert_eq!(
            std::fs::read(format!(r"{ext_dst}\third.txt")).expect("third dst intact"),
            b"THIRD_ORIGINAL"
        );
    }

    #[test]
    fn fallback_x4_buffer_reuse_and_verification_metrics() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_base = dir.path().join("x".repeat(115)).join("4".repeat(115));
        let ext_base = extended_length_path(&long_base.to_string_lossy());
        std::fs::create_dir_all(&ext_base).expect("mkdir base");

        let cancel_none = AtomicBool::new(false);
        let fs_cross = FaultInjectingExtendedFs::default();

        // (a) 200 tiny files (512 B each) plain copy & cross-device move
        let tiny_src = long_base.join("x4_tiny_src");
        let ext_tiny_src = extended_length_path(&tiny_src.to_string_lossy());
        std::fs::create_dir_all(&ext_tiny_src).expect("mkdir tiny");
        let tiny_payload = vec![0x5Au8; 512];
        for i in 0..200 {
            std::fs::write(format!(r"{ext_tiny_src}\f_{i:03}.bin"), &tiny_payload)
                .expect("write tiny");
        }

        let tiny_dst_copy = long_base.join("x4_tiny_dst_copy");
        let t0 = Instant::now();
        let mut scratch = TransferScratch::new();
        copy_tree_extended(
            &tiny_src.to_string_lossy(),
            &tiny_dst_copy.to_string_lossy(),
            false,
            &cancel_none,
            &mut scratch,
        )
        .expect("tiny copy");
        let dt_tiny_copy = t0.elapsed();
        let (allocs, hashed, reread) = (
            scratch.buffer_allocs,
            scratch.bytes_checksummed,
            scratch.bytes_reread,
        );
        println!(
            "AFTER X4_TINY_COPY files=200 bytes={} allocs={allocs} checksummed={hashed} reread={reread} elapsed_ms={:.2}",
            200 * 512,
            dt_tiny_copy.as_secs_f64() * 1000.0
        );
        assert_eq!(allocs, 1, "200 tiny files plain copy must reuse 1 buffer");
        assert_eq!(hashed, 0, "plain copy must not compute unused checksums");
        assert_eq!(reread, 0, "plain copy must not reread files");

        let tiny_dst_move = long_base.join("x4_tiny_dst_move");
        let t0 = Instant::now();
        let mut scratch = TransferScratch::new();
        move_extended_with_ops_scratch(
            &tiny_src.to_string_lossy(),
            &tiny_dst_move.to_string_lossy(),
            false,
            &cancel_none,
            &fs_cross,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
            &mut scratch,
        )
        .expect("tiny move");
        let dt_tiny_move = t0.elapsed();
        let (allocs, hashed, reread) = (
            scratch.buffer_allocs,
            scratch.bytes_checksummed,
            scratch.bytes_reread,
        );
        println!(
            "AFTER X4_TINY_MOVE files=200 bytes={} allocs={allocs} checksummed={hashed} reread={reread} elapsed_ms={:.2}",
            200 * 512,
            dt_tiny_move.as_secs_f64() * 1000.0
        );
        assert_eq!(
            allocs, 1,
            "200 tiny files move + cleanup must reuse 1 buffer"
        );
        assert_eq!(
            reread,
            2 * 200 * 512,
            "move <=4MiB verifies both dst and src"
        );
        assert_eq!(
            hashed,
            3 * 200 * 512,
            "move <=4MiB hashes on copy, dst verify, and src verify"
        );

        // (b) 4 MiB plain copy & move, 5 MiB (>4 MiB) plain copy & move
        let four_mb = 4 * 1024 * 1024usize;
        let five_mb = 5 * 1024 * 1024usize;
        let f4_src = format!(r"{ext_base}\f4m_src.bin");
        let f4_dst_c = format!(r"{ext_base}\f4m_dst_copy.bin");
        let f4_dst_m = format!(r"{ext_base}\f4m_dst_move.bin");
        std::fs::write(&f4_src, vec![0x3Cu8; four_mb]).expect("write 4m");

        let t0 = Instant::now();
        let mut scratch = TransferScratch::new();
        copy_tree_extended(
            &strip_extended_length_prefix(&f4_src),
            &strip_extended_length_prefix(&f4_dst_c),
            false,
            &cancel_none,
            &mut scratch,
        )
        .expect("4m copy");
        let dt = t0.elapsed();
        let (allocs, hashed, reread) = (
            scratch.buffer_allocs,
            scratch.bytes_checksummed,
            scratch.bytes_reread,
        );
        let mb_s = (four_mb as f64 / (1024.0 * 1024.0)) / dt.as_secs_f64().max(1e-6);
        println!(
            "AFTER X4_4MIB_COPY bytes={four_mb} allocs={allocs} checksummed={hashed} reread={reread} elapsed_ms={:.2} throughput_mibs={mb_s:.1}",
            dt.as_secs_f64() * 1000.0
        );
        assert_eq!(allocs, 1);
        assert_eq!(hashed, 0);
        assert_eq!(reread, 0);

        let t0 = Instant::now();
        let mut scratch = TransferScratch::new();
        move_extended_with_ops_scratch(
            &strip_extended_length_prefix(&f4_src),
            &strip_extended_length_prefix(&f4_dst_m),
            false,
            &cancel_none,
            &fs_cross,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
            &mut scratch,
        )
        .expect("4m move");
        let dt = t0.elapsed();
        let (allocs, hashed, reread) = (
            scratch.buffer_allocs,
            scratch.bytes_checksummed,
            scratch.bytes_reread,
        );
        let mb_s = (four_mb as f64 / (1024.0 * 1024.0)) / dt.as_secs_f64().max(1e-6);
        println!(
            "AFTER X4_4MIB_MOVE bytes={four_mb} allocs={allocs} checksummed={hashed} reread={reread} elapsed_ms={:.2} throughput_mibs={mb_s:.1}",
            dt.as_secs_f64() * 1000.0
        );
        assert_eq!(allocs, 1);
        assert_eq!(reread, 2 * four_mb as u64);
        assert_eq!(hashed, 3 * four_mb as u64);

        let f5_src = format!(r"{ext_base}\f5m_src.bin");
        let f5_dst_c = format!(r"{ext_base}\f5m_dst_copy.bin");
        let f5_dst_m = format!(r"{ext_base}\f5m_dst_move.bin");
        std::fs::write(&f5_src, vec![0x7Du8; five_mb]).expect("write 5m");

        let t0 = Instant::now();
        let mut scratch = TransferScratch::new();
        copy_tree_extended(
            &strip_extended_length_prefix(&f5_src),
            &strip_extended_length_prefix(&f5_dst_c),
            false,
            &cancel_none,
            &mut scratch,
        )
        .expect("5m copy");
        let dt = t0.elapsed();
        let (allocs, hashed, reread) = (
            scratch.buffer_allocs,
            scratch.bytes_checksummed,
            scratch.bytes_reread,
        );
        let mb_s = (five_mb as f64 / (1024.0 * 1024.0)) / dt.as_secs_f64().max(1e-6);
        println!(
            "AFTER X4_5MIB_COPY bytes={five_mb} allocs={allocs} checksummed={hashed} reread={reread} elapsed_ms={:.2} throughput_mibs={mb_s:.1}",
            dt.as_secs_f64() * 1000.0
        );
        assert_eq!(allocs, 1);
        assert_eq!(hashed, 0);
        assert_eq!(reread, 0);

        let t0 = Instant::now();
        let mut scratch = TransferScratch::new();
        move_extended_with_ops_scratch(
            &strip_extended_length_prefix(&f5_src),
            &strip_extended_length_prefix(&f5_dst_m),
            false,
            &cancel_none,
            &fs_cross,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
            &mut scratch,
        )
        .expect("5m move");
        let dt = t0.elapsed();
        let (allocs, hashed, reread) = (
            scratch.buffer_allocs,
            scratch.bytes_checksummed,
            scratch.bytes_reread,
        );
        let mb_s = (five_mb as f64 / (1024.0 * 1024.0)) / dt.as_secs_f64().max(1e-6);
        println!(
            "AFTER X4_5MIB_MOVE bytes={five_mb} allocs={allocs} checksummed={hashed} reread={reread} elapsed_ms={:.2} throughput_mibs={mb_s:.1}",
            dt.as_secs_f64() * 1000.0
        );
        assert_eq!(allocs, 1);
        assert_eq!(hashed, 0, "move >4MiB must not compute unused checksum");
        assert_eq!(reread, 0, "move >4MiB must not reread file");
    }

    fn fallback_fixture(tag: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_base = dir.path().join("x".repeat(115)).join(tag.repeat(115));
        let ext_base = extended_length_path(&long_base.to_string_lossy());
        std::fs::create_dir_all(&ext_base).expect("mkdir base");
        (dir, ext_base)
    }

    fn forced_move(
        src: &str,
        dst: &str,
        replace: bool,
        fs: &FaultInjectingExtendedFs,
    ) -> std::result::Result<Option<CopyManifest>, ExtendedOpError> {
        move_extended_with_ops(
            &strip_extended_length_prefix(src),
            &strip_extended_length_prefix(dst),
            replace,
            &AtomicBool::new(false),
            fs,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
    }

    fn reported_paths(err: &ExtendedOpError) -> Vec<String> {
        std::iter::once(err.path.clone())
            .chain(err.extra_failures.iter().map(|f| f.path.clone()))
            .collect()
    }

    #[test]
    fn fallback_x5_directory_pairs_are_verified_before_removal() {
        let (_dir, base) = fallback_fixture("5");
        let src = format!(r"{base}\src");
        let dst = format!(r"{base}\dst");
        for sub in ["rebound", "lost_target", r"plain\deep_empty"] {
            std::fs::create_dir_all(format!(r"{src}\{sub}")).expect("mkdir");
        }
        let parked = format!(r"{base}\parked_original");
        let (s, d, k) = (src.clone(), dst.clone(), parked.clone());
        let fs = FaultInjectingExtendedFs {
            before_cleanup: Some(Box::new(move |_, _| {
                std::fs::rename(format!(r"{s}\rebound"), &k).expect("park original");
                std::fs::create_dir(format!(r"{s}\rebound")).expect("rebind source name");
                std::fs::remove_dir(format!(r"{d}\lost_target")).expect("lose target");
            })),
            ..Default::default()
        };
        let res = forced_move(&src, &dst, false, &fs);
        assert!(
            Path::new(&format!(r"{src}\rebound")).is_dir(),
            "a replacement directory must never be removed"
        );
        assert!(
            Path::new(&format!(r"{src}\lost_target")).is_dir(),
            "the surviving original must remain once its destination vanished"
        );
        let err = res.expect_err("changed pairs must be reported");
        assert!(Path::new(&parked).is_dir());
        assert!(
            !Path::new(&format!(r"{src}\plain")).exists(),
            "verified directories are still removed in post-order"
        );
        assert!(Path::new(&format!(r"{dst}\plain\deep_empty")).is_dir());
        let paths = reported_paths(&err);
        assert!(paths.iter().any(|p| p.ends_with("rebound")), "{paths:?}");
        assert!(
            paths.iter().any(|p| p.ends_with("lost_target")),
            "{paths:?}"
        );
    }

    #[test]
    fn fallback_x5_directory_owned_streams_are_preserved() {
        let (_dir, base) = fallback_fixture("6");
        let src = format!(r"{base}\src");
        let nested = format!(r"{src}\nested_empty");
        std::fs::create_dir_all(&nested).expect("mkdir");
        std::fs::write(format!("{nested}:owned"), b"DIRECTORY_STREAM").expect("dir stream");

        let dst = format!(r"{base}\dst");
        let res = forced_move(&src, &dst, false, &FaultInjectingExtendedFs::default());
        let at_src = std::fs::read(format!("{nested}:owned")).ok();
        let at_dst = std::fs::read(format!(r"{dst}\nested_empty:owned")).ok();
        assert!(
            at_src.as_deref() == Some(b"DIRECTORY_STREAM")
                || at_dst.as_deref() == Some(b"DIRECTORY_STREAM"),
            "directory-owned data vanished: ok={}",
            res.is_ok()
        );
    }

    #[test]
    fn fallback_x6_last_instant_occupant_is_never_destroyed() {
        let (_dir, base) = fallback_fixture("7");
        let src = format!(r"{base}\src.txt");
        let dst = format!(r"{base}\dst.txt");
        let parked = format!(r"{base}\approved_moved_away.txt");
        std::fs::write(&src, b"INCOMING").expect("src");
        std::fs::write(&dst, b"APPROVED").expect("dst");
        let swapped = Arc::new(AtomicBool::new(false));
        let (d, w) = (dst.clone(), Arc::clone(&swapped));
        let fs = FaultInjectingExtendedFs {
            before_commit: Some(Box::new(move |_, _| {
                if std::fs::rename(&d, &parked).is_ok() {
                    std::fs::write(&d, b"COMPETITOR").expect("competitor");
                    w.store(true, Ordering::Release);
                }
            })),
            ..Default::default()
        };
        let res = forced_move(&src, &dst, true, &fs);
        if swapped.load(Ordering::Acquire) {
            assert_eq!(
                std::fs::read(&dst).expect("dst"),
                b"COMPETITOR",
                "an exchanged occupant must be preserved"
            );
            assert!(res.is_err(), "an exchanged occupant must be a conflict");
            assert_eq!(std::fs::read(&src).expect("src"), b"INCOMING");
        } else {
            res.expect("exchange was excluded, so the replacement succeeds");
            assert_eq!(std::fs::read(&dst).expect("dst"), b"INCOMING");
            assert!(!Path::new(&src).exists());
        }
    }

    #[test]
    fn fallback_x7_stream_edits_are_excluded_or_preserve_the_source() {
        let limit = K_EXTENDED_HASH_VERIFY_MAX_BYTES as usize;
        let mut unsafe_cases = Vec::new();
        for size in [16usize, limit - 1, limit, limit + 1] {
            for side in ["src", "dst"] {
                let (_dir, base) = fallback_fixture("8");
                let src = format!(r"{base}\src.txt");
                let dst = format!(r"{base}\dst.txt");
                std::fs::write(&src, b"primary").expect("src");
                std::fs::write(format!("{src}:s"), vec![b'A'; size]).expect("stream");
                let target = format!(r"{base}\{side}.txt:s");
                let edited = Arc::new(AtomicBool::new(false));
                let w = Arc::clone(&edited);
                let fs = FaultInjectingExtendedFs {
                    before_unlink: Some(Box::new(move |_, _| {
                        if std::fs::write(&target, vec![b'B'; size]).is_ok() {
                            w.store(true, Ordering::Release);
                        }
                    })),
                    ..Default::default()
                };
                let res = forced_move(&src, &dst, false, &fs);
                let late_edit = edited.load(Ordering::Acquire);
                println!("PROBE X7 size={size} side={side} late_edit_allowed={late_edit}");
                if late_edit {
                    if res.is_ok() || !Path::new(&src).exists() {
                        unsafe_cases.push((size, side));
                    }
                } else {
                    res.expect("excluded edit leaves a clean move");
                    assert_eq!(
                        std::fs::read(format!("{dst}:s")).expect("dst stream"),
                        vec![b'A'; size]
                    );
                }
            }
        }
        assert!(
            unsafe_cases.is_empty(),
            "late stream edits lost the source: {unsafe_cases:?}"
        );
    }

    fn count_prior_files_in(dir_ext: &str) -> usize {
        std::fs::read_dir(dir_ext)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(K_PRIOR_PREFIX))
            .count()
    }

    fn attributes_of(path_ext: &str) -> u32 {
        Win32ExtendedFs
            .get_file_attributes(path_ext)
            .expect("attributes")
    }

    fn set_attributes(path_ext: &str, attributes: u32) {
        let w = to_wide_null(path_ext);
        // SAFETY: Setting attributes on a disposable fixture.
        unsafe {
            SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attributes))
                .expect("set attributes");
        }
    }

    #[test]
    fn fallback_x5_directory_stream_outcomes() {
        // Preserved at the destination, including a stream beyond the file hash limit.
        let (_dir, base) = fallback_fixture("a");
        let src = format!(r"{base}\src");
        let dst = format!(r"{base}\dst");
        let large = vec![7u8; K_EXTENDED_HASH_VERIFY_MAX_BYTES as usize + 1];
        std::fs::create_dir_all(format!(r"{src}\empty")).expect("mkdir");
        std::fs::write(format!("{src}:root_note"), b"ROOT").expect("root stream");
        std::fs::write(format!(r"{src}\empty:large"), &large).expect("large stream");
        // Folders customised in Explorer carry the read-only attribute.
        set_attributes(&format!(r"{src}\empty"), FILE_ATTRIBUTE_READONLY.0);
        forced_move(&src, &dst, false, &FaultInjectingExtendedFs::default()).expect("move");
        assert!(!Path::new(&src).exists());
        assert_eq!(
            std::fs::read(format!("{dst}:root_note")).expect("root stream"),
            b"ROOT"
        );
        assert!(std::fs::read(format!(r"{dst}\empty:large")).expect("large") == large);

        // A backend without streams, or one that cannot enumerate them, keeps the original whole.
        for fs in [
            FaultInjectingExtendedFs {
                named_stream_cap: Some(NamedStreamCapOverride::Unsupported),
                ..Default::default()
            },
            FaultInjectingExtendedFs {
                fail_streams_suffix: Some("src".to_owned()),
                ..Default::default()
            },
        ] {
            let (_dir, base) = fallback_fixture("b");
            let src = format!(r"{base}\src");
            let dst = format!(r"{base}\dst");
            std::fs::create_dir_all(&src).expect("mkdir");
            std::fs::write(format!("{src}:note"), b"NOTE").expect("stream");
            let err = forced_move(&src, &dst, false, &fs).expect_err("must refuse");
            assert!(err.path.ends_with("src"), "{err:?}");
            assert!(!err.details.is_empty());
            assert!(!Path::new(&dst).exists(), "no empty shell is left behind");
            assert_eq!(
                std::fs::read(format!("{src}:note")).expect("stream"),
                b"NOTE"
            );
        }

        // Drift on either side after the copy, and a stream attached at the last moment.
        for (stage, victim) in [("cleanup", "src"), ("cleanup", "dst"), ("unlink", "src")] {
            let (_dir, base) = fallback_fixture("c");
            let src = format!(r"{base}\src");
            let dst = format!(r"{base}\dst");
            std::fs::create_dir_all(&src).expect("mkdir");
            std::fs::write(format!("{src}:note"), b"NOTE").expect("stream");
            let name = if stage == "unlink" { "late" } else { "note" };
            let target = format!(r"{base}\{victim}:{name}");
            let hook: CleanupHook = Box::new(move |_, _| {
                std::fs::write(&target, b"EDIT").expect("edit stream");
            });
            let mut fs = FaultInjectingExtendedFs::default();
            if stage == "unlink" {
                fs.before_unlink = Some(hook);
            } else {
                fs.before_cleanup = Some(hook);
            }
            forced_move(&src, &dst, false, &fs).expect_err("drift must be reported");
            assert!(
                Path::new(&src).is_dir(),
                "{stage}/{victim}: original must remain"
            );
            assert!(
                std::fs::read(format!("{src}:note")).is_ok(),
                "{stage}/{victim}: original data must stay readable"
            );
        }

        // A destination directory that already owns a different stream is a conflict; a retry of an
        // identical one is not.
        for (existing, ok) in [(b"MINE".as_slice(), false), (b"NOTE".as_slice(), true)] {
            let (_dir, base) = fallback_fixture("d");
            let src = format!(r"{base}\src");
            let dst = format!(r"{base}\dst");
            std::fs::create_dir_all(&src).expect("mkdir");
            std::fs::create_dir_all(&dst).expect("mkdir");
            std::fs::write(format!("{src}:note"), b"NOTE").expect("stream");
            std::fs::write(format!("{dst}:note"), existing).expect("stream");
            let res = forced_move(&src, &dst, true, &FaultInjectingExtendedFs::default());
            assert_eq!(res.is_ok(), ok);
            assert_eq!(Path::new(&src).exists(), !ok);
            assert_eq!(
                std::fs::read(format!("{dst}:note")).expect("stream"),
                existing
            );
        }
    }

    #[test]
    fn fallback_x6_vacancy_competitor_and_failed_publication() {
        // A competitor that claims the vacant name wins; the approved bytes stay recoverable.
        let (_dir, base) = fallback_fixture("e");
        let src = format!(r"{base}\src.txt");
        let dst = format!(r"{base}\dst.txt");
        std::fs::write(&src, b"INCOMING").expect("src");
        std::fs::write(&dst, b"APPROVED").expect("dst");
        let fs = FaultInjectingExtendedFs {
            in_vacancy: Some(Box::new(|dst| {
                std::fs::write(dst, b"COMPETITOR").expect("claim vacant name");
            })),
            ..Default::default()
        };
        let err = forced_move(&src, &dst, true, &fs).expect_err("conflict");
        assert_eq!(err.hresult, hresult_from_win32(ERROR_ALREADY_EXISTS.0));
        assert!(err.cleanup_hresult < 0);
        assert_eq!(std::fs::read(&dst).expect("dst"), b"COMPETITOR");
        assert_eq!(std::fs::read(&src).expect("src"), b"INCOMING");
        assert_eq!(count_stage_files_in(&base), 0);
        let kept = err
            .details
            .split("preserved at ")
            .nth(1)
            .expect("details name the preserved file");
        assert_eq!(
            std::fs::read(extended_length_path(kept)).expect("approved bytes"),
            b"APPROVED"
        );

        // A refused publication puts the approved file back under its own name.
        let (_dir, base) = fallback_fixture("f");
        let src = format!(r"{base}\src.txt");
        let dst = format!(r"{base}\dst.txt");
        std::fs::write(&src, b"INCOMING").expect("src");
        std::fs::write(&dst, b"APPROVED").expect("dst");
        let fs = FaultInjectingExtendedFs {
            fail_publish: Some(ERROR_NOT_SUPPORTED.0),
            ..Default::default()
        };
        let err = forced_move(&src, &dst, true, &fs).expect_err("unsupported");
        assert_eq!(err.hresult, hresult_from_win32(ERROR_NOT_SUPPORTED.0));
        assert_eq!(err.cleanup_hresult, S_OK.0);
        assert_eq!(std::fs::read(&dst).expect("dst"), b"APPROVED");
        assert_eq!(std::fs::read(&src).expect("src"), b"INCOMING");
        assert_eq!(count_stage_files_in(&base) + count_prior_files_in(&base), 0);

        // Rebinding the parent while the stage is open is refused by NTFS, so the publication cannot
        // land in a different directory.
        let (_dir, base) = fallback_fixture("9");
        let src = format!(r"{base}\src.txt");
        let parent = format!(r"{base}\parent");
        let dst = format!(r"{parent}\dst.txt");
        std::fs::create_dir(&parent).expect("mkdir");
        std::fs::write(&src, b"INCOMING").expect("src");
        std::fs::write(&dst, b"APPROVED").expect("dst");
        let rebound = Arc::new(AtomicBool::new(false));
        let (from, to, w) = (
            parent.clone(),
            format!(r"{base}\elsewhere"),
            Arc::clone(&rebound),
        );
        let fs = FaultInjectingExtendedFs {
            before_commit: Some(Box::new(move |_, _| {
                w.store(std::fs::rename(&from, &to).is_ok(), Ordering::Release);
            })),
            ..Default::default()
        };
        forced_move(&src, &dst, true, &fs).expect("replacement");
        assert!(!rebound.load(Ordering::Acquire));
        assert_eq!(std::fs::read(&dst).expect("dst"), b"INCOMING");
        assert_eq!(count_prior_files_in(&parent), 0);
    }

    #[test]
    fn fallback_x7_between_copy_and_cleanup_and_stream_budget() {
        // Same-length edits after the copy, below and above the hashing limit.
        let limit = K_EXTENDED_HASH_VERIFY_MAX_BYTES as usize;
        for size in [32usize, limit + 1] {
            for side in ["src", "dst"] {
                let (_dir, base) = fallback_fixture("h");
                let src = format!(r"{base}\src.txt");
                let dst = format!(r"{base}\dst.txt");
                std::fs::write(&src, b"primary").expect("src");
                std::fs::write(format!("{src}:s"), vec![b'A'; size]).expect("stream");
                let target = format!(r"{base}\{side}.txt:s");
                let fs = FaultInjectingExtendedFs {
                    before_cleanup: Some(Box::new(move |_, _| {
                        std::fs::write(&target, vec![b'B'; size]).expect("edit");
                    })),
                    ..Default::default()
                };
                forced_move(&src, &dst, false, &fs).expect_err("drift");
                let survivor = std::fs::read(format!("{src}:s")).expect("source stream");
                let expected = if side == "src" { b'B' } else { b'A' };
                assert!(survivor.iter().all(|&b| b == expected), "{size}/{side}");
            }
        }

        // A stream attached after the inventory check must not disappear with the source.
        let (_dir, base) = fallback_fixture("i");
        let src = format!(r"{base}\src.txt");
        let dst = format!(r"{base}\dst.txt");
        std::fs::write(&src, b"primary").expect("src");
        let late = format!("{src}:late");
        let hook_late = late.clone();
        let fs = FaultInjectingExtendedFs {
            before_unlink: Some(Box::new(move |_, _| {
                std::fs::write(&hook_late, b"LATE").expect("attach stream");
            })),
            ..Default::default()
        };
        forced_move(&src, &dst, false, &fs).expect_err("late stream");
        assert_eq!(std::fs::read(&late).expect("late stream"), b"LATE");

        // At the budget every stream is guarded on both sides; one more is refused before copying.
        for (count, ok) in [
            (K_MAX_GUARDED_NAMED_STREAMS, true),
            (K_MAX_GUARDED_NAMED_STREAMS + 1, false),
        ] {
            let (_dir, base) = fallback_fixture("j");
            let src = format!(r"{base}\src.txt");
            let dst = format!(r"{base}\dst.txt");
            std::fs::write(&src, b"primary").expect("src");
            for i in 0..count {
                std::fs::write(format!("{src}:s{i:03}"), b"x").expect("stream");
            }
            let mut scratch = TransferScratch::new();
            let res = move_extended_with_ops_scratch(
                &strip_extended_length_prefix(&src),
                &strip_extended_length_prefix(&dst),
                false,
                &AtomicBool::new(false),
                &FaultInjectingExtendedFs::default(),
                K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
                &mut scratch,
            );
            println!(
                "MEASURE X7 streams={count} moved={} peak_guard_handles={}",
                res.is_ok(),
                scratch.peak_guard_handles
            );
            assert_eq!(res.is_ok(), ok);
            assert_eq!(Path::new(&src).exists(), !ok);
            assert_eq!(Path::new(&dst).exists(), ok);
            assert!(scratch.peak_guard_handles <= 2 + 2 * K_MAX_GUARDED_NAMED_STREAMS);
        }
    }

    #[test]
    fn fallback_x8_metadata_and_unlink_outcomes() {
        let read_only_hidden = FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0;
        let setup = |tag: &str| {
            let (dir, base) = fallback_fixture(tag);
            let src = format!(r"{base}\src.txt");
            let dst = format!(r"{base}\dst.txt");
            std::fs::write(&src, b"INCOMING").expect("src");
            std::fs::write(&dst, b"APPROVED").expect("dst");
            set_attributes(&src, read_only_hidden);
            (dir, base, src, dst)
        };

        // Required metadata refused: nothing is published and both originals are untouched.
        let (_dir, base, src, dst) = setup("k");
        let fs = FaultInjectingExtendedFs {
            fail_basic_info: vec![
                BasicInfoPurpose::PublishAll,
                BasicInfoPurpose::PublishRequired,
            ],
            ..Default::default()
        };
        let err = forced_move(&src, &dst, true, &fs).expect_err("required metadata");
        assert!(err.details.contains("nothing was published"), "{err:?}");
        assert_eq!(std::fs::read(&dst).expect("dst"), b"APPROVED");
        assert_eq!(std::fs::read(&src).expect("src"), b"INCOMING");
        assert_eq!(attributes_of(&src) & read_only_hidden, read_only_hidden);
        assert_eq!(count_stage_files_in(&base) + count_prior_files_in(&base), 0);
        set_attributes(&src, FILE_ATTRIBUTE_NORMAL.0);

        // Only the optional timestamps refused: the move completes with the required metadata.
        let (_dir, _base, src, dst) = setup("l");
        let modified = std::fs::metadata(&src)
            .expect("metadata")
            .modified()
            .expect("mtime");
        let fs = FaultInjectingExtendedFs {
            fail_basic_info: vec![BasicInfoPurpose::PublishAll],
            ..Default::default()
        };
        forced_move(&src, &dst, true, &fs).expect("optional metadata is not a failure");
        assert!(!Path::new(&src).exists());
        assert_eq!(attributes_of(&dst) & read_only_hidden, read_only_hidden);
        assert_eq!(
            std::fs::metadata(&dst)
                .expect("metadata")
                .modified()
                .expect("mtime"),
            modified
        );
        set_attributes(&dst, FILE_ATTRIBUTE_NORMAL.0);

        // A replacement keeps the source's creation time despite NTFS name tunneling.
        let (_dir, _base, src, dst) = setup("m");
        let old = filetime_ticks_days_ago(400);
        set_creation_time(&dst, old);
        let created = std::fs::metadata(&src)
            .expect("metadata")
            .created()
            .expect("ctime");
        forced_move(&src, &dst, true, &FaultInjectingExtendedFs::default()).expect("move");
        assert_eq!(
            std::fs::metadata(&dst)
                .expect("metadata")
                .created()
                .expect("ctime"),
            created
        );
        set_attributes(&dst, FILE_ATTRIBUTE_NORMAL.0);

        // Unlink refused, with and without the read-only aware unlink: the copy is reported as
        // published and the original keeps its attributes.
        for legacy in [false, true] {
            let (_dir, _base, src, dst) = setup("n");
            let fs = FaultInjectingExtendedFs {
                no_extended_disposition: legacy,
                fail_unlink_suffix: Some("src.txt".to_owned()),
                ..Default::default()
            };
            let err = forced_move(&src, &dst, true, &fs).expect_err("unlink refused");
            assert_eq!(err.hresult, hresult_from_win32(ERROR_ACCESS_DENIED.0));
            assert_eq!(err.cleanup_hresult, S_OK.0);
            assert!(err.details.contains("dst.txt is complete"), "{err:?}");
            assert_eq!(std::fs::read(&dst).expect("dst"), b"INCOMING");
            assert_eq!(std::fs::read(&src).expect("src"), b"INCOMING");
            assert_eq!(attributes_of(&src) & read_only_hidden, read_only_hidden);
            set_attributes(&src, FILE_ATTRIBUTE_NORMAL.0);
            set_attributes(&dst, FILE_ATTRIBUTE_NORMAL.0);
        }

        // A failed restoration is reported rather than hidden.
        let (_dir, _base, src, dst) = setup("o");
        let fs = FaultInjectingExtendedFs {
            no_extended_disposition: true,
            fail_unlink_suffix: Some("src.txt".to_owned()),
            fail_basic_info: vec![BasicInfoPurpose::RestoreAttributes],
            ..Default::default()
        };
        let err = forced_move(&src, &dst, true, &fs).expect_err("restore refused");
        assert!(err.cleanup_hresult < 0);
        assert!(err.details.contains("could not be restored"), "{err:?}");
        set_attributes(&dst, FILE_ATTRIBUTE_NORMAL.0);

        // The classic unlink still removes a read-only original.
        let (_dir, _base, src, dst) = setup("p");
        let fs = FaultInjectingExtendedFs {
            no_extended_disposition: true,
            ..Default::default()
        };
        forced_move(&src, &dst, true, &fs).expect("classic unlink");
        assert!(!Path::new(&src).exists());
        set_attributes(&dst, FILE_ATTRIBUTE_NORMAL.0);

        // The replaced file cannot be removed: published copy and residue are both reported, and a
        // move keeps its source.
        let (_dir, base, src, dst) = setup("q");
        let fs = FaultInjectingExtendedFs {
            fail_unlink_suffix: Some(K_PRIOR_PREFIX.to_owned()),
            ..Default::default()
        };
        let err = forced_move(&src, &dst, true, &fs).expect_err("residue");
        assert!(err.cleanup_hresult < 0);
        assert!(err.details.contains(K_PRIOR_PREFIX), "{err:?}");
        assert_eq!(std::fs::read(&dst).expect("dst"), b"INCOMING");
        assert_eq!(std::fs::read(&src).expect("src"), b"INCOMING");
        assert_eq!(count_prior_files_in(&base), 1);
        set_attributes(&src, FILE_ATTRIBUTE_NORMAL.0);
        set_attributes(&dst, FILE_ATTRIBUTE_NORMAL.0);
    }

    #[test]
    fn fallback_cancel_during_cleanup_reports_partial_outcome() {
        let (_dir, base) = fallback_fixture("r");
        let src = format!(r"{base}\src");
        let dst = format!(r"{base}\dst");
        std::fs::create_dir_all(&src).expect("mkdir");
        for name in ["a.txt", "b.txt"] {
            std::fs::write(format!(r"{src}\{name}"), name).expect("file");
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let fs = FaultInjectingExtendedFs {
            before_unlink: Some(Box::new(move |_, _| flag.store(true, Ordering::Release))),
            ..Default::default()
        };
        let err = move_extended_with_ops(
            &strip_extended_length_prefix(&src),
            &strip_extended_length_prefix(&dst),
            false,
            &cancel,
            &fs,
            K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
        )
        .expect_err("cancelled");
        assert_eq!(err.hresult, hresult_from_win32(ERROR_CANCELLED.0));
        assert!(err.details.contains("1 verified originals"), "{err:?}");
        for name in ["a.txt", "b.txt"] {
            assert!(Path::new(&format!(r"{dst}\{name}")).exists());
        }
        assert_eq!(std::fs::read_dir(&src).expect("src").count(), 1);
    }

    fn filetime_ticks_days_ago(days: u64) -> i64 {
        let since_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs()
            - days * 86_400;
        ((since_unix + 11_644_473_600) * 10_000_000) as i64
    }

    fn set_creation_time(path_ext: &str, ticks: i64) {
        let handle = open_for_transfer(
            path_ext,
            FILE_WRITE_ATTRIBUTES.0,
            FILE_SHARE_READ,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .expect("open");
        set_handle_basic_info(
            handle.as_raw(),
            &FILE_BASIC_INFO {
                CreationTime: ticks,
                ..Default::default()
            },
        )
        .expect("set creation time");
    }

    #[test]
    fn delivery_o1_o2_readiness_bounded_admission_and_teardown_reconciliation() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. O1: start() with valid readiness waits until STA thread ID is published.
        let ops_ok = FileOperations::new();
        assert!(ops_ok.start(BridgeHwnd(1)));
        let tid_immediately_after_start = ops_ok.worker_thread_id.load(Ordering::Acquire);
        assert_ne!(
            tid_immediately_after_start, 0,
            "start() must publish STA thread ID before returning"
        );
        ops_ok.stop();

        // 2. O1: COM init failure AFTER pre-enqueue drains queue, returns false, leaves 0 outstanding.
        let pre_src = dir.path().join("pre_fail.txt");
        std::fs::write(&pre_src, b"PRE_SENTINEL").expect("write pre");
        let ops_pre_fail = FileOperations::new();
        ops_pre_fail.set_test_hooks(FileOpsTestHooks {
            com_init_error: Some(E_FAIL.0),
            ..Default::default()
        });
        ops_pre_fail.enqueue(BridgeFileOpRequest {
            kind: BridgeFileOpKind::Rename,
            sources: vec![pre_src.to_string_lossy().into_owned()],
            destination: String::new(),
            new_name: "should_not_exist.txt".to_owned(),
            recycle: false,
            record_history: true,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token: 0,
            batch_rename_pairs: Vec::new(),
        });
        assert!(
            !ops_pre_fail.start(BridgeHwnd(1)),
            "start() must return false on COM init failure"
        );
        assert!(!ops_pre_fail.has_outstanding_work());
        assert_eq!(ops_pre_fail.pending_history_token_count(), 0);
        assert!(pre_src.is_file());
        assert!(!dir.path().join("should_not_exist.txt").exists());

        // 3. O1: Enqueue AFTER failed start settles immediately without stranding work.
        ops_pre_fail.enqueue(BridgeFileOpRequest {
            kind: BridgeFileOpKind::Rename,
            sources: vec![pre_src.to_string_lossy().into_owned()],
            destination: String::new(),
            new_name: "also_not_created.txt".to_owned(),
            recycle: false,
            record_history: true,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token: 0,
            batch_rename_pairs: Vec::new(),
        });
        assert!(!ops_pre_fail.has_outstanding_work());
        assert_eq!(ops_pre_fail.pending_history_token_count(), 0);
        assert!(pre_src.is_file());

        // 4. O1: Bounded admission rejects overflow cleanly without stranding.
        let ops_bound = FileOperations::new();
        ops_bound.set_test_hooks(FileOpsTestHooks {
            max_queued_override: Some(1),
            ..Default::default()
        });
        let dummy_req = |name: &str| BridgeFileOpRequest {
            kind: BridgeFileOpKind::CreateFile,
            sources: Vec::new(),
            destination: dir.path().to_string_lossy().into_owned(),
            new_name: name.to_owned(),
            recycle: false,
            record_history: false,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token: 0,
            batch_rename_pairs: Vec::new(),
        };
        ops_bound.enqueue(dummy_req("slot_1.txt"));
        ops_bound.enqueue(dummy_req("overflow_2.txt"));
        assert_eq!(ops_bound.queue_state.lock().queue.len(), 1);
        ops_bound.stop();
        assert!(!ops_bound.has_outstanding_work());

        // 5. O2: Failed PostMessageW on real mutation preserves terminal outcome and reconciles on teardown.
        let o2_src = dir.path().join("o2_alpha.txt");
        let o2_dst = dir.path().join("o2_beta.txt");
        std::fs::write(&o2_src, b"O2_PAYLOAD").expect("write o2");
        let ops_o2 = FileOperations::new();
        assert!(ops_o2.start(BridgeHwnd(1)));
        ops_o2.enqueue(BridgeFileOpRequest {
            kind: BridgeFileOpKind::Rename,
            sources: vec![o2_src.to_string_lossy().into_owned()],
            destination: String::new(),
            new_name: "o2_beta.txt".to_owned(),
            recycle: false,
            record_history: true,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token: 0,
            batch_rename_pairs: Vec::new(),
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while ops_o2.has_outstanding_work() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(o2_dst.is_file() && !o2_src.exists());
        assert_eq!(ops_o2.pending_terminal_count(), 1);
        assert!(!ops_o2.has_retained_progress());
        ops_o2.stop();
        assert!(
            ops_o2.can_undo(),
            "teardown must reconcile unconsumed terminal outcome into history"
        );
        assert_eq!(ops_o2.undo_history_snapshot().len(), 1);
        assert_eq!(ops_o2.pending_terminal_count(), 0);
        assert_eq!(ops_o2.pending_history_token_count(), 0);

        // 6. O2: Duplicate delivery with same operation_id is strictly idempotent.
        let ops_dup = FileOperations::new();
        let ev_normal = FileOpPostedEvent {
            operation_id: 77,
            bridge: BridgeFileOpEvent {
                kind: BridgeFileOpEventKind::Completed,
                operation: BridgeFileOpKind::Rename,
                current_item: String::new(),
                completed: 1,
                total: 1,
                percent: 100,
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
            reversible_operation: Some(ReversibleOperation {
                kind: ReversibleOperationKind::Rename,
                paths: vec![ReversiblePath {
                    original_path: o2_src.to_string_lossy().into_owned(),
                    resulting_path: o2_dst.to_string_lossy().into_owned(),
                    shell_item_id: Vec::new(),
                }],
            }),
            history_outcomes: Vec::new(),
        };
        ops_dup.record_completed_event(&ev_normal);
        ops_dup.record_completed_event(&ev_normal);
        ops_dup.record_completed_event(&ev_normal);
        assert_eq!(ops_dup.undo_history_snapshot().len(), 1);
        println!(
            "AFTER O1_O2 tid_after_start={tid_immediately_after_start} can_undo_after_failed_post={} undo_len_after_teardown={} undo_len_after_3_dup_deliveries={}",
            ops_o2.can_undo(),
            ops_o2.undo_history_snapshot().len(),
            ops_dup.undo_history_snapshot().len()
        );
    }

    /// Fallback move throughput on tiny and large transfers. Run explicitly with `--ignored`.
    #[test]
    #[ignore = "measurement"]
    fn bench_fallback_move_throughput() {
        const K_WARMUP: usize = 2;
        const K_TRIALS: usize = 9;
        let fs = FaultInjectingExtendedFs::default();
        let cancel = AtomicBool::new(false);
        // (name, directories, files per directory, bytes per file, replace existing file)
        let cases = [
            ("tiny_1000x4k", 40usize, 25usize, 4096usize, false),
            ("large_1x256m", 0, 1, 256 * 1024 * 1024, false),
            ("replace_1x64k", 0, 1, 64 * 1024, true),
        ];
        for (name, dirs, per_dir, size, replace) in cases {
            let mut samples = Vec::new();
            let mut manifest_bytes = 0;
            for trial in 0..K_WARMUP + K_TRIALS {
                let dir = tempfile::tempdir().expect("tempdir");
                let src = dir.path().join("src");
                let dst = dir.path().join("dst");
                let payload = vec![(trial as u8).wrapping_add(1); size];
                if dirs == 0 {
                    std::fs::write(&src, &payload).expect("write");
                } else {
                    for d in 0..dirs {
                        let sub = src.join(format!("d{d:02}"));
                        std::fs::create_dir_all(&sub).expect("mkdir");
                        for f in 0..per_dir {
                            std::fs::write(sub.join(format!("f{f:02}")), &payload).expect("write");
                        }
                    }
                }
                if replace {
                    std::fs::write(&dst, b"prior").expect("write");
                }
                let start = std::time::Instant::now();
                let manifest = move_extended_with_ops(
                    &src.to_string_lossy(),
                    &dst.to_string_lossy(),
                    replace,
                    &cancel,
                    &fs,
                    K_DEFAULT_COPY_MANIFEST_MAX_BYTES,
                )
                .expect("move")
                .expect("manifest");
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                manifest_bytes = manifest.estimated_memory_bytes();
                assert!(!src.exists() && dst.exists());
                if trial >= K_WARMUP {
                    samples.push(elapsed);
                }
            }
            samples.sort_by(f64::total_cmp);
            println!(
                "BENCH_METRIC track=X name=fallback_{name} median_ms={:.2} p95_ms={:.2} trials={K_TRIALS} warmup={K_WARMUP} manifest_bytes={manifest_bytes}",
                samples[K_TRIALS / 2],
                samples[K_TRIALS - 1],
            );
        }
    }
}
