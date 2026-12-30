//! Coalesced `ReadDirectoryChangesExW` / `ReadDirectoryChangesW` watcher
//! (`75 ms` debounce, `32`-root LRU, pause after `8` overflows, `FILE_FLAG_OPEN_NO_RECALL`).

use std::collections::{BTreeMap, VecDeque};
use std::mem::offset_of;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ff_ipc::handle::EventGuard;
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::windows_path::{
    compare_windows_path_u16, is_same_or_descendant_windows_path_u16, windows_path_equal_u16,
};
use parking_lot::{Condvar, Mutex};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING, ERROR_NOT_FOUND,
    ERROR_NOT_SUPPORTED, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, ERROR_SUCCESS,
    ERROR_TOO_MANY_OPEN_FILES, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
    FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OVERLAPPED, FILE_ID_INFO, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_EXTENDED_INFORMATION,
    FILE_NOTIFY_INFORMATION, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandleEx, OPEN_EXISTING,
    READ_DIRECTORY_NOTIFY_INFORMATION_CLASS, ReadDirectoryChangesW,
    ReadDirectoryNotifyExtendedInformation,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    INFINITE, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::win32_util::{
    RawHandleGuard, extended_api_path_u16, to_wide_nul, u16_to_wide_nul, wide_to_string,
};

/// Maximum concurrently watched directory roots before LRU eviction.
pub const K_MAX_WATCHED_ROOTS: usize = 32;

const K_NOTIFY_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE;
const K_MAX_CONSECUTIVE_WATCH_OVERFLOWS: i32 = 8;
/// How long a folder that changes faster than it can be listed is left alone between listings.
const K_WATCH_OVERFLOW_PAUSE: Duration = Duration::from_secs(2);
const K_WATCH_BUFFER_BYTES: usize = 64 * 1024;
const K_WATCH_COALESCE_WINDOW: Duration = Duration::from_millis(75);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirectoryChangeEvent {
    pub directory_path: Vec<u16>,
    pub relative_file_name: Vec<u16>,
    pub action: u32,
    pub file_attributes: u32,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub overflow_or_rescan: bool,
}

pub type EventCallback = Arc<dyn Fn(&DirectoryChangeEvent) + Send + Sync>;
pub type WatchEvictionCallback = Arc<dyn Fn(&[u16], u64) + Send + Sync>;
#[doc(hidden)]
pub type WatchBeforeCommitHook = Arc<dyn Fn(&[u16], u64) + Send + Sync>;

#[derive(Clone, PartialEq, Eq)]
struct PathKey(Vec<u16>);

impl Ord for PathKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        compare_windows_path_u16(&self.0, &other.0)
    }
}

impl PartialOrd for PathKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct WatchStartupState {
    mutex: Mutex<(bool, bool)>, // (signaled, ready)
    cv: Condvar,
}

/// Identifies a directory for as long as it exists, whatever it is called.
type DirectoryIdentity = (u64, [u8; 16]);

fn directory_identity(directory: &RawHandleGuard) -> Option<DirectoryIdentity> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `directory` is open and `info` is a writable `FILE_ID_INFO` of the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    (ok != 0).then_some((info.VolumeSerialNumber, info.FileId.Identifier))
}

fn identity_at_path(path: &[u16]) -> Option<DirectoryIdentity> {
    let api_path = u16_to_wide_nul(&extended_api_path_u16(path));
    // SAFETY: `api_path` is NUL-terminated UTF-16 and outlives the call.
    let raw = unsafe {
        CreateFileW(
            api_path.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
            ptr::null_mut(),
        )
    };
    directory_identity(&RawHandleGuard::from_raw(raw)?)
}

struct WatchEntry {
    identity: Option<DirectoryIdentity>,
    directory_handle: Arc<RawHandleGuard>,
    stop_event: Arc<EventGuard>,
    stop_requested: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    owner_slot: Arc<Mutex<(u64, EventCallback)>>,
    thread: Option<JoinHandle<()>>,
}

impl WatchEntry {
    fn current_token(&self) -> u64 {
        self.owner_slot.lock().0
    }

    fn signal_stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
        let _ = self.stop_event.set();
        // SAFETY: `directory_handle` is retained alive by `Arc` during `CancelIoEx`.
        unsafe {
            let _ = CancelIoEx(self.directory_handle.as_raw(), ptr::null());
        }
    }

    fn stop(&mut self) {
        self.signal_stop();
        if let Some(handle) = self.thread.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

type ReadDirChangesExFn = unsafe extern "system" fn(
    h_directory: HANDLE,
    lp_buffer: *mut core::ffi::c_void,
    n_buffer_length: u32,
    b_watch_subtree: i32,
    dw_notify_filter: u32,
    lp_bytes_returned: *mut u32,
    lp_overlapped: *mut OVERLAPPED,
    lp_completion_routine: *const core::ffi::c_void,
    read_directory_notify_information_class: READ_DIRECTORY_NOTIFY_INFORMATION_CLASS,
) -> i32;

fn resolve_read_directory_changes_ex_w() -> Option<ReadDirChangesExFn> {
    let kernel32_name = to_wide_nul("kernel32.dll");
    // SAFETY: `kernel32_name` is NUL-terminated.
    let module = unsafe { GetModuleHandleW(kernel32_name.as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is a valid loaded `kernel32.dll` handle and proc name is NUL-terminated.
    let proc = unsafe { GetProcAddress(module, c"ReadDirectoryChangesExW".as_ptr().cast()) }?;
    // SAFETY: `ReadDirectoryChangesExW` matches `ReadDirChangesExFn` Win32 ABI.
    Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadDirChangesExFn>(proc)
    })
}

const fn is_unsupported_extended_watch_error(error: u32) -> bool {
    error == ERROR_INVALID_PARAMETER
        || error == ERROR_NOT_SUPPORTED
        || error == ERROR_INVALID_FUNCTION
}

#[repr(C, align(8))]
struct WatchBuffer {
    bytes: [u8; K_WATCH_BUFFER_BYTES],
}

fn parse_extended_notifications(
    data: &[u8],
    directory_path: &[u16],
) -> Option<Vec<DirectoryChangeEvent>> {
    if data.is_empty() || data.len() > K_WATCH_BUFFER_BYTES {
        return None;
    }
    let min_record_bytes = offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileName);
    let mut out = Vec::new();
    let mut offset = 0usize;
    loop {
        if offset > data.len() || data.len() - offset < min_record_bytes {
            return None;
        }
        let remaining = data.len() - offset;
        let mut info = FILE_NOTIFY_EXTENDED_INFORMATION::default();
        // SAFETY: `min_record_bytes <= remaining`, copying unaligned/aligned header bytes into POD struct.
        unsafe {
            ptr::copy_nonoverlapping(
                data.as_ptr().add(offset),
                (&raw mut info).cast::<u8>(),
                min_record_bytes,
            );
        }
        let record_limit = if info.NextEntryOffset != 0 {
            let next = info.NextEntryOffset as usize;
            if next < min_record_bytes || !next.is_multiple_of(4) || next > remaining {
                return None;
            }
            next
        } else {
            remaining
        };

        let name_bytes = info.FileNameLength as usize;
        if name_bytes == 0
            || !name_bytes.is_multiple_of(2)
            || name_bytes > record_limit - min_record_bytes
        {
            return None;
        }
        let name_start = offset + min_record_bytes;
        let name_slice = &data[name_start..name_start + name_bytes];
        let mut relative_name = Vec::with_capacity(name_bytes / 2);
        for &chunk in name_slice.as_chunks::<2>().0 {
            relative_name.push(u16::from_le_bytes(chunk));
        }

        let is_dir = (info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
        let is_removal =
            info.Action == FILE_ACTION_REMOVED || info.Action == FILE_ACTION_RENAMED_OLD_NAME;
        let (size_bytes, allocated_size_bytes, allocated_size_known) = if is_dir || is_removal {
            (0, 0, false)
        } else {
            let sz = if info.FileSize >= 0 {
                info.FileSize as u64
            } else {
                0
            };
            let alloc_known = info.AllocatedLength >= 0;
            let alloc = if alloc_known {
                info.AllocatedLength as u64
            } else {
                0
            };
            (sz, alloc, alloc_known)
        };

        out.push(DirectoryChangeEvent {
            directory_path: directory_path.to_vec(),
            relative_file_name: relative_name,
            action: info.Action,
            file_attributes: info.FileAttributes,
            size_bytes,
            allocated_size_bytes,
            allocated_size_known,
            overflow_or_rescan: false,
        });

        if info.NextEntryOffset == 0 {
            break;
        }
        offset += info.NextEntryOffset as usize;
    }

    if out.is_empty() { None } else { Some(out) }
}

fn parse_basic_notifications(
    data: &[u8],
    directory_path: &[u16],
) -> Option<Vec<DirectoryChangeEvent>> {
    if data.is_empty() || data.len() > K_WATCH_BUFFER_BYTES {
        return None;
    }
    let min_record_bytes = offset_of!(FILE_NOTIFY_INFORMATION, FileName);
    let mut out = Vec::new();
    let mut offset = 0usize;
    loop {
        if offset > data.len() || data.len() - offset < min_record_bytes {
            return None;
        }
        let remaining = data.len() - offset;
        let mut info = FILE_NOTIFY_INFORMATION::default();
        // SAFETY: `min_record_bytes <= remaining`, copying header bytes into POD struct.
        unsafe {
            ptr::copy_nonoverlapping(
                data.as_ptr().add(offset),
                (&raw mut info).cast::<u8>(),
                min_record_bytes,
            );
        }
        let record_limit = if info.NextEntryOffset != 0 {
            let next = info.NextEntryOffset as usize;
            if next < min_record_bytes || !next.is_multiple_of(4) || next > remaining {
                return None;
            }
            next
        } else {
            remaining
        };

        let name_bytes = info.FileNameLength as usize;
        if name_bytes == 0
            || !name_bytes.is_multiple_of(2)
            || name_bytes > record_limit - min_record_bytes
        {
            return None;
        }
        let name_start = offset + min_record_bytes;
        let name_slice = &data[name_start..name_start + name_bytes];
        let mut relative_name = Vec::with_capacity(name_bytes / 2);
        for &chunk in name_slice.as_chunks::<2>().0 {
            relative_name.push(u16::from_le_bytes(chunk));
        }

        out.push(DirectoryChangeEvent {
            directory_path: directory_path.to_vec(),
            relative_file_name: relative_name,
            action: info.Action,
            file_attributes: 0,
            size_bytes: 0,
            allocated_size_bytes: 0,
            allocated_size_known: false,
            overflow_or_rescan: false,
        });

        if info.NextEntryOffset == 0 {
            break;
        }
        offset += info.NextEntryOffset as usize;
    }

    if out.is_empty() { None } else { Some(out) }
}

fn append_watch_diag(code: DiagnosticCode, path: &[u16], state: &str, error_code: u32) {
    let ev = DiagnosticEvent::new(
        DiagnosticCategory::IndexingError,
        code,
        wide_to_string(path),
        "",
        state,
        error_code,
        0,
    );
    let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
}

struct WatcherTables {
    watches: BTreeMap<PathKey, WatchEntry>,
    access_order: VecDeque<Vec<u16>>,
    eviction_callback: Option<WatchEvictionCallback>,
    next_reservation_id: u64,
    pending_reservations: BTreeMap<PathKey, (u64, u64)>, // path -> (owner_token, reservation_id)
}

/// Coalesced per-directory filesystem watcher bounded by [`K_MAX_WATCHED_ROOTS`] LRU.
pub struct DirectoryWatcher {
    tables: Mutex<WatcherTables>,
    before_commit_hook: Mutex<Option<WatchBeforeCommitHook>>,
}

impl Default for DirectoryWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        self.unwatch_all();
    }
}

impl DirectoryWatcher {
    #[must_use]
    pub fn new() -> Self {
        Self {
            tables: Mutex::new(WatcherTables {
                watches: BTreeMap::new(),
                access_order: VecDeque::new(),
                eviction_callback: None,
                next_reservation_id: 1,
                pending_reservations: BTreeMap::new(),
            }),
            before_commit_hook: Mutex::new(None),
        }
    }

    #[doc(hidden)]
    pub fn set_before_commit_hook_for_testing(&self, hook: Option<WatchBeforeCommitHook>) {
        *self.before_commit_hook.lock() = hook;
    }

    pub fn set_eviction_callback(&self, cb: Option<WatchEvictionCallback>) {
        self.tables.lock().eviction_callback = cb;
    }

    #[must_use]
    pub fn active_watch_count(&self) -> usize {
        self.tables
            .lock()
            .watches
            .values()
            .filter(|e| !e.finished.load(Ordering::Acquire))
            .count()
    }

    #[must_use]
    pub fn is_watching(&self, path: &[u16]) -> bool {
        self.tables
            .lock()
            .watches
            .get(&PathKey(path.to_vec()))
            .is_some_and(|e| !e.finished.load(Ordering::Acquire))
    }

    /// Whether changes to the directory that is at `path` now are being reported. A watch follows
    /// its directory when that is renamed, and then says nothing about another one put in its place.
    #[must_use]
    pub fn is_watching_current_directory(&self, path: &[u16]) -> bool {
        let watched = {
            let tables = self.tables.lock();
            match tables.watches.get(&PathKey(path.to_vec())) {
                Some(entry) if !entry.finished.load(Ordering::Acquire) => entry.identity,
                _ => return false,
            }
        };
        match (watched, identity_at_path(path)) {
            (Some(watched), Some(current)) => watched == current,
            _ => true,
        }
    }

    pub fn watch(
        &self,
        path: &[u16],
        on_changed: EventCallback,
        invoke_callback_on_setup_failure: bool,
    ) -> bool {
        self.watch_with_token(path, 0, on_changed, invoke_callback_on_setup_failure)
    }

    pub fn watch_with_token(
        &self,
        path: &[u16],
        owner_token: u64,
        on_changed: EventCallback,
        invoke_callback_on_setup_failure: bool,
    ) -> bool {
        let key = PathKey(path.to_vec());
        let mut to_stop: Vec<WatchEntry> = Vec::new();
        let reusable = self.is_watching_current_directory(path);

        // Phase 1: Check live watch / reserve slot under brief table lock.
        // Never allow a stale token (`owner_token < existing_token`) to overwrite a newer owner (Z3).
        let reservation_id = {
            let mut tables = self.tables.lock();
            if let Some(existing) = tables.watches.get(&key)
                && !existing.finished.load(Ordering::Acquire)
            {
                let mut slot = existing.owner_slot.lock();
                if owner_token != 0 && slot.0 > owner_token {
                    return false;
                }
                if reusable {
                    *slot = (owner_token, on_changed);
                    drop(slot);
                    if let Some(pos) = tables
                        .access_order
                        .iter()
                        .position(|p| windows_path_equal_u16(p, path))
                        && let Some(item) = tables.access_order.remove(pos)
                    {
                        tables.access_order.push_back(item);
                    }
                    return true;
                }
            }
            if owner_token != 0
                && tables
                    .pending_reservations
                    .get(&key)
                    .is_some_and(|&(pending_tok, _)| pending_tok > owner_token)
            {
                return false;
            }
            if let Some(old_dead) = tables.watches.remove(&key) {
                to_stop.push(old_dead);
                tables
                    .access_order
                    .retain(|p| !windows_path_equal_u16(p, path));
            }
            let res_id = tables.next_reservation_id;
            tables.next_reservation_id = res_id.wrapping_add(1).max(1);
            tables
                .pending_reservations
                .insert(key.clone(), (owner_token, res_id));
            res_id
        };

        // Phase 2: Perform slow OS directory open and event creation strictly OUTSIDE `tables` lock.
        for mut entry in to_stop.drain(..) {
            entry.stop();
        }

        let api_path = extended_api_path_u16(path);
        let wide_api = u16_to_wide_nul(&api_path);
        // SAFETY: `wide_api` is NUL-terminated UTF-16; `FILE_FLAG_OPEN_NO_RECALL` keeps
        // cloud placeholders dehydrated.
        let raw_dir = unsafe {
            CreateFileW(
                wide_api.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED | FILE_FLAG_OPEN_NO_RECALL,
                ptr::null_mut(),
            )
        };
        let Some(dir_handle) = RawHandleGuard::from_raw(raw_dir) else {
            // SAFETY: `GetLastError` reads thread-local last error from `CreateFileW`.
            let error = unsafe { GetLastError() };
            let still_reserved = {
                let mut tables = self.tables.lock();
                if tables.pending_reservations.get(&key) == Some(&(owner_token, reservation_id)) {
                    tables.pending_reservations.remove(&key);
                    true
                } else {
                    false
                }
            };
            append_watch_diag(
                DiagnosticCode::WatchFailed,
                path,
                "watch-open-failed",
                error,
            );
            if still_reserved {
                append_watch_diag(
                    DiagnosticCode::WatchTerminalRefresh,
                    path,
                    "watch-open-final-refresh",
                    error,
                );
                if invoke_callback_on_setup_failure {
                    let rescan = DirectoryChangeEvent {
                        directory_path: path.to_vec(),
                        overflow_or_rescan: true,
                        ..DirectoryChangeEvent::default()
                    };
                    on_changed(&rescan);
                }
            }
            return false;
        };

        let stop_event = match EventGuard::new_manual_reset(false) {
            Ok(ev) => Arc::new(ev),
            Err(error) => {
                let still_reserved = {
                    let mut tables = self.tables.lock();
                    if tables.pending_reservations.get(&key) == Some(&(owner_token, reservation_id))
                    {
                        tables.pending_reservations.remove(&key);
                        true
                    } else {
                        false
                    }
                };
                append_watch_diag(
                    DiagnosticCode::WatchEventCreateFailed,
                    path,
                    "watch-stop-event-create-failed",
                    error,
                );
                if still_reserved {
                    append_watch_diag(
                        DiagnosticCode::WatchTerminalRefresh,
                        path,
                        "watch-stop-event-final-refresh",
                        error,
                    );
                    if invoke_callback_on_setup_failure {
                        let rescan = DirectoryChangeEvent {
                            directory_path: path.to_vec(),
                            overflow_or_rescan: true,
                            ..DirectoryChangeEvent::default()
                        };
                        on_changed(&rescan);
                    }
                }
                return false;
            }
        };

        // Optional deterministic test hook after slow open and before reservation commit (ZERO locks held).
        let commit_hook = self.before_commit_hook.lock().clone();
        if let Some(hook) = commit_hook {
            hook(path, owner_token);
        }

        // Phase 3: Revalidate reservation under brief `tables` lock before installing or transferring.
        let mut evicted_notification: Option<(Vec<u16>, u64, WatchEvictionCallback)> = None;
        let mut startup_state: Option<Arc<WatchStartupState>> = None;
        let mut watch_installed = false;

        {
            let mut tables = self.tables.lock();
            if tables.pending_reservations.get(&key) != Some(&(owner_token, reservation_id)) {
                // Reservation was invalidated by a newer registration, subtree release, or unwatch_all.
                return false;
            }
            tables.pending_reservations.remove(&key);

            if let Some(existing) = tables.watches.get(&key)
                && !existing.finished.load(Ordering::Acquire)
            {
                let mut slot = existing.owner_slot.lock();
                if owner_token != 0 && slot.0 > owner_token {
                    return false;
                }
                *slot = (owner_token, on_changed);
                drop(slot);
                if let Some(pos) = tables
                    .access_order
                    .iter()
                    .position(|p| windows_path_equal_u16(p, path))
                    && let Some(item) = tables.access_order.remove(pos)
                {
                    tables.access_order.push_back(item);
                }
                return true;
            }
            if let Some(old_dead) = tables.watches.remove(&key) {
                to_stop.push(old_dead);
                tables
                    .access_order
                    .retain(|p| !windows_path_equal_u16(p, path));
            }

            if tables.watches.len() >= K_MAX_WATCHED_ROOTS {
                while let Some(front) = tables.access_order.front() {
                    if tables.watches.contains_key(&PathKey(front.clone())) {
                        break;
                    }
                    tables.access_order.pop_front();
                }
                if let Some(victim_path) = tables.access_order.pop_front()
                    && let Some(victim_entry) = tables.watches.remove(&PathKey(victim_path.clone()))
                {
                    let victim_token = victim_entry.current_token();
                    if let Some(cb) = tables.eviction_callback.clone() {
                        evicted_notification = Some((victim_path.clone(), victim_token, cb));
                    }
                    to_stop.push(victim_entry);
                    append_watch_diag(
                        DiagnosticCode::WatchEvicted,
                        &victim_path,
                        "watch-evicted",
                        ERROR_TOO_MANY_OPEN_FILES,
                    );
                }
            }

            let dir_arc = Arc::new(dir_handle);
            let identity = directory_identity(&dir_arc);
            let stop_requested = Arc::new(AtomicBool::new(false));
            let finished = Arc::new(AtomicBool::new(false));
            let owner_slot = Arc::new(Mutex::new((owner_token, Arc::clone(&on_changed))));
            let startup = Arc::new(WatchStartupState {
                mutex: Mutex::new((false, false)),
                cv: Condvar::new(),
            });

            let dir_for_thread = Arc::clone(&dir_arc);
            let stop_ev_for_thread = Arc::clone(&stop_event);
            let path_for_thread = path.to_vec();
            let owner_slot_for_thread = Arc::clone(&owner_slot);
            let stop_req_for_thread = Arc::clone(&stop_requested);
            let fin_for_thread = Arc::clone(&finished);
            let startup_for_thread = Arc::clone(&startup);

            if let Ok(thread) = thread::Builder::new()
                .name("ff-dir-watch".to_owned())
                .spawn(move || {
                    watch_loop(
                        &dir_for_thread,
                        &stop_ev_for_thread,
                        &path_for_thread,
                        &owner_slot_for_thread,
                        &stop_req_for_thread,
                        &fin_for_thread,
                        &startup_for_thread,
                    );
                })
            {
                tables.watches.insert(
                    key,
                    WatchEntry {
                        identity,
                        directory_handle: dir_arc,
                        stop_event,
                        stop_requested,
                        finished,
                        owner_slot,
                        thread: Some(thread),
                    },
                );
                tables.access_order.push_back(path.to_vec());
                startup_state = Some(startup);
                watch_installed = true;
            }
        }

        // Phase 4: Blocking teardown, eviction callbacks, and startup wait strictly OUTSIDE `tables` lock.
        for mut entry in to_stop {
            entry.stop();
        }
        if let Some((victim_path, victim_token, cb)) = evicted_notification {
            cb(&victim_path, victim_token);
        }

        if let Some(startup) = startup_state {
            let mut guard = startup.mutex.lock();
            if !guard.0 {
                let _ = startup.cv.wait_for(&mut guard, Duration::from_secs(1));
            }
            watch_installed = watch_installed && guard.0 && guard.1;
            if !watch_installed {
                drop(guard);
                let _ = self.unwatch_if_token(path, owner_token);
            }
        } else if invoke_callback_on_setup_failure {
            let rescan = DirectoryChangeEvent {
                directory_path: path.to_vec(),
                overflow_or_rescan: true,
                ..DirectoryChangeEvent::default()
            };
            on_changed(&rescan);
        }
        watch_installed
    }

    pub fn unwatch_if_token(&self, path: &[u16], expected_token: u64) -> bool {
        let Some(mut entry) = self.take_if_token(path, expected_token) else {
            return false;
        };
        entry.stop();
        true
    }

    /// Like [`Self::unwatch_if_token`], but leaves the watch thread to end by itself. For callers
    /// that the callback of that watch may be waiting for.
    pub fn retire_if_token(&self, path: &[u16], expected_token: u64) -> bool {
        let Some(entry) = self.take_if_token(path, expected_token) else {
            return false;
        };
        entry.signal_stop();
        true
    }

    fn take_if_token(&self, path: &[u16], expected_token: u64) -> Option<WatchEntry> {
        {
            let mut tables = self.tables.lock();
            let key = PathKey(path.to_vec());
            if tables
                .pending_reservations
                .get(&key)
                .is_some_and(|&(tok, _)| tok == expected_token)
            {
                tables.pending_reservations.remove(&key);
            }
            let matches = tables
                .watches
                .get(&key)
                .is_some_and(|e| e.current_token() == expected_token);
            if matches {
                let entry = tables.watches.remove(&key);
                if entry.is_some() {
                    tables
                        .access_order
                        .retain(|p| !windows_path_equal_u16(p, path));
                }
                entry
            } else {
                None
            }
        }
    }

    pub fn unwatch(&self, path: &[u16]) {
        let removed = {
            let mut tables = self.tables.lock();
            let key = PathKey(path.to_vec());
            tables.pending_reservations.remove(&key);
            let entry = tables.watches.remove(&key);
            if entry.is_some() {
                tables
                    .access_order
                    .retain(|p| !windows_path_equal_u16(p, path));
            }
            entry
        };
        if let Some(mut entry) = removed {
            entry.stop();
        }
    }

    /// Removes only watches and pending reservations within `root_path` whose owner token
    /// is at most `max_token`, preserving any newer post-release registration (Z3).
    pub fn unwatch_subtree_if_token_le(&self, root_path: &[u16], max_token: u64) -> usize {
        if root_path.is_empty() {
            return 0;
        }
        let to_stop = {
            let mut tables = self.tables.lock();
            tables.pending_reservations.retain(|k, &mut (tok, _)| {
                !(is_same_or_descendant_windows_path_u16(&k.0, root_path) && tok <= max_token)
            });
            let matching_keys: Vec<PathKey> = tables
                .watches
                .iter()
                .filter(|(k, entry)| {
                    is_same_or_descendant_windows_path_u16(&k.0, root_path)
                        && entry.current_token() <= max_token
                })
                .map(|(k, _)| k.clone())
                .collect();
            let mut entries = Vec::with_capacity(matching_keys.len());
            for key in &matching_keys {
                if let Some(entry) = tables.watches.remove(key) {
                    entries.push(entry);
                }
            }
            if !matching_keys.is_empty() {
                tables.access_order.retain(|p| {
                    !matching_keys
                        .iter()
                        .any(|k| windows_path_equal_u16(p, &k.0))
                });
            }
            entries
        };
        let count = to_stop.len();
        for mut entry in to_stop {
            entry.stop();
        }
        count
    }

    pub fn unwatch_subtree(&self, root_path: &[u16]) -> usize {
        if root_path.is_empty() {
            return 0;
        }
        let to_stop = {
            let mut tables = self.tables.lock();
            tables
                .pending_reservations
                .retain(|k, _| !is_same_or_descendant_windows_path_u16(&k.0, root_path));
            let matching_keys: Vec<PathKey> = tables
                .watches
                .keys()
                .filter(|k| is_same_or_descendant_windows_path_u16(&k.0, root_path))
                .cloned()
                .collect();
            let mut entries = Vec::with_capacity(matching_keys.len());
            for key in matching_keys {
                if let Some(entry) = tables.watches.remove(&key) {
                    entries.push(entry);
                }
            }
            tables
                .access_order
                .retain(|p| !is_same_or_descendant_windows_path_u16(p, root_path));
            entries
        };
        let count = to_stop.len();
        for mut entry in to_stop {
            entry.stop();
        }
        count
    }

    pub fn unwatch_all(&self) {
        let to_stop = {
            let mut tables = self.tables.lock();
            tables.access_order.clear();
            tables.pending_reservations.clear();
            let watches = std::mem::take(&mut tables.watches);
            watches.into_values().collect::<Vec<_>>()
        };
        for mut entry in to_stop {
            entry.stop();
        }
    }
}

fn watch_loop(
    directory_handle: &RawHandleGuard,
    stop_event: &EventGuard,
    path: &[u16],
    owner_slot: &Mutex<(u64, EventCallback)>,
    stop_requested: &AtomicBool,
    finished: &AtomicBool,
    startup_state: &WatchStartupState,
) {
    let invoke_current_callback = |ev: &DirectoryChangeEvent| {
        let cb = Arc::clone(&owner_slot.lock().1);
        cb(ev);
    };
    let mut startup_signaled = false;
    let mut signal_startup = |ready: bool| {
        if startup_signaled {
            return;
        }
        startup_signaled = true;
        {
            let mut g = startup_state.mutex.lock();
            *g = (true, ready);
        }
        startup_state.cv.notify_all();
    };

    let io_event = match EventGuard::new_manual_reset(false) {
        Ok(ev) => ev,
        Err(error) => {
            signal_startup(false);
            append_watch_diag(
                DiagnosticCode::WatchEventCreateFailed,
                path,
                "watch-event-create-failed",
                error,
            );
            if !stop_requested.load(Ordering::Acquire) {
                append_watch_diag(
                    DiagnosticCode::WatchTerminalRefresh,
                    path,
                    "watch-event-final-refresh",
                    error,
                );
                let rescan = DirectoryChangeEvent {
                    directory_path: path.to_vec(),
                    overflow_or_rescan: true,
                    ..DirectoryChangeEvent::default()
                };
                invoke_current_callback(&rescan);
            }
            finished.store(true, Ordering::Release);
            return;
        }
    };

    let mut buffer = Box::new(WatchBuffer {
        bytes: [0u8; K_WATCH_BUFFER_BYTES],
    });
    // SAFETY: `OVERLAPPED` is a plain C POD struct initialized to zero.
    let mut overlapped: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
    overlapped.hEvent = io_event.as_raw();

    let read_dir_ex = resolve_read_directory_changes_ex_w();
    let mut use_extended_info = read_dir_ex.is_some();
    let mut consecutive_overflows = 0i32;

    let mut last_dispatch_at: Option<Instant> = None;
    let mut pending_notify = false;
    let mut pending_event: Option<DirectoryChangeEvent> = None;

    let dispatch_notification =
        |single_event: Option<DirectoryChangeEvent>, last_dispatch: &mut Option<Instant>| {
            if stop_requested.load(Ordering::Acquire) {
                return;
            }
            if let Some(ev) = single_event {
                invoke_current_callback(&ev);
            } else {
                let rescan = DirectoryChangeEvent {
                    directory_path: path.to_vec(),
                    overflow_or_rescan: true,
                    ..DirectoryChangeEvent::default()
                };
                invoke_current_callback(&rescan);
            }
            *last_dispatch = Some(Instant::now());
        };

    let queue_or_dispatch = |single_event: Option<DirectoryChangeEvent>,
                             allow_coalesce: bool,
                             pending_notify: &mut bool,
                             pending_event: &mut Option<DirectoryChangeEvent>,
                             last_dispatch: &mut Option<Instant>| {
        if !allow_coalesce {
            *pending_notify = false;
            *pending_event = None;
            dispatch_notification(single_event, last_dispatch);
            return;
        }
        let now = Instant::now();
        let outside_window = match *last_dispatch {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= K_WATCH_COALESCE_WINDOW,
        };
        if !*pending_notify && outside_window {
            dispatch_notification(single_event, last_dispatch);
            return;
        }
        if !*pending_notify {
            *pending_notify = true;
            *pending_event = single_event;
        } else if let (Some(existing), Some(incoming)) = (pending_event.as_ref(), single_event)
            && !existing.overflow_or_rescan
            && !incoming.overflow_or_rescan
            && (incoming.action == FILE_ACTION_ADDED || incoming.action == FILE_ACTION_MODIFIED)
            && windows_path_equal_u16(&existing.relative_file_name, &incoming.relative_file_name)
        {
            *pending_event = Some(incoming);
        } else {
            *pending_event = None;
        }
    };

    let mut irp_pending = false;
    let mut armed_with_extended = use_extended_info;

    while !stop_requested.load(Ordering::Acquire) {
        let mut bytes_returned: u32 = 0;
        let mut error: u32 = ERROR_SUCCESS;

        if !irp_pending {
            let _ = io_event.reset();
            // SAFETY: `OVERLAPPED` is a plain C POD struct initialized to zero.
            *overlapped = unsafe { std::mem::zeroed() };
            overlapped.hEvent = io_event.as_raw();
            armed_with_extended = use_extended_info;

            let started = if let (true, Some(ex_fn)) = (use_extended_info, read_dir_ex) {
                // SAFETY: `directory_handle`, `buffer`, and `overlapped` remain valid until IRP completes.
                let ok = unsafe {
                    ex_fn(
                        directory_handle.as_raw(),
                        buffer.bytes.as_mut_ptr().cast(),
                        K_WATCH_BUFFER_BYTES as u32,
                        0,
                        K_NOTIFY_FILTER,
                        &raw mut bytes_returned,
                        &raw mut *overlapped,
                        ptr::null(),
                        ReadDirectoryNotifyExtendedInformation,
                    )
                };
                if ok == 0 {
                    // SAFETY: `GetLastError` reads thread-local last error.
                    error = unsafe { GetLastError() };
                    if is_unsupported_extended_watch_error(error) {
                        use_extended_info = false;
                        armed_with_extended = false;
                        let _ = io_event.reset();
                        // SAFETY: Re-zero `OVERLAPPED` for fallback `ReadDirectoryChangesW`.
                        *overlapped = unsafe { std::mem::zeroed() };
                        overlapped.hEvent = io_event.as_raw();
                        bytes_returned = 0;
                        error = ERROR_SUCCESS;
                        // SAFETY: `directory_handle`, `buffer`, and `overlapped` remain valid.
                        let ok_basic = unsafe {
                            ReadDirectoryChangesW(
                                directory_handle.as_raw(),
                                buffer.bytes.as_mut_ptr().cast(),
                                K_WATCH_BUFFER_BYTES as u32,
                                0,
                                K_NOTIFY_FILTER,
                                &raw mut bytes_returned,
                                &raw mut *overlapped,
                                None,
                            )
                        };
                        if ok_basic == 0 {
                            // SAFETY: `GetLastError` reads thread-local last error.
                            error = unsafe { GetLastError() };
                        }
                        ok_basic != 0
                    } else {
                        false
                    }
                } else {
                    true
                }
            } else {
                // SAFETY: `directory_handle`, `buffer`, and `overlapped` remain valid.
                let ok_basic = unsafe {
                    ReadDirectoryChangesW(
                        directory_handle.as_raw(),
                        buffer.bytes.as_mut_ptr().cast(),
                        K_WATCH_BUFFER_BYTES as u32,
                        0,
                        K_NOTIFY_FILTER,
                        &raw mut bytes_returned,
                        &raw mut *overlapped,
                        None,
                    )
                };
                if ok_basic == 0 {
                    // SAFETY: `GetLastError` reads thread-local last error.
                    error = unsafe { GetLastError() };
                }
                ok_basic != 0
            };

            signal_startup(started || error == ERROR_IO_PENDING);
            if started || error == ERROR_IO_PENDING {
                irp_pending = true;
            }
        }

        if irp_pending {
            let mut wait_timeout_ms = INFINITE;
            if pending_notify && let Some(last_at) = last_dispatch_at {
                let target = last_at + K_WATCH_COALESCE_WINDOW;
                let now = Instant::now();
                if now >= target {
                    let ev = pending_event.take();
                    pending_notify = false;
                    dispatch_notification(ev, &mut last_dispatch_at);
                    continue;
                }
                let rem_ms = target.saturating_duration_since(now).as_millis();
                wait_timeout_ms = (rem_ms.max(1)).min(u128::from(INFINITE - 1)) as u32;
            }

            let handles = [stop_event.as_raw(), io_event.as_raw()];
            // SAFETY: Both event handles remain open and valid during the wait.
            let wait_result =
                unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, wait_timeout_ms) };
            if wait_result == WAIT_OBJECT_0 || stop_requested.load(Ordering::Acquire) {
                // SAFETY: Wait for cancelled IRP to drain before freeing `overlapped` & `buffer`.
                unsafe {
                    if CancelIoEx(directory_handle.as_raw(), &raw const *overlapped) != 0
                        || GetLastError() != ERROR_NOT_FOUND
                    {
                        let mut unused: u32 = 0;
                        let _ = GetOverlappedResult(
                            directory_handle.as_raw(),
                            &raw const *overlapped,
                            &raw mut unused,
                            1,
                        );
                    }
                }
                irp_pending = false;
                break;
            }
            if wait_result == WAIT_TIMEOUT {
                if pending_notify {
                    let ev = pending_event.take();
                    pending_notify = false;
                    dispatch_notification(ev, &mut last_dispatch_at);
                }
                continue;
            }
            irp_pending = false;
            if wait_result != WAIT_OBJECT_0 + 1 {
                // SAFETY: `GetLastError` reads thread-local last error.
                error = unsafe { GetLastError() };
            } else {
                // SAFETY: `io_event` is signaled, so `GetOverlappedResult` retrieves status.
                let gor_ok = unsafe {
                    GetOverlappedResult(
                        directory_handle.as_raw(),
                        &raw const *overlapped,
                        &raw mut bytes_returned,
                        0,
                    )
                };
                if gor_ok == 0 {
                    // SAFETY: `GetLastError` reads thread-local last error.
                    error = unsafe { GetLastError() };
                } else {
                    error = ERROR_SUCCESS;
                }
            }
        }

        if !stop_requested.load(Ordering::Acquire)
            && armed_with_extended
            && is_unsupported_extended_watch_error(error)
        {
            use_extended_info = false;
            continue;
        }

        if stop_requested.load(Ordering::Acquire) || error == ERROR_OPERATION_ABORTED {
            break;
        }

        if error == ERROR_SUCCESS && bytes_returned != 0 {
            consecutive_overflows = 0;
            let data = &buffer.bytes[..bytes_returned as usize];
            let parsed = if armed_with_extended {
                parse_extended_notifications(data, path)
            } else {
                parse_basic_notifications(data, path)
            };
            match parsed {
                Some(mut events) if !events.is_empty() => {
                    if events.len() == 1 {
                        queue_or_dispatch(
                            Some(events.swap_remove(0)),
                            true,
                            &mut pending_notify,
                            &mut pending_event,
                            &mut last_dispatch_at,
                        );
                    } else {
                        let first_name = events[0].relative_file_name.clone();
                        let single_file = !first_name.is_empty()
                            && events.iter().all(|ev| {
                                !ev.overflow_or_rescan
                                    && (ev.action == FILE_ACTION_ADDED
                                        || ev.action == FILE_ACTION_MODIFIED)
                                    && windows_path_equal_u16(&ev.relative_file_name, &first_name)
                            });
                        if single_file {
                            queue_or_dispatch(
                                events.pop(),
                                true,
                                &mut pending_notify,
                                &mut pending_event,
                                &mut last_dispatch_at,
                            );
                        } else {
                            queue_or_dispatch(
                                None,
                                true,
                                &mut pending_notify,
                                &mut pending_event,
                                &mut last_dispatch_at,
                            );
                        }
                    }
                }
                _ => {
                    queue_or_dispatch(
                        None,
                        true,
                        &mut pending_notify,
                        &mut pending_event,
                        &mut last_dispatch_at,
                    );
                }
            }
            continue;
        }

        if error == ERROR_SUCCESS && bytes_returned == 0 {
            error = ERROR_NOTIFY_ENUM_DIR;
        }
        if error == ERROR_NOTIFY_ENUM_DIR {
            consecutive_overflows = consecutive_overflows.saturating_add(1);
            append_watch_diag(
                DiagnosticCode::WatchBufferOverflow,
                path,
                "watch-buffer-overflow",
                error,
            );
            queue_or_dispatch(
                None,
                false,
                &mut pending_notify,
                &mut pending_event,
                &mut last_dispatch_at,
            );
            if stop_requested.load(Ordering::Acquire) {
                break;
            }
            if consecutive_overflows >= K_MAX_CONSECUTIVE_WATCH_OVERFLOWS {
                if consecutive_overflows == K_MAX_CONSECUTIVE_WATCH_OVERFLOWS {
                    append_watch_diag(DiagnosticCode::WatchGaveUp, path, "watch-slowed", error);
                }
                // Changes during the pause are still noted by the system and reported after it.
                // SAFETY: `stop_event` remains open during the wait.
                unsafe {
                    WaitForSingleObject(
                        stop_event.as_raw(),
                        K_WATCH_OVERFLOW_PAUSE.as_millis() as u32,
                    );
                }
            }
            continue;
        }

        append_watch_diag(DiagnosticCode::WatchFailed, path, "watch-failed", error);
        append_watch_diag(
            DiagnosticCode::WatchTerminalRefresh,
            path,
            "watch-terminal-refresh",
            error,
        );
        queue_or_dispatch(
            None,
            false,
            &mut pending_notify,
            &mut pending_event,
            &mut last_dispatch_at,
        );
        break;
    }

    if irp_pending {
        // SAFETY: Drain cancelled IRP before `overlapped` and `buffer` drop.
        unsafe {
            if CancelIoEx(directory_handle.as_raw(), &raw const *overlapped) != 0
                || GetLastError() != ERROR_NOT_FOUND
            {
                let mut unused: u32 = 0;
                let _ = GetOverlappedResult(
                    directory_handle.as_raw(),
                    &raw const *overlapped,
                    &raw mut unused,
                    1,
                );
            }
        }
    }
    finished.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn watch_detects_file_creation_and_unwatches_subtree() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root =
            std::env::temp_dir().join(format!("ff_dir_watch_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root_u16: Vec<u16> = root.to_string_lossy().encode_utf16().collect();

        let watcher = DirectoryWatcher::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_cb = Arc::clone(&hits);
        assert!(watcher.watch(
            &root_u16,
            Arc::new(move |_| {
                hits_cb.fetch_add(1, Ordering::Release);
            }),
            false,
        ));

        std::fs::write(root.join("created.txt"), b"x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while hits.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(hits.load(Ordering::Acquire) >= 1);
        assert_eq!(watcher.unwatch_subtree(&root_u16), 1);
        watcher.unwatch_all();

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Z3: Stale owner token MUST NOT overwrite a newer owner token or remove it via
    /// `unwatch_if_token`, and slow open runs outside the shared watch table lock.
    #[test]
    fn z3_conditional_owner_transfer_and_reservation_outside_table_lock() {
        use std::sync::atomic::AtomicUsize;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("ff_z3_watch_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root_u16: Vec<u16> = root.to_string_lossy().encode_utf16().collect();

        let watcher = Arc::new(DirectoryWatcher::new());
        let hits_newer = Arc::new(AtomicUsize::new(0));
        let hits_stale = Arc::new(AtomicUsize::new(0));

        // 1) Install newer token 2, then arrive late with stale token 1.
        let hn = Arc::clone(&hits_newer);
        assert!(watcher.watch_with_token(
            &root_u16,
            2,
            Arc::new(move |_| {
                hn.fetch_add(1, Ordering::AcqRel);
            }),
            false,
        ));
        let hs = Arc::clone(&hits_stale);
        let stale_ok = watcher.watch_with_token(
            &root_u16,
            1,
            Arc::new(move |_| {
                hs.fetch_add(1, Ordering::AcqRel);
            }),
            false,
        );
        assert!(
            !stale_ok,
            "Z3 violation: stale token 1 must not overwrite newer token 2"
        );
        assert!(
            !watcher.unwatch_if_token(&root_u16, 1),
            "Z3 violation: stale token 1 removed newer token 2's watch!"
        );
        assert!(watcher.is_watching(&root_u16));

        std::fs::write(root.join("after_stale.txt"), b"ok").unwrap();
        let dl = Instant::now() + Duration::from_secs(3);
        while hits_newer.load(Ordering::Acquire) == 0 && Instant::now() < dl {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            hits_newer.load(Ordering::Acquire) >= 1,
            "newer owner 2 did not receive subsequent change notification"
        );
        assert_eq!(hits_stale.load(Ordering::Acquire), 0);

        watcher.unwatch_all();

        // 2) Slow open runs outside `tables` lock: pause token 1 after CreateFileW (BeforeCommit),
        //    commit token 2 concurrently on the same path, then release token 1 -> token 2 wins!
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        struct Unblock(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for Unblock {
            fn drop(&mut self) {
                *self.0.0.lock() = true;
                self.0.1.notify_all();
            }
        }
        let _unblock = Unblock(Arc::clone(&release));
        {
            let ent = Arc::clone(&entered);
            let rel = Arc::clone(&release);
            watcher.set_before_commit_hook_for_testing(Some(Arc::new(move |_p, tok| {
                if tok == 10 {
                    *ent.0.lock() = true;
                    ent.1.notify_all();
                    let mut g = rel.0.lock();
                    while !*g {
                        rel.1.wait(&mut g);
                    }
                }
            })));
        }

        let w_t1 = Arc::clone(&watcher);
        let p_t1 = root_u16.clone();
        let hits_t1 = Arc::new(AtomicUsize::new(0));
        let h1 = Arc::clone(&hits_t1);
        let t1 = thread::spawn(move || {
            w_t1.watch_with_token(
                &p_t1,
                10,
                Arc::new(move |_| {
                    h1.fetch_add(1, Ordering::AcqRel);
                }),
                false,
            )
        });
        {
            let dl = Instant::now() + Duration::from_secs(3);
            let mut g = entered.0.lock();
            while !*g {
                assert!(!entered.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Token 20 commits WITHOUT blocking on token 10's paused open!
        let hits_t2 = Arc::new(AtomicUsize::new(0));
        let h2 = Arc::clone(&hits_t2);
        assert!(watcher.watch_with_token(
            &root_u16,
            20,
            Arc::new(move |_| {
                h2.fetch_add(1, Ordering::AcqRel);
            }),
            false,
        ));
        {
            *release.0.lock() = true;
            release.1.notify_all();
        }
        assert!(!t1.join().expect("t1"), "stale token 10 must abort commit");
        assert_eq!(watcher.unwatch_subtree_if_token_le(&root_u16, 10), 0);
        assert!(watcher.is_watching(&root_u16));

        std::fs::write(root.join("after_commit_race.txt"), b"ok").unwrap();
        let dl = Instant::now() + Duration::from_secs(3);
        while hits_t2.load(Ordering::Acquire) == 0 && Instant::now() < dl {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(hits_t2.load(Ordering::Acquire) >= 1);
        assert_eq!(hits_t1.load(Ordering::Acquire), 0);

        watcher.unwatch_all();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn wide(path: &std::path::Path) -> Vec<u16> {
        path.to_string_lossy().encode_utf16().collect()
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn e10_folder_that_changes_very_fast_is_still_watched_afterwards() {
        const K_BUSY_CALLS: usize = 9;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let calls = Arc::new(AtomicUsize::new(0));
        let watcher = DirectoryWatcher::new();
        let (seen, busy) = (Arc::clone(&calls), root.clone());
        assert!(watcher.watch(
            &wide(&root),
            Arc::new(move |_| {
                // More changes than the buffer holds while the last ones are being handled.
                if seen.load(Ordering::Acquire) < K_BUSY_CALLS {
                    for i in 0..200 {
                        let name = format!("{i:0>120}");
                        std::fs::write(busy.join(&name), b"x").unwrap();
                        std::fs::remove_file(busy.join(&name)).unwrap();
                    }
                }
                seen.fetch_add(1, Ordering::AcqRel);
            }),
            false,
        ));
        std::fs::write(root.join("start"), b"x").unwrap();
        wait_for("the busy phase ends", || {
            calls.load(Ordering::Acquire) > K_BUSY_CALLS || !watcher.is_watching(&wide(&root))
        });
        assert!(watcher.is_watching(&wide(&root)));
        thread::sleep(K_WATCH_COALESCE_WINDOW * 4);
        let before = calls.load(Ordering::Acquire);
        std::fs::write(root.join("later"), b"x").unwrap();
        wait_for("a later change is reported", || {
            calls.load(Ordering::Acquire) > before
        });
    }

    #[test]
    fn e7_folder_put_in_the_place_of_a_renamed_one_is_watched() {
        let dir = tempfile::tempdir().unwrap();
        let shown = dir.path().join("shown");
        std::fs::create_dir(&shown).unwrap();
        let path = wide(&shown);
        let watcher = DirectoryWatcher::new();
        assert!(watcher.watch_with_token(&path, 5, Arc::new(|_| {}), false));
        assert!(watcher.is_watching_current_directory(&path));
        std::fs::rename(&shown, dir.path().join("moved")).unwrap();
        std::fs::create_dir(&shown).unwrap();
        assert!(!watcher.is_watching_current_directory(&path));

        // An older owner still cannot take over.
        assert!(!watcher.watch_with_token(&path, 4, Arc::new(|_| {}), false));
        let hits = Arc::new(AtomicUsize::new(0));
        let hit = Arc::clone(&hits);
        assert!(watcher.watch_with_token(
            &path,
            6,
            Arc::new(move |_| {
                hit.fetch_add(1, Ordering::AcqRel);
            }),
            false,
        ));
        std::fs::write(shown.join("new"), b"x").unwrap();
        wait_for("the new folder reports its change", || {
            hits.load(Ordering::Acquire) > 0
        });
        assert_eq!(watcher.active_watch_count(), 1);
    }
}
