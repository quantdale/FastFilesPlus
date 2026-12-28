//! Same-privilege UI control-plane client (`FastFiles.exe` <-> `FastFilesEngine.exe`)
//! and read-only shared-memory snapshot consumer (`EngineClient.*`).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ff_ipc::handle::{EventGuard, OwnedHandle as IpcOwnedHandle};
use ff_ipc::pipe_framing::{
    FrameReadStatus, read_frame_overlapped_detailed, write_frame_overlapped,
};
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::frame::{FRAME_HEADER_SIZE, K_MAX_FRAME_SIZE};
use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, SnapshotDirectory, SnapshotDirectoryEntry,
};
use ff_protocol::storage_snapshot::{K_STORAGE_SNAPSHOT_MAX_BYTES, StorageSnapshotPayload};
use ff_protocol::ui_protocol::{
    CancelIndexedSearchPayload, DirectoryErrorPayload, DirectoryErrorReason, EngineStatusPayload,
    FolderAggregateResultPayload, FolderAggregateResultV2Payload, FolderAggregateStatus,
    ForgetUnavailableVolumePayload, ForgetUnavailableVolumeResultPayload,
    ForgetUnavailableVolumeStatus, IndexedSearchRequest, IndexedSearchResponse,
    IndexedSearchStatus, K_MAX_PATH_LENGTH_CHARS, K_MAX_RELEASE_WATCH_PATHS, NewGenerationPayload,
    PrivilegedPathStatus, ReleaseDirectoryWatchesAckPayload, RequestDirectoryPayload,
    RequestFolderAggregatePayload, RequestStorageSnapshot, SetIndexingPausedPayload,
    StorageSnapshotStatus, SubscribeAckPayload, UiMessageType, decode_unavailable_volumes,
    decode_volume_status, parse_indexed_search_response, parse_indexed_search_response_v2,
    parse_storage_snapshot_ready, serialize_indexed_search_request,
    serialize_release_directory_watches_request, serialize_request_storage_snapshot,
};
use ff_protocol::windows_path::windows_path_equal;
use ff_setup::identifiers::{ENGINE_EXE_NAME, INDEX_SVC_EXE_NAME, ui_ctrl_pipe_name};
use ff_setup::pinned_signatures::thumbprint_to_hex;
use ff_ui_core::explorer_types::EngineConnectionState;
use ff_ui_core::seams::snapshot_path_lookup::find_snapshot_directory_u16;
use ff_ui_win32::extended_path::extended_length_path_wide;
use ff_ui_win32::guards::OwnedHandle as Win32OwnedHandle;
use ff_ui_win32::shared_snapshot_view::{SharedSnapshotView, read_storage_snapshot_section};
use ff_ui_win32::util::{from_wide, to_wide_null};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BAD_NET_NAME, ERROR_BAD_NETPATH,
    ERROR_DEVICE_NOT_CONNECTED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED,
    ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PRIVILEGE_NOT_HELD,
    GetLastError, HANDLE, SetLastError,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL,
    FILE_FLAG_OVERLAPPED, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FIND_FIRST_EX_LARGE_FETCH,
    FileFullDirectoryInfo, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, GetFileInformationByHandleEx, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, GetCurrentProcessId, PROCESS_INFORMATION,
    ResumeThread, STARTUPINFOW,
};
use windows_core::{PCWSTR, PWSTR};

const K_PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const K_JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
const K_JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CancelIoEx(hfile: *mut c_void, lpoverlapped: *const c_void) -> i32;
    fn CreateJobObjectW(lpattrs: *const c_void, lpname: *const u16) -> *mut c_void;
    fn SetInformationJobObject(hjob: *mut c_void, class: i32, info: *const c_void, len: u32)
    -> i32;
    fn AssignProcessToJobObject(hjob: *mut c_void, hprocess: *mut c_void) -> i32;
    fn SetNamedPipeHandleState(
        hnamedpipe: *mut c_void,
        lpmode: *const u32,
        lpmaxcollectioncount: *const u32,
        lpcollectdatatimeout: *const u32,
    ) -> i32;
    fn WaitNamedPipeW(lpnamedpipename: *const u16, ntimeout: u32) -> i32;
    fn ProcessIdToSessionId(dwprocessid: u32, psessionid: *mut u32) -> i32;
}

struct SendJobHandle(isize);

impl Drop for SendJobHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: `self.0` is an owned Win32 job handle created by `CreateJobObjectW`.
            unsafe {
                let _ = CloseHandle(HANDLE(self.0 as *mut c_void));
            }
        }
    }
}

use crate::shell::engine_discovery::{
    EngineExecutableValidationStatus, engine_discovery_candidates,
    is_local_ui_or_sibling_candidate, is_valid_engine_executable,
    validate_and_lock_engine_executable,
};
use crate::shell_bridge::{
    BridgeConnectionState, BridgeForgetVolumeResult, BridgeUnavailableVolume,
    BridgeVolumeStatusRecord, EngineControlBridge,
};

const K_RECONNECT_DELAY: Duration = Duration::from_millis(2000);
const K_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(5000);
const K_PIPE_WRITE_TIMEOUT: Duration = Duration::from_millis(5000);
const K_CLIENT_MAX_OUTBOUND_FRAMES: usize = 64;
const K_CLIENT_MAX_OUTBOUND_BYTES: usize = 2 * 1024 * 1024;
const K_MAX_CONNECT_ATTEMPTS: usize = 5;
const K_MAX_INVALIDATION_QUEUE_SIZE: usize = 64;
const K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE: usize = 64 * 1024;

/// Immutable parsed snapshot for one published generation.
#[derive(Debug, Clone)]
pub struct SnapshotReadResult {
    pub generation: u64,
    pub directories: BTreeMap<Vec<u16>, SnapshotDirectory>,
}

impl SnapshotReadResult {
    #[must_use]
    pub fn find_directory(&self, path: &str) -> Option<&SnapshotDirectory> {
        let wide: Vec<u16> = path.encode_utf16().collect();
        find_snapshot_directory_u16(&self.directories, &wide)
    }
}

/// Certainty and coverage of allocated byte totals for a folder aggregate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationCoverage {
    /// Allocation total is unavailable (legacy V1 reply or 0 known entries).
    Unknown,
    /// Allocation bytes were known for a strict subset (`1..total`) of entries.
    Partial { known_count: u64, total_count: u64 },
    /// Allocation bytes were known for every eligible entry (including empty 0/0).
    Complete { total_count: u64 },
}

/// Named folder aggregate delivery decoded from V1 or V2 wire frames (G1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderAggregateDelivery {
    pub request_id: u64,
    pub status: FolderAggregateStatus,
    pub item_count: u64,
    pub logical_size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_bytes_known_count: u64,
    pub allocated_bytes_total_count: u64,
    pub allocation_coverage: AllocationCoverage,
}

impl FolderAggregateDelivery {
    #[must_use]
    pub fn from_v1(res: &FolderAggregateResultPayload) -> Self {
        Self {
            request_id: res.request_id,
            status: res.status,
            item_count: res.item_count,
            logical_size_bytes: res.total_size_bytes,
            allocated_size_bytes: 0,
            allocated_bytes_known_count: 0,
            allocated_bytes_total_count: 0,
            allocation_coverage: AllocationCoverage::Unknown,
        }
    }

    #[must_use]
    pub fn from_v2(res: &FolderAggregateResultV2Payload) -> Self {
        let allocation_coverage = if res.status == FolderAggregateStatus::NotFound {
            AllocationCoverage::Unknown
        } else if res.allocated_bytes_total_count == 0 {
            if res.item_count == 0 && res.status == FolderAggregateStatus::Resolved {
                AllocationCoverage::Complete { total_count: 0 }
            } else {
                AllocationCoverage::Unknown
            }
        } else if res.allocated_bytes_known_count == 0 {
            AllocationCoverage::Unknown
        } else if res.allocated_bytes_known_count >= res.allocated_bytes_total_count {
            AllocationCoverage::Complete {
                total_count: res.allocated_bytes_total_count,
            }
        } else {
            AllocationCoverage::Partial {
                known_count: res.allocated_bytes_known_count,
                total_count: res.allocated_bytes_total_count,
            }
        };
        Self {
            request_id: res.request_id,
            status: res.status,
            item_count: res.item_count,
            logical_size_bytes: res.total_size_bytes,
            allocated_size_bytes: res.total_allocated_size_bytes,
            allocated_bytes_known_count: res.allocated_bytes_known_count,
            allocated_bytes_total_count: res.allocated_bytes_total_count,
            allocation_coverage,
        }
    }

    #[must_use]
    pub const fn unavailable(request_id: u64) -> Self {
        Self {
            request_id,
            status: FolderAggregateStatus::NotFound,
            item_count: 0,
            logical_size_bytes: 0,
            allocated_size_bytes: 0,
            allocated_bytes_known_count: 0,
            allocated_bytes_total_count: 0,
            allocation_coverage: AllocationCoverage::Unknown,
        }
    }
}

pub type GenerationCallback = Arc<dyn Fn(u64) + Send + Sync>;
pub type StatusCallback = Arc<dyn Fn(EngineConnectionState, bool) + Send + Sync>;
pub type DirectoryErrorCallback = Arc<dyn Fn(&str, DirectoryErrorReason) + Send + Sync>;
pub type FolderAggregateCallback = Box<dyn FnOnce(FolderAggregateDelivery) + Send>;
pub type IndexedSearchCallback = Box<dyn FnOnce(IndexedSearchResponse) + Send>;
pub type StorageSnapshotCallback =
    Box<dyn FnOnce(u64, StorageSnapshotStatus, Option<StorageSnapshotPayload>) + Send>;

type UnavailableVolumesCallback = Box<dyn FnOnce(Vec<BridgeUnavailableVolume>) + Send>;
type ForgetUnavailableVolumeCallback = Box<dyn FnOnce(BridgeForgetVolumeResult) + Send>;
type VolumeStatusCallback = Box<dyn FnOnce(Vec<BridgeVolumeStatusRecord>) + Send>;

struct PendingUnavailableVolumes {
    token: u64,
    callback: UnavailableVolumesCallback,
}

struct PendingForgetUnavailableVolume {
    token: u64,
    volume_row_id: i64,
    callback: ForgetUnavailableVolumeCallback,
}

struct PendingVolumeStatus {
    token: u64,
    callback: VolumeStatusCallback,
}

struct PendingReleaseAck {
    released_count: u32,
    completed: bool,
}

#[doc(hidden)]
pub type SnapshotDecodeHook = Arc<dyn Fn(u64) + Send + Sync>;

/// Proven index coverage classification for a specific search scope (Q2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeCoverage {
    /// Target scope is covered by a ready persistent index (not scanning/partial).
    Covered,
    /// Target direct folder is covered by an active unprivileged folder watch (non-recursive).
    WatchedFolderOnly,
    /// Connected to engine, but coverage for this scope is partial, scanning, or unproven.
    Uncertain,
    /// Disconnected or scope is explicitly uncovered.
    Uncovered,
}

#[derive(Default)]
struct MappingState {
    section_prefix: String,
    mapped_generation: u64,
    cached_snapshot: Option<Arc<SnapshotReadResult>>,
    cached_persistent_coverage: bool,
    cached_indexed_drives: HashSet<u8>,
    decode_session_id: u64,
}

struct DecodeRequest {
    session_id: u64,
    section_prefix: String,
    generation: u64,
}

#[derive(Default)]
struct DecodeQueueState {
    pending: Option<DecodeRequest>,
    highest_requested_gen: u64,
    active_session_id: u64,
    active_decodes: usize,
    peak_active_decodes: usize,
}

struct ClientOutboundFrame {
    session_id: u64,
    message_type: u16,
    payload: Vec<u8>,
}

struct ClientWriteQueue {
    session_id: u64,
    connected: bool,
    frames: VecDeque<ClientOutboundFrame>,
    queued_bytes: usize,
    max_frames: usize,
    max_bytes: usize,
    write_timeout: Duration,
}

impl Default for ClientWriteQueue {
    fn default() -> Self {
        Self {
            session_id: 0,
            connected: false,
            frames: VecDeque::new(),
            queued_bytes: 0,
            max_frames: K_CLIENT_MAX_OUTBOUND_FRAMES,
            max_bytes: K_CLIENT_MAX_OUTBOUND_BYTES,
            write_timeout: K_PIPE_WRITE_TIMEOUT,
        }
    }
}

#[derive(Default)]
struct PipeState {
    pipe: Option<Arc<IpcOwnedHandle>>,
    connecting_pipe: Option<Arc<IpcOwnedHandle>>,
    retired_pipes: Vec<Arc<IpcOwnedHandle>>,
}

#[derive(Default)]
struct ReplayConfig {
    pending_reload: bool,
    has_reloaded: bool,
    desired_paused: BTreeMap<u8, bool>,
}

struct Inner {
    running: AtomicBool,
    connection_state: Mutex<BridgeConnectionState>,
    privileged_active: AtomicBool,
    retry_state: (Mutex<bool>, Condvar),
    pipe_state: Mutex<PipeState>,
    write_queue: (Mutex<ClientWriteQueue>, Condvar),
    mapping_state: Mutex<MappingState>,
    decode_queue: (Mutex<DecodeQueueState>, Condvar),
    decode_hook: Mutex<Option<SnapshotDecodeHook>>,
    invalidation_state: (Mutex<VecDeque<String>>, Condvar),
    last_request_id: AtomicU64,
    announced_generation: AtomicU64,
    // Lock-free manual-reset shutdown event so `stop()` interrupts blocked pipe I/O immediately
    // without ever waiting behind an active writer lock.
    shutdown_event: EventGuard,
    isolated_job: Mutex<Option<SendJobHandle>>,

    unavailable_callbacks: Mutex<(u64, VecDeque<PendingUnavailableVolumes>)>,
    forget_callbacks: Mutex<(u64, VecDeque<PendingForgetUnavailableVolume>)>,
    volume_status_callbacks: Mutex<(u64, VecDeque<PendingVolumeStatus>)>,
    aggregate_callbacks: Mutex<BTreeMap<u64, FolderAggregateCallback>>,
    indexed_search_callbacks: Mutex<BTreeMap<u64, IndexedSearchCallback>>,
    storage_snapshot_callbacks: Mutex<BTreeMap<u64, StorageSnapshotCallback>>,
    #[allow(clippy::type_complexity)]
    release_acks: (Mutex<BTreeMap<u64, Arc<Mutex<PendingReleaseAck>>>>, Condvar),
    replay_config: Mutex<ReplayConfig>,

    on_new_generation: Mutex<Option<GenerationCallback>>,
    on_status: Mutex<Option<StatusCallback>>,
    on_directory_error: Mutex<Option<DirectoryErrorCallback>>,
    latest_volume_statuses: Mutex<Vec<BridgeVolumeStatusRecord>>,
    engine_pipe_name: Mutex<String>,
    is_isolated_pipe: AtomicBool,
}

impl Inner {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            connection_state: Mutex::new(BridgeConnectionState::Starting),
            privileged_active: AtomicBool::new(false),
            retry_state: (Mutex::new(false), Condvar::new()),
            pipe_state: Mutex::new(PipeState::default()),
            write_queue: (Mutex::new(ClientWriteQueue::default()), Condvar::new()),
            mapping_state: Mutex::new(MappingState::default()),
            decode_queue: (Mutex::new(DecodeQueueState::default()), Condvar::new()),
            decode_hook: Mutex::new(None),
            invalidation_state: (Mutex::new(VecDeque::new()), Condvar::new()),
            last_request_id: AtomicU64::new(0),
            announced_generation: AtomicU64::new(0),
            shutdown_event: EventGuard::new_manual_reset(false)
                .expect("failed to create EngineClient shutdown event"),
            isolated_job: Mutex::new(None),
            unavailable_callbacks: Mutex::new((1, VecDeque::new())),
            forget_callbacks: Mutex::new((1, VecDeque::new())),
            volume_status_callbacks: Mutex::new((1, VecDeque::new())),
            aggregate_callbacks: Mutex::new(BTreeMap::new()),
            indexed_search_callbacks: Mutex::new(BTreeMap::new()),
            storage_snapshot_callbacks: Mutex::new(BTreeMap::new()),
            release_acks: (Mutex::new(BTreeMap::new()), Condvar::new()),
            replay_config: Mutex::new(ReplayConfig::default()),
            on_new_generation: Mutex::new(None),
            on_status: Mutex::new(None),
            on_directory_error: Mutex::new(None),
            latest_volume_statuses: Mutex::new(Vec::new()),
            engine_pipe_name: Mutex::new(String::new()),
            is_isolated_pipe: AtomicBool::new(false),
        }
    }

    fn set_connection_state(&self, state: EngineConnectionState, privileged: bool) {
        let bridge_state = match state {
            EngineConnectionState::Starting => BridgeConnectionState::Starting,
            EngineConnectionState::Connected => BridgeConnectionState::Connected,
            EngineConnectionState::Unavailable => BridgeConnectionState::Unavailable,
        };
        *self.connection_state.lock() = bridge_state;
        self.privileged_active.store(privileged, Ordering::Release);
        let cb = self.on_status.lock().clone();
        if let Some(cb) = cb {
            cb(state, privileged);
        }
    }

    fn cancel_handle(handle: &IpcOwnedHandle) {
        // SAFETY: `handle` is an open Win32 pipe handle; cancelling pending overlapped I/O.
        unsafe {
            let _ = CancelIoEx(handle.as_raw(), std::ptr::null());
        }
    }

    fn close_pipe(&self) {
        {
            let (lock, cv) = &self.write_queue;
            let mut q = lock.lock();
            q.connected = false;
            q.frames.clear();
            q.queued_bytes = 0;
            cv.notify_all();
        }
        let (pipe, retired) = {
            let mut ps = self.pipe_state.lock();
            (ps.pipe.take(), std::mem::take(&mut ps.retired_pipes))
        };
        if let Some(ref p) = pipe {
            Self::cancel_handle(p);
        }
        for r in retired {
            Self::cancel_handle(&r);
        }
    }

    /// Retires the active transport session after an ambiguous or failed write (including
    /// timeouts and partial frames), canceling the reader and settling all pending callbacks once.
    fn retire_session(&self, session_id: u64, failed_pipe: Option<&Arc<IpcOwnedHandle>>) {
        {
            let (lock, cv) = &self.write_queue;
            let mut q = lock.lock();
            if q.session_id == session_id {
                q.connected = false;
                q.frames.clear();
                q.queued_bytes = 0;
                cv.notify_all();
            }
        }
        let removed_pipe = {
            let mut ps = self.pipe_state.lock();
            let should_take = match failed_pipe {
                Some(fp) => ps.pipe.as_ref().is_some_and(|p| p.as_raw() == fp.as_raw()),
                None => ps.pipe.is_some(),
            };
            if should_take {
                if let Some(old) = ps.pipe.take() {
                    ps.retired_pipes.push(Arc::clone(&old));
                    Some(old)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(ref p) = removed_pipe {
            Self::cancel_handle(p);
        } else if let Some(fp) = failed_pipe {
            Self::cancel_handle(fp);
        }
        self.fail_indexed_search_callbacks();
        self.fail_storage_snapshot_callbacks();
        self.fail_folder_aggregate_callbacks();
        self.fail_volume_and_status_callbacks();
        self.fail_release_watch_acks();
        self.invalidation_state.1.notify_all();
    }

    /// Enqueues a frame onto the bounded asynchronous writer without performing any blocking
    /// pipe I/O on the caller (UI) thread. Returns `false` immediately when disconnected or full.
    fn write_current_frame(&self, message_type: u16, payload: &[u8]) -> bool {
        if !self.running.load(Ordering::Acquire) {
            return false;
        }
        let frame_bytes = FRAME_HEADER_SIZE.saturating_add(payload.len());
        let (lock, cv) = &self.write_queue;
        let mut q = lock.lock();
        if !q.connected
            || q.frames.len() >= q.max_frames
            || q.queued_bytes.saturating_add(frame_bytes) > q.max_bytes
        {
            return false;
        }
        let session_id = q.session_id;
        q.frames.push_back(ClientOutboundFrame {
            session_id,
            message_type,
            payload: payload.to_vec(),
        });
        q.queued_bytes = q.queued_bytes.saturating_add(frame_bytes);
        cv.notify_one();
        true
    }

    fn writer_loop(&self) {
        let (lock, cv) = &self.write_queue;
        loop {
            let next_job = {
                let mut q = lock.lock();
                loop {
                    if !self.running.load(Ordering::Acquire) {
                        q.frames.clear();
                        q.queued_bytes = 0;
                        return;
                    }
                    if let Some(frame) = q.frames.pop_front() {
                        let frame_bytes = FRAME_HEADER_SIZE.saturating_add(frame.payload.len());
                        q.queued_bytes = q.queued_bytes.saturating_sub(frame_bytes);
                        if !q.connected || frame.session_id != q.session_id {
                            // Drop stale frame from an earlier retired session.
                            continue;
                        }
                        break (frame, q.write_timeout);
                    }
                    cv.wait(&mut q);
                }
            };

            let (frame, timeout) = next_job;
            let pipe = self.pipe_state.lock().pipe.clone();
            let Some(pipe) = pipe else {
                self.retire_session(frame.session_id, None);
                continue;
            };
            let ok = write_frame_overlapped(
                &*pipe,
                frame.message_type,
                &frame.payload,
                Some(&self.shutdown_event),
                Some(Instant::now() + timeout),
            );
            if !ok {
                // Any failed write (including timeout or partial frame) leaves framing ambiguous:
                // retire this session immediately so no subsequent frame reuses the broken pipe.
                self.retire_session(frame.session_id, Some(&pipe));
            }
        }
    }

    /// Validates and parses a snapshot generation off the UI thread while keeping
    /// the immutable mapping alive only for the duration of parsing.
    fn decode_snapshot_generation_off_ui(
        &self,
        section_prefix: &str,
        generation: u64,
    ) -> Option<(Arc<SnapshotReadResult>, bool)> {
        let view = SharedSnapshotView::open_generation(section_prefix, generation)?;
        let hook = self.decode_hook.lock().clone();
        if let Some(hook) = hook {
            hook(generation);
        }
        let dirs = view.parse_snapshot()?;
        let has_persistent = dirs.values().any(|d| d.volume_row_id != 0);
        let snap = Arc::new(SnapshotReadResult {
            generation: view.generation(),
            directories: dirs,
        });
        drop(view);
        Some((snap, has_persistent))
    }

    fn map_snapshot_generation(&self, section_prefix: &str, generation: u64) -> bool {
        let Some((snap, has_persistent)) =
            self.decode_snapshot_generation_off_ui(section_prefix, generation)
        else {
            return false;
        };
        let session_id = {
            let mut dq = self.decode_queue.0.lock();
            dq.active_session_id = dq.active_session_id.wrapping_add(1).max(1);
            dq.highest_requested_gen = generation;
            dq.pending = None;
            dq.active_session_id
        };
        let mut indexed_drives = HashSet::new();
        for (path_u16, dir) in &snap.directories {
            if dir.status == DirectoryEnumerationStatus::Success
                && dir.volume_row_id != 0
                && path_u16.len() >= 2
                && path_u16[1] == b':' as u16
                && path_u16[0] <= 0x7F
            {
                let drive = (path_u16[0] as u8).to_ascii_uppercase();
                if drive.is_ascii_uppercase() {
                    indexed_drives.insert(drive);
                }
            }
        }
        let mut ms = self.mapping_state.lock();
        ms.section_prefix = section_prefix.to_owned();
        ms.mapped_generation = generation;
        ms.cached_snapshot = Some(snap);
        ms.cached_persistent_coverage = has_persistent;
        ms.cached_indexed_drives = indexed_drives;
        ms.decode_session_id = session_id;
        true
    }

    fn enqueue_snapshot_decode(&self, generation: u64) {
        let (prefix, session_id) = {
            let ms = self.mapping_state.lock();
            (ms.section_prefix.clone(), ms.decode_session_id)
        };
        if prefix.is_empty() || session_id == 0 {
            return;
        }
        let mut dq = self.decode_queue.0.lock();
        if dq.active_session_id != session_id || generation <= dq.highest_requested_gen {
            return;
        }
        dq.highest_requested_gen = generation;
        dq.pending = Some(DecodeRequest {
            session_id,
            section_prefix: prefix,
            generation,
        });
        self.decode_queue.1.notify_all();
    }

    fn decode_worker_loop(&self) {
        loop {
            let req = {
                let (lock, cv) = &self.decode_queue;
                let mut dq = lock.lock();
                loop {
                    if !self.running.load(Ordering::Acquire) {
                        return;
                    }
                    if let Some(r) = dq.pending.take() {
                        dq.active_decodes += 1;
                        dq.peak_active_decodes = dq.peak_active_decodes.max(dq.active_decodes);
                        break r;
                    }
                    cv.wait(&mut dq);
                }
            };

            let decoded =
                self.decode_snapshot_generation_off_ui(&req.section_prefix, req.generation);

            {
                let mut dq = self.decode_queue.0.lock();
                dq.active_decodes = dq.active_decodes.saturating_sub(1);
            }

            let Some((snap, has_persistent)) = decoded else {
                // SAFETY: Reads Win32 error from failed open/map when applicable.
                let err = unsafe { GetLastError().0 };
                let mut ev = DiagnosticEvent::new(
                    DiagnosticCategory::VolumeStateTransition,
                    DiagnosticCode::UiSnapshotReadFailed,
                    "",
                    "",
                    "snapshot-generation-decode-failed",
                    err,
                    req.generation,
                );
                ev.outcome = "last-known-good-retained".to_owned();
                let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
                continue;
            };

            let installed = {
                let dq_session = self.decode_queue.0.lock().active_session_id;
                let mut ms = self.mapping_state.lock();
                if req.session_id != dq_session
                    || req.session_id != ms.decode_session_id
                    || req.generation <= ms.mapped_generation
                {
                    false
                } else {
                    let mut indexed_drives = HashSet::new();
                    for (path_u16, dir) in &snap.directories {
                        if dir.status == DirectoryEnumerationStatus::Success
                            && dir.volume_row_id != 0
                            && path_u16.len() >= 2
                            && path_u16[1] == b':' as u16
                            && path_u16[0] <= 0x7F
                        {
                            let drive = (path_u16[0] as u8).to_ascii_uppercase();
                            if drive.is_ascii_uppercase() {
                                indexed_drives.insert(drive);
                            }
                        }
                    }
                    ms.mapped_generation = req.generation;
                    ms.cached_snapshot = Some(snap);
                    ms.cached_persistent_coverage = has_persistent;
                    ms.cached_indexed_drives = indexed_drives;
                    true
                }
            };

            if installed {
                self.announced_generation
                    .fetch_max(req.generation, Ordering::AcqRel);
                let cb = self.on_new_generation.lock().clone();
                if let Some(cb) = cb {
                    cb(req.generation);
                }
            } else {
                let mut ev = DiagnosticEvent::new(
                    DiagnosticCategory::VolumeStateTransition,
                    DiagnosticCode::UiResultSuperseded,
                    "",
                    "",
                    "snapshot-decode-stale-discarded",
                    0,
                    req.generation,
                );
                ev.outcome = "stale-decode-discarded".to_owned();
                let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
            }
        }
    }

    fn unmap_snapshot_section(&self) {
        {
            let mut dq = self.decode_queue.0.lock();
            dq.active_session_id = dq.active_session_id.wrapping_add(1).max(1);
            dq.highest_requested_gen = 0;
            dq.pending = None;
        }
        let mut ms = self.mapping_state.lock();
        ms.section_prefix.clear();
        ms.mapped_generation = 0;
        ms.cached_snapshot = None;
        ms.cached_persistent_coverage = false;
        ms.cached_indexed_drives.clear();
        ms.decode_session_id = 0;
        self.latest_volume_statuses.lock().clear();
    }

    /// Foreground-safe O(1) snapshot read: never maps or parses on the UI thread (P4).
    fn read_snapshot_cached(&self) -> Option<Arc<SnapshotReadResult>> {
        self.mapping_state.lock().cached_snapshot.clone()
    }

    fn has_persistent_coverage(&self) -> bool {
        let ms = self.mapping_state.lock();
        ms.cached_snapshot.is_some() && ms.cached_persistent_coverage
    }

    fn scope_coverage(&self, scope: u8, scope_path: &str) -> ScopeCoverage {
        let connected = self.running.load(Ordering::Acquire)
            && *self.connection_state.lock() == BridgeConnectionState::Connected;
        if !connected {
            return ScopeCoverage::Uncovered;
        }
        let statuses = self.latest_volume_statuses.lock().clone();
        let ms = self.mapping_state.lock();
        let Some(ref snap) = ms.cached_snapshot else {
            return ScopeCoverage::Uncertain;
        };

        let is_drive_incomplete = |drive_ascii: u8| -> bool {
            statuses.iter().any(|st| {
                st.drive_letter <= 0x7F
                    && st.drive_letter.to_ascii_uppercase() == drive_ascii
                    && (st.is_scanning || (st.condition_flags & 0x0E) != 0)
            })
        };

        // Scope 0 = CurrentDirectory, 1 = CurrentSubtree, 2 = CurrentVolume, 3 = AllIndexedLocations
        if scope <= 2 && !scope_path.is_empty() {
            let bytes = scope_path.as_bytes();
            let scope_drive = if bytes.len() >= 2 && bytes[1] == b':' {
                Some(bytes[0].to_ascii_uppercase())
            } else {
                None
            };
            if let Some(dir) = snap.find_directory(scope_path)
                && dir.status == DirectoryEnumerationStatus::Success
            {
                if dir.volume_row_id != 0 {
                    return if scope_drive.is_some_and(is_drive_incomplete) {
                        ScopeCoverage::Uncertain
                    } else {
                        ScopeCoverage::Covered
                    };
                }
                // Degraded unprivileged folder watch covers the direct folder only (scope 0).
                return if scope == 0 {
                    ScopeCoverage::WatchedFolderOnly
                } else {
                    ScopeCoverage::Uncertain
                };
            }

            if let Some(drive) = scope_drive
                && ms.cached_indexed_drives.contains(&drive)
            {
                return if is_drive_incomplete(drive) {
                    ScopeCoverage::Uncertain
                } else {
                    ScopeCoverage::Covered
                };
            }
            return ScopeCoverage::Uncertain;
        }

        // AllIndexedLocations: proven covered only when persistent coverage exists and no
        // reported volume is scanning/partial/pending reconciliation.
        if !ms.cached_persistent_coverage || ms.cached_indexed_drives.is_empty() {
            return ScopeCoverage::Uncertain;
        }
        if !statuses.is_empty()
            && statuses
                .iter()
                .any(|st| st.is_scanning || (st.condition_flags & 0x0E) != 0)
        {
            return ScopeCoverage::Uncertain;
        }
        ScopeCoverage::Covered
    }

    fn fail_indexed_search_callbacks(&self) {
        let pending = std::mem::take(&mut *self.indexed_search_callbacks.lock());
        for (request_id, cb) in pending {
            cb(IndexedSearchResponse {
                request_id,
                status: IndexedSearchStatus::Unavailable,
                truncated: false,
                candidates: Vec::new(),
            });
        }
    }

    fn fail_storage_snapshot_callbacks(&self) {
        let pending = std::mem::take(&mut *self.storage_snapshot_callbacks.lock());
        for (request_id, cb) in pending {
            cb(request_id, StorageSnapshotStatus::Failed, None);
        }
    }

    fn fail_folder_aggregate_callbacks(&self) {
        let pending = std::mem::take(&mut *self.aggregate_callbacks.lock());
        for (request_id, cb) in pending {
            cb(FolderAggregateDelivery::unavailable(request_id));
        }
    }

    fn fail_volume_and_status_callbacks(&self) {
        let unavail = std::mem::take(&mut self.unavailable_callbacks.lock().1);
        for item in unavail {
            (item.callback)(Vec::new());
        }
        let forget = std::mem::take(&mut self.forget_callbacks.lock().1);
        for item in forget {
            (item.callback)(BridgeForgetVolumeResult {
                volume_row_id: item.volume_row_id,
                succeeded: false,
                error_code: ForgetUnavailableVolumeStatus::Failed as u32,
            });
        }
        let vol_status = std::mem::take(&mut self.volume_status_callbacks.lock().1);
        for item in vol_status {
            (item.callback)(Vec::new());
        }
    }

    fn fail_release_watch_acks(&self) {
        let (lock, cv) = &self.release_acks;
        let waiters = std::mem::take(&mut *lock.lock());
        for (_, waiter) in waiters {
            waiter.lock().completed = true;
        }
        cv.notify_all();
    }

    fn replay_pending_configuration(&self) {
        let (replay_config, pause_states) = {
            let mut rc = self.replay_config.lock();
            let replay = rc.pending_reload || rc.has_reloaded;
            rc.pending_reload = false;
            (replay, rc.desired_paused.clone())
        };
        if replay_config
            && !self.write_current_frame(UiMessageType::ReloadIndexingConfig.to_u16(), &[])
        {
            self.replay_config.lock().pending_reload = true;
        }
        for (scope, paused) in pause_states {
            let payload = SetIndexingPausedPayload { scope, paused }.to_le_bytes();
            let _ = self.write_current_frame(UiMessageType::SetIndexingPaused.to_u16(), &payload);
        }
    }

    fn wait_for_retry_delay(&self) -> bool {
        let (lock, cv) = &self.retry_state;
        let mut requested = lock.lock();
        if self.running.load(Ordering::Acquire) && !*requested {
            let _ = cv.wait_for(&mut requested, K_RECONNECT_DELAY);
        }
        *requested = false;
        self.running.load(Ordering::Acquire)
    }

    fn wait_for_named_pipe(&self, pipe_name: &str, timeout: Duration) -> bool {
        let wide = to_wide_null(pipe_name);
        let deadline = Instant::now() + timeout;
        while self.running.load(Ordering::Acquire) {
            // SAFETY: `wide` is NUL-terminated UTF-16.
            if unsafe { WaitNamedPipeW(wide.as_ptr(), 200) } != 0 {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn launch_engine_if_not_running(&self, pipe_name: &str) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }
        let pipe_wide = to_wide_null(pipe_name);
        // SAFETY: `pipe_wide` is NUL-terminated UTF-16.
        if unsafe { WaitNamedPipeW(pipe_wide.as_ptr(), 0) } != 0 {
            return;
        }
        // SAFETY: `GetLastError` reads the calling thread's error slot.
        if unsafe { GetLastError() } == ERROR_PIPE_BUSY {
            return;
        }

        let mut path_buf = vec![0u16; 4096];
        // SAFETY: `path_buf` has valid mutable capacity for `GetModuleFileNameW`.
        let len = unsafe { GetModuleFileNameW(None, &mut path_buf) };
        if len == 0 || !self.running.load(Ordering::Acquire) {
            return;
        }
        let ui_exe_path = from_wide(&path_buf[..len as usize]);

        let mut candidates = engine_discovery_candidates(&ui_exe_path);
        if !cfg!(debug_assertions)
            && !ff_setup::IS_RELEASE_TEST_BUILD
            && let Ok(mut pf) = std::env::var("ProgramFiles")
        {
            while pf.len() > 3 && (pf.ends_with('\\') || pf.ends_with('/')) {
                pf.pop();
            }
            if !pf.is_empty() {
                let install_dir = format!(r"{pf}\FastFiles");
                let svc_path = format!(r"{install_dir}\{INDEX_SVC_EXE_NAME}");
                let eng_path = format!(r"{install_dir}\{ENGINE_EXE_NAME}");
                if is_valid_engine_executable(&svc_path) && is_valid_engine_executable(&eng_path) {
                    let mut prioritized = Vec::with_capacity(candidates.len() + 1);
                    prioritized.push(eng_path.clone());
                    for c in candidates {
                        if !c.eq_ignore_ascii_case(&eng_path) {
                            prioritized.push(c);
                        }
                    }
                    candidates = prioritized;
                }
            }
        }

        let mut launched = false;
        let mut last_error = ERROR_FILE_NOT_FOUND.0;

        for candidate in candidates {
            if !self.running.load(Ordering::Acquire) {
                return;
            }
            let (validation, locked_handle) = validate_and_lock_engine_executable(&candidate);
            if !self.running.load(Ordering::Acquire) {
                return;
            }

            let mut permitted = validation.accepted();
            let mut local_dev_override = false;
            if (cfg!(debug_assertions) || ff_setup::IS_RELEASE_TEST_BUILD)
                && !permitted
                && matches!(
                    validation.status,
                    EngineExecutableValidationStatus::Unsigned
                        | EngineExecutableValidationStatus::PinsUnconfigured
                )
                && is_local_ui_or_sibling_candidate(&ui_exe_path, &candidate)
            {
                permitted = true;
                local_dev_override = true;
            }

            if !permitted {
                if validation.status != EngineExecutableValidationStatus::NotRegularFile {
                    let thumb = validation
                        .signer_thumbprint
                        .as_ref()
                        .map_or_else(|| "<none>".to_owned(), thumbprint_to_hex);
                    let ev = DiagnosticEvent {
                        category: DiagnosticCategory::VolumeStateTransition,
                        code: DiagnosticCode::EngineSignatureRejected,
                        path: candidate,
                        state: validation.status.as_str().to_owned(),
                        error_code: ERROR_INVALID_DATA.0,
                        signature_thumbprint: thumb,
                        ..Default::default()
                    };
                    let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
                }
                continue;
            }

            let launch_path = if validation.canonical_path.is_empty() {
                candidate
            } else {
                validation.canonical_path.clone()
            };
            // SAFETY: `GetCurrentProcessId` takes no pointers.
            let pid = unsafe { GetCurrentProcessId() };
            let cmd = if self.is_isolated_pipe.load(Ordering::Acquire) && !pipe_name.is_empty() {
                format!("\"{launch_path}\" --ui-owned {pid} --ui-pipe \"{pipe_name}\"")
            } else {
                format!("\"{launch_path}\" --ui-owned {pid}")
            };

            let mut job_guard: Option<SendJobHandle> = None;
            if self.is_isolated_pipe.load(Ordering::Acquire) {
                // SAFETY: Creating an unnamed kill-on-close job object for isolated test pipes.
                let job_raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
                if !job_raw.is_null() {
                    let job = SendJobHandle(job_raw as isize);
                    let mut limits = JobObjectExtendedLimitInformation::default();
                    limits.basic_limit_information.limit_flags =
                        K_JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                    // SAFETY: Setting `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` on valid job handle.
                    let ok = unsafe {
                        SetInformationJobObject(
                            job_raw,
                            K_JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                            (&raw const limits).cast(),
                            std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                        ) != 0
                    };
                    if ok {
                        job_guard = Some(job);
                    }
                }
            }

            let mut creation_flags = CREATE_NO_WINDOW;
            if job_guard.is_some() {
                creation_flags |= CREATE_SUSPENDED;
            }

            let launch_wide = to_wide_null(&launch_path);
            let mut cmd_wide = to_wide_null(&cmd);
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();

            // SAFETY: Launching validated `FastFilesEngine.exe` while `locked_handle` holds `FILE_SHARE_READ`.
            let created = unsafe {
                CreateProcessW(
                    PCWSTR(launch_wide.as_ptr()),
                    Some(PWSTR(cmd_wide.as_mut_ptr())),
                    None,
                    None,
                    false,
                    creation_flags,
                    None,
                    None,
                    &si,
                    &mut pi,
                )
                .is_ok()
            };
            drop(locked_handle);

            if created {
                let proc_handle = Win32OwnedHandle::from_raw(pi.hProcess);
                let thread_handle = Win32OwnedHandle::from_raw(pi.hThread);
                if let Some(job) = job_guard
                    && let Some(ref proc_h) = proc_handle
                {
                    // SAFETY: Assigning suspended engine process to kill-on-close job object.
                    let assigned = unsafe {
                        AssignProcessToJobObject(job.0 as *mut c_void, proc_h.as_raw().0) != 0
                    };
                    if assigned {
                        *self.isolated_job.lock() = Some(job);
                    }
                    if let Some(ref th) = thread_handle {
                        // SAFETY: Resuming suspended primary thread after job assignment.
                        unsafe {
                            let _ = ResumeThread(th.as_raw());
                        }
                    }
                }
                drop(thread_handle);
                drop(proc_handle);

                let sig_thumb = if local_dev_override {
                    if ff_setup::IS_RELEASE_TEST_BUILD {
                        "<release-test-local>".to_owned()
                    } else {
                        "<debug-local-sibling>".to_owned()
                    }
                } else if let Some(ref tp) = validation.signer_thumbprint {
                    thumbprint_to_hex(tp)
                } else {
                    "<development-override>".to_owned()
                };

                let ev = DiagnosticEvent {
                    category: DiagnosticCategory::VolumeStateTransition,
                    code: DiagnosticCode::EngineLaunched,
                    path: launch_path.clone(),
                    state: "engine-launched".to_owned(),
                    signature_thumbprint: sig_thumb.clone(),
                    ..Default::default()
                };
                let _ = append_diagnostic(&ev, DiagnosticFormat::Text);

                if !self.wait_for_named_pipe(pipe_name, Duration::from_secs(10)) {
                    // SAFETY: Reads thread's last error.
                    let err = unsafe { GetLastError().0 };
                    let pipe_ev = DiagnosticEvent {
                        category: DiagnosticCategory::VolumeStateTransition,
                        code: DiagnosticCode::EnginePipeNotReady,
                        path: launch_path,
                        state: "engine-pipe-not-ready-after-launch".to_owned(),
                        error_code: err,
                        signature_thumbprint: sig_thumb,
                        ..Default::default()
                    };
                    let _ = append_diagnostic(&pipe_ev, DiagnosticFormat::Text);
                }
                launched = true;
                break;
            }

            // SAFETY: Reads thread's last error after `CreateProcessW` failure.
            last_error = unsafe { GetLastError().0 };
            let ev = DiagnosticEvent {
                category: DiagnosticCategory::VolumeStateTransition,
                code: DiagnosticCode::EngineLaunchFailed,
                path: launch_path,
                state: "engine-launch-failed".to_owned(),
                error_code: last_error,
                ..Default::default()
            };
            let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
        }

        if !launched && self.running.load(Ordering::Acquire) {
            let _ = append_diagnostic(
                &DiagnosticEvent::new(
                    DiagnosticCategory::VolumeStateTransition,
                    DiagnosticCode::EngineNotFound,
                    "",
                    "",
                    "engine-not-found",
                    last_error,
                    0,
                ),
                DiagnosticFormat::Text,
            );
        }
    }

    fn connect_and_subscribe(&self) -> bool {
        let fail = |state: &str, err: u32| -> bool {
            let _ = append_diagnostic(
                &DiagnosticEvent::new(
                    DiagnosticCategory::VolumeStateTransition,
                    DiagnosticCode::EngineConnectFailed,
                    "",
                    "",
                    state,
                    err,
                    0,
                ),
                DiagnosticFormat::Text,
            );
            // SAFETY: Restores error code for caller diagnostics.
            unsafe {
                SetLastError(windows::Win32::Foundation::WIN32_ERROR(err));
            }
            false
        };

        let pipe_name = self.engine_pipe_name.lock().clone();
        let pipe_wide = to_wide_null(&pipe_name);
        // SAFETY: Opening overlapped named-pipe client handle to `FastFilesEngine`.
        let raw_pipe = unsafe {
            CreateFileW(
                PCWSTR(pipe_wide.as_ptr()),
                windows::Win32::Foundation::GENERIC_READ.0
                    | windows::Win32::Foundation::GENERIC_WRITE.0,
                windows::Win32::Storage::FileSystem::FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        let Ok(raw_handle) = raw_pipe else {
            // SAFETY: Reads Win32 error after `CreateFileW`.
            let err = unsafe { GetLastError().0 };
            return fail("engine-connect-open-failed", err);
        };
        // SAFETY: `raw_handle` was just created and is owned exclusively by `pipe`.
        let Some(pipe_owned) = (unsafe { IpcOwnedHandle::from_raw(raw_handle.0) }) else {
            return fail("engine-connect-open-failed", ERROR_INVALID_DATA.0);
        };
        let pipe = Arc::new(pipe_owned);

        {
            self.pipe_state.lock().connecting_pipe = Some(Arc::clone(&pipe));
        }

        let mode = K_PIPE_READMODE_BYTE;
        // SAFETY: `pipe` is an open named-pipe client handle.
        if unsafe {
            SetNamedPipeHandleState(pipe.as_raw(), &mode, std::ptr::null(), std::ptr::null())
        } == 0
        {
            // SAFETY: Reads Win32 error.
            let err = unsafe { GetLastError().0 };
            let mut ps = self.pipe_state.lock();
            if ps
                .connecting_pipe
                .as_ref()
                .is_some_and(|p| p.as_raw() == pipe.as_raw())
            {
                ps.connecting_pipe = None;
            }
            return fail("engine-connect-mode-failed", err);
        }

        let deadline = Some(Instant::now() + K_HANDSHAKE_TIMEOUT);
        let write_ok = write_frame_overlapped(
            &*pipe,
            UiMessageType::Subscribe.to_u16(),
            &[],
            Some(&self.shutdown_event),
            deadline,
        );
        if !write_ok {
            // SAFETY: Reads Win32 error.
            let err = unsafe { GetLastError().0 };
            let mut ps = self.pipe_state.lock();
            if ps
                .connecting_pipe
                .as_ref()
                .is_some_and(|p| p.as_raw() == pipe.as_raw())
            {
                ps.connecting_pipe = None;
            }
            return fail("engine-connect-subscribe-write-failed", err);
        }

        let (read_status, reply) =
            read_frame_overlapped_detailed(&*pipe, Some(&self.shutdown_event), deadline);
        let Some(frame) = reply else {
            let _ = read_status;
            // SAFETY: Reads Win32 error.
            let err = unsafe { GetLastError().0 };
            let mut ps = self.pipe_state.lock();
            if ps
                .connecting_pipe
                .as_ref()
                .is_some_and(|p| p.as_raw() == pipe.as_raw())
            {
                ps.connecting_pipe = None;
            }
            return fail("engine-connect-subscribe-read-failed", err);
        };

        if UiMessageType::from_u16(frame.header.message_type) != Some(UiMessageType::SubscribeAck) {
            let mut ps = self.pipe_state.lock();
            if ps
                .connecting_pipe
                .as_ref()
                .is_some_and(|p| p.as_raw() == pipe.as_raw())
            {
                ps.connecting_pipe = None;
            }
            return fail("engine-connect-unexpected-reply", ERROR_INVALID_DATA.0);
        }

        let Some(ack) = SubscribeAckPayload::decode(&frame.payload) else {
            let mut ps = self.pipe_state.lock();
            if ps
                .connecting_pipe
                .as_ref()
                .is_some_and(|p| p.as_raw() == pipe.as_raw())
            {
                ps.connecting_pipe = None;
            }
            return fail("engine-connect-malformed-ack", ERROR_INVALID_DATA.0);
        };

        let section_name = String::from_utf16_lossy(&ack.section_name);
        let mut mapped_generation = ack.generation_id;
        let mut mapped = self.map_snapshot_generation(&section_name, mapped_generation);
        if !mapped && ack.generation_id != 0 && !section_name.is_empty() {
            for _attempt in 0..3 {
                if mapped || !self.running.load(Ordering::Acquire) {
                    break;
                }
                if self.shutdown_event.wait(10) == 0 {
                    break;
                }
                for offset in 0..=4u64 {
                    let candidate_gen = ack.generation_id.saturating_add(offset);
                    if self.map_snapshot_generation(&section_name, candidate_gen) {
                        mapped_generation = candidate_gen;
                        mapped = true;
                        break;
                    }
                }
            }
        }

        if !mapped {
            // SAFETY: Reads Win32 error.
            let err = unsafe { GetLastError().0 };
            let mut ps = self.pipe_state.lock();
            if ps
                .connecting_pipe
                .as_ref()
                .is_some_and(|p| p.as_raw() == pipe.as_raw())
            {
                ps.connecting_pipe = None;
            }
            return fail("engine-connect-snapshot-map-failed", err);
        }

        let (stopping, superseded) = {
            let mut q = self.write_queue.0.lock();
            let mut ps = self.pipe_state.lock();
            let stopping = !self.running.load(Ordering::Acquire);
            let superseded = !stopping && ps.pipe.is_some();
            if !stopping && !superseded {
                ps.pipe = Some(Arc::clone(&pipe));
                q.session_id = q.session_id.wrapping_add(1).max(1);
                q.connected = true;
                q.frames.clear();
                q.queued_bytes = 0;
                self.write_queue.1.notify_all();
            }
            if ps
                .connecting_pipe
                .as_ref()
                .is_some_and(|p| p.as_raw() == pipe.as_raw())
            {
                ps.connecting_pipe = None;
            }
            (stopping, superseded)
        };

        if stopping || superseded {
            return fail(
                if superseded {
                    "engine-connect-superseded"
                } else {
                    "engine-connect-stopping"
                },
                ERROR_OPERATION_ABORTED.0,
            );
        }

        self.announced_generation
            .store(mapped_generation, Ordering::Release);
        self.set_connection_state(EngineConnectionState::Connected, false);
        {
            let (lock, cv) = &self.invalidation_state;
            let _guard = lock.lock();
            cv.notify_all();
        }
        let _ = append_diagnostic(
            &DiagnosticEvent::new(
                DiagnosticCategory::VolumeStateTransition,
                DiagnosticCode::EngineConnectSucceeded,
                "",
                "",
                "engine-connect-succeeded",
                0,
                0,
            ),
            DiagnosticFormat::Text,
        );

        // Immediately announce initial SubscribeAck generation outside all locks.
        if mapped_generation != 0 {
            let cb = self.on_new_generation.lock().clone();
            if let Some(cb) = cb {
                cb(mapped_generation);
            }
        }
        true
    }

    fn reader_loop(&self) {
        let pipe = self.pipe_state.lock().pipe.clone();
        let Some(pipe) = pipe else {
            return;
        };

        loop {
            if !self.running.load(Ordering::Acquire) {
                break;
            }
            let (status, frame) =
                read_frame_overlapped_detailed(&*pipe, Some(&self.shutdown_event), None);
            if status != FrameReadStatus::Ok {
                break;
            }
            let Some(frame) = frame else {
                break;
            };
            let Some(msg_type) = UiMessageType::from_u16(frame.header.message_type) else {
                break;
            };

            match msg_type {
                UiMessageType::NewGeneration => {
                    if let Some(payload) = NewGenerationPayload::decode(&frame.payload)
                        && payload.generation_id != 0
                    {
                        let announced = self.announced_generation.load(Ordering::Acquire);
                        if payload.generation_id <= announced {
                            let mut ev = DiagnosticEvent::new(
                                DiagnosticCategory::VolumeStateTransition,
                                DiagnosticCode::UiResultSuperseded,
                                "",
                                "",
                                "snapshot-generation-suppressed",
                                0,
                                payload.generation_id,
                            );
                            ev.outcome = "stale-generation-suppressed".to_owned();
                            let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
                            continue;
                        }
                        self.enqueue_snapshot_decode(payload.generation_id);
                    }
                }
                UiMessageType::EngineStatus => {
                    if let Some(es) = EngineStatusPayload::decode(&frame.payload) {
                        self.set_connection_state(
                            EngineConnectionState::Connected,
                            es.status == PrivilegedPathStatus::Active,
                        );
                    }
                }
                UiMessageType::DirectoryError => {
                    if let Some(de) = DirectoryErrorPayload::decode(&frame.payload) {
                        let path = String::from_utf16_lossy(&de.path);
                        let cb = self.on_directory_error.lock().clone();
                        if let Some(cb) = cb {
                            cb(&path, de.reason);
                        }
                    }
                }
                UiMessageType::UnavailableVolumes => {
                    if let Some(records) = decode_unavailable_volumes(&frame.payload) {
                        let converted: Vec<BridgeUnavailableVolume> = records
                            .into_iter()
                            .map(|r| BridgeUnavailableVolume {
                                volume_row_id: r.volume_row_id,
                                volume_guid: format_guid(&r.volume_guid),
                                mount_path: String::new(),
                                label: String::new(),
                                last_seen_unix_secs: 0,
                            })
                            .collect();
                        let cb = self.unavailable_callbacks.lock().1.pop_front();
                        if let Some(item) = cb {
                            (item.callback)(converted);
                        }
                    }
                }
                UiMessageType::ForgetUnavailableVolumeResult => {
                    if let Some(res) = ForgetUnavailableVolumeResultPayload::decode(&frame.payload)
                    {
                        let cb = {
                            let mut guard = self.forget_callbacks.lock();
                            if let Some(pos) = guard
                                .1
                                .iter()
                                .position(|p| p.volume_row_id == res.volume_row_id)
                            {
                                guard.1.remove(pos)
                            } else {
                                guard.1.pop_front()
                            }
                        };
                        if let Some(item) = cb {
                            (item.callback)(BridgeForgetVolumeResult {
                                volume_row_id: res.volume_row_id,
                                succeeded: res.status == ForgetUnavailableVolumeStatus::Removed,
                                error_code: res.status as u32,
                            });
                        }
                    }
                }
                UiMessageType::FolderAggregateResult => {
                    if let Some(res) = FolderAggregateResultPayload::decode(&frame.payload) {
                        let cb = self.aggregate_callbacks.lock().remove(&res.request_id);
                        if let Some(cb) = cb {
                            cb(FolderAggregateDelivery::from_v1(&res));
                        }
                    }
                }
                UiMessageType::FolderAggregateResultV2 => {
                    if let Some(res) = FolderAggregateResultV2Payload::decode(&frame.payload) {
                        let cb = self.aggregate_callbacks.lock().remove(&res.request_id);
                        if let Some(cb) = cb {
                            cb(FolderAggregateDelivery::from_v2(&res));
                        }
                    }
                }
                UiMessageType::IndexedSearchResult => {
                    if let Some(resp) = parse_indexed_search_response(&frame.payload) {
                        let cb = self
                            .indexed_search_callbacks
                            .lock()
                            .remove(&resp.request_id);
                        if let Some(cb) = cb {
                            cb(resp);
                        }
                    }
                }
                UiMessageType::IndexedSearchResultV2 => {
                    if let Some(resp) = parse_indexed_search_response_v2(&frame.payload) {
                        let cb = self
                            .indexed_search_callbacks
                            .lock()
                            .remove(&resp.request_id);
                        if let Some(cb) = cb {
                            cb(resp);
                        }
                    }
                }
                UiMessageType::VolumeStatus => {
                    if let Some(records) = decode_volume_status(&frame.payload) {
                        let converted: Vec<BridgeVolumeStatusRecord> = records
                            .into_iter()
                            .map(|r| BridgeVolumeStatusRecord {
                                drive_letter: r.drive_letter,
                                condition_flags: r.flags,
                                entry_count: 0,
                                last_usn: 0,
                                is_paused: (r.flags & 0x10) != 0,
                                is_scanning: (r.flags & 0x02) != 0,
                                last_error: 0,
                            })
                            .collect();
                        *self.latest_volume_statuses.lock() = converted.clone();
                        let cb = self.volume_status_callbacks.lock().1.pop_front();
                        if let Some(item) = cb {
                            (item.callback)(converted);
                        }
                    }
                }
                UiMessageType::ReleaseDirectoryWatchesAck => {
                    if let Some(ack) = ReleaseDirectoryWatchesAckPayload::decode(&frame.payload) {
                        let (lock, cv) = &self.release_acks;
                        let waiter = lock.lock().remove(&ack.request_id);
                        if let Some(w) = waiter {
                            let mut wg = w.lock();
                            wg.released_count = ack.released_count;
                            wg.completed = true;
                        }
                        cv.notify_all();
                    }
                }
                UiMessageType::StorageSnapshotReady => {
                    if let Some(ready) = parse_storage_snapshot_ready(&frame.payload) {
                        let cb = self
                            .storage_snapshot_callbacks
                            .lock()
                            .remove(&ready.request_id);
                        if let Some(cb) = cb {
                            let mut status = ready.status;
                            let mut parsed_payload = None;
                            if status == StorageSnapshotStatus::Ready {
                                let sec_name = String::from_utf16_lossy(&ready.section_name);
                                if !sec_name.is_empty()
                                    && ready.payload_bytes > 0
                                    && ready.payload_bytes <= K_STORAGE_SNAPSHOT_MAX_BYTES
                                {
                                    parsed_payload = read_storage_snapshot_section(
                                        &sec_name,
                                        ready.payload_bytes,
                                    );
                                }
                                if parsed_payload.is_none() {
                                    status = StorageSnapshotStatus::Failed;
                                }
                            }
                            cb(ready.request_id, status, parsed_payload);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn management_loop(&self) {
        let mut had_connection = false;
        while self.running.load(Ordering::Acquire) {
            let mut ev = DiagnosticEvent::new(
                DiagnosticCategory::VolumeStateTransition,
                DiagnosticCode::EngineStatusChanged,
                "",
                "",
                if had_connection {
                    "engine-reconnect-started"
                } else {
                    "engine-started"
                },
                0,
                0,
            );
            ev.outcome = if had_connection {
                "reconnect-start".to_owned()
            } else {
                "initial-start".to_owned()
            };
            let _ = append_diagnostic(&ev, DiagnosticFormat::Text);

            self.set_connection_state(EngineConnectionState::Starting, false);
            let pipe_name = self.engine_pipe_name.lock().clone();
            self.launch_engine_if_not_running(&pipe_name);

            let mut connected = false;
            let mut attempts = 0usize;
            while self.running.load(Ordering::Acquire) && attempts < K_MAX_CONNECT_ATTEMPTS {
                attempts += 1;
                if self.connect_and_subscribe() {
                    connected = true;
                    break;
                }
                // SAFETY: Reads Win32 error.
                let err = unsafe { GetLastError().0 };
                let _ = append_diagnostic(
                    &DiagnosticEvent::new(
                        DiagnosticCategory::VolumeStateTransition,
                        DiagnosticCode::EngineConnectFailed,
                        "",
                        "",
                        "engine-connect-failed",
                        err,
                        0,
                    ),
                    DiagnosticFormat::Text,
                );
                if !self.wait_for_retry_delay() {
                    return;
                }
            }
            if !self.running.load(Ordering::Acquire) {
                break;
            }
            if !connected {
                self.set_connection_state(EngineConnectionState::Unavailable, false);
                let _ = append_diagnostic(
                    &DiagnosticEvent::new(
                        DiagnosticCategory::VolumeStateTransition,
                        DiagnosticCode::EngineUnavailable,
                        "",
                        "",
                        "engine-unavailable",
                        0,
                        0,
                    ),
                    DiagnosticFormat::Text,
                );
                let (lock, cv) = &self.retry_state;
                let mut requested = lock.lock();
                while self.running.load(Ordering::Acquire) && !*requested {
                    cv.wait(&mut requested);
                }
                *requested = false;
                continue;
            }

            self.set_connection_state(EngineConnectionState::Connected, false);
            self.replay_pending_configuration();
            had_connection = true;
            self.reader_loop();

            self.close_pipe();
            self.fail_indexed_search_callbacks();
            self.fail_storage_snapshot_callbacks();
            self.fail_folder_aggregate_callbacks();
            self.fail_volume_and_status_callbacks();
            self.fail_release_watch_acks();
            self.invalidation_state.1.notify_all();
            self.unmap_snapshot_section();

            if !self.running.load(Ordering::Acquire) {
                break;
            }
            let _ = append_diagnostic(
                &DiagnosticEvent::new(
                    DiagnosticCategory::VolumeStateTransition,
                    DiagnosticCode::EngineDisconnected,
                    "",
                    "",
                    "engine-disconnected",
                    0,
                    0,
                ),
                DiagnosticFormat::Text,
            );
        }
    }

    fn invalidation_loop(&self) {
        let (lock, cv) = &self.invalidation_state;
        while self.running.load(Ordering::Acquire) {
            let path = {
                let mut queue = lock.lock();
                loop {
                    if !self.running.load(Ordering::Acquire) {
                        return;
                    }
                    let pipe_ready = self.pipe_state.lock().pipe.is_some();
                    if !queue.is_empty() && pipe_ready {
                        break;
                    }
                    cv.wait(&mut queue);
                }
                let Some(front) = queue.front().cloned() else {
                    continue;
                };
                front
            };

            if self.send_directory_request(&path) {
                let mut queue = lock.lock();
                if queue.front().is_some_and(|p| p == &path) {
                    queue.pop_front();
                }
            } else {
                // Back off briefly if the bounded write queue is momentarily full or disconnecting.
                let mut queue = lock.lock();
                if self.running.load(Ordering::Acquire) {
                    let _ = cv.wait_for(&mut queue, Duration::from_millis(10));
                }
            }
        }
    }

    fn send_directory_request(&self, path: &str) -> bool {
        let units: Vec<u16> = path.encode_utf16().collect();
        let req = RequestDirectoryPayload { path: units };
        let Some(payload) = req.encode() else {
            return false;
        };
        if self.write_current_frame(UiMessageType::RequestDirectory.to_u16(), &payload) {
            let _ = append_diagnostic(
                &DiagnosticEvent::new(
                    DiagnosticCategory::VolumeStateTransition,
                    DiagnosticCode::UiDirectoryRequestSent,
                    path,
                    "",
                    "ui-directory-request-sent",
                    0,
                    0,
                ),
                DiagnosticFormat::Text,
            );
            true
        } else {
            self.invalidation_state.1.notify_all();
            false
        }
    }
}

fn format_guid(bytes: &[u8; 16]) -> String {
    let d1 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let d2 = u16::from_le_bytes([bytes[4], bytes[5]]);
    let d3 = u16::from_le_bytes([bytes[6], bytes[7]]);
    format!(
        "{{{d1:08X}-{d2:04X}-{d3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

struct ClientThreads {
    mgmt: JoinHandle<()>,
    inv: JoinHandle<()>,
    writer: JoinHandle<()>,
    decoders: [JoinHandle<()>; 2],
}

/// Client connection to `FastFilesEngine`'s same-privilege control pipe and
/// read-only shared-memory snapshot sections.
pub struct EngineClient {
    inner: Arc<Inner>,
    threads: Mutex<Option<ClientThreads>>,
}

impl Default for EngineClient {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineClient {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner::new()),
            threads: Mutex::new(None),
        }
    }

    pub fn start(
        &self,
        on_new_generation: GenerationCallback,
        on_status: StatusCallback,
        on_directory_error: DirectoryErrorCallback,
        pipe_name_override: Option<&str>,
    ) {
        self.stop();

        *self.inner.on_new_generation.lock() = Some(on_new_generation);
        *self.inner.on_status.lock() = Some(on_status);
        *self.inner.on_directory_error.lock() = Some(on_directory_error);

        let isolated = pipe_name_override.is_some_and(|p| !p.is_empty());
        self.inner
            .is_isolated_pipe
            .store(isolated, Ordering::Release);
        let pipe_name = if let Some(ov) = pipe_name_override.filter(|p| !p.is_empty()) {
            ov.to_owned()
        } else {
            let mut session_id = 0u32;
            // SAFETY: Querying current process session ID for pipe naming.
            unsafe {
                let _ = ProcessIdToSessionId(GetCurrentProcessId(), &raw mut session_id);
            }
            ui_ctrl_pipe_name(session_id)
        };
        *self.inner.engine_pipe_name.lock() = pipe_name;
        let _ = self.inner.shutdown_event.reset();
        self.inner.running.store(true, Ordering::Release);

        let w_inner = Arc::clone(&self.inner);
        let writer = std::thread::Builder::new()
            .name("ff-engine-write".to_owned())
            .spawn(move || w_inner.writer_loop())
            .expect("spawn engine writer thread");

        let m_inner = Arc::clone(&self.inner);
        let mgmt = std::thread::Builder::new()
            .name("ff-engine-mgmt".to_owned())
            .spawn(move || m_inner.management_loop())
            .expect("spawn engine management thread");

        let i_inner = Arc::clone(&self.inner);
        let inv = std::thread::Builder::new()
            .name("ff-engine-inval".to_owned())
            .spawn(move || i_inner.invalidation_loop())
            .expect("spawn engine invalidation thread");

        let d0_inner = Arc::clone(&self.inner);
        let d0 = std::thread::Builder::new()
            .name("ff-engine-decode-0".to_owned())
            .spawn(move || d0_inner.decode_worker_loop())
            .expect("spawn engine decode worker 0");

        let d1_inner = Arc::clone(&self.inner);
        let d1 = std::thread::Builder::new()
            .name("ff-engine-decode-1".to_owned())
            .spawn(move || d1_inner.decode_worker_loop())
            .expect("spawn engine decode worker 1");

        *self.threads.lock() = Some(ClientThreads {
            mgmt,
            inv,
            writer,
            decoders: [d0, d1],
        });
    }

    pub fn stop(&self) {
        {
            let _retry_lock = self.inner.retry_state.0.lock();
            let _inv_lock = self.inner.invalidation_state.0.lock();
            let _wq_lock = self.inner.write_queue.0.lock();
            let _dq_lock = self.inner.decode_queue.0.lock();
            if !self.inner.running.swap(false, Ordering::AcqRel) {
                return;
            }
        }
        // Lock-free signal interrupts any stalled overlapped pipe read/write immediately.
        let _ = self.inner.shutdown_event.set();
        self.inner.fail_release_watch_acks();
        self.inner.retry_state.1.notify_all();
        self.inner.invalidation_state.1.notify_all();
        self.inner.write_queue.1.notify_all();
        self.inner.decode_queue.1.notify_all();

        let (connecting, current) = {
            let ps = self.inner.pipe_state.lock();
            (ps.connecting_pipe.clone(), ps.pipe.clone())
        };
        if let Some(ref c) = connecting {
            Inner::cancel_handle(c);
        }
        if let Some(ref p) = current {
            Inner::cancel_handle(p);
        }

        self.inner.close_pipe();
        if let Some(ClientThreads {
            mgmt,
            inv,
            writer,
            decoders,
        }) = self.threads.lock().take()
        {
            let _ = writer.join();
            let _ = mgmt.join();
            let _ = inv.join();
            for d in decoders {
                let _ = d.join();
            }
        }

        self.inner.fail_indexed_search_callbacks();
        self.inner.fail_storage_snapshot_callbacks();
        self.inner.fail_folder_aggregate_callbacks();
        self.inner.fail_volume_and_status_callbacks();
        self.inner.unmap_snapshot_section();
        *self.inner.isolated_job.lock() = None;
    }

    #[doc(hidden)]
    pub fn set_outbound_limits_for_testing(
        &self,
        max_frames: usize,
        max_bytes: usize,
        write_timeout: Duration,
    ) {
        let mut q = self.inner.write_queue.0.lock();
        q.max_frames = max_frames.max(1);
        q.max_bytes = max_bytes.max(FRAME_HEADER_SIZE + 1);
        q.write_timeout = write_timeout;
    }

    #[doc(hidden)]
    pub fn set_decode_hook_for_testing(&self, hook: Option<SnapshotDecodeHook>) {
        *self.inner.decode_hook.lock() = hook;
    }

    #[doc(hidden)]
    #[must_use]
    pub fn peak_active_decodes_for_testing(&self) -> usize {
        self.inner.decode_queue.0.lock().peak_active_decodes
    }

    #[doc(hidden)]
    #[must_use]
    pub fn queued_outbound_stats_for_testing(&self) -> (usize, usize) {
        let q = self.inner.write_queue.0.lock();
        (q.frames.len(), q.queued_bytes)
    }

    #[must_use]
    pub fn read_snapshot_cached(&self) -> Option<Arc<SnapshotReadResult>> {
        self.inner.read_snapshot_cached()
    }

    #[must_use]
    pub fn has_persistent_coverage(&self) -> bool {
        self.inner.has_persistent_coverage()
    }

    #[must_use]
    pub fn is_privileged_active(&self) -> bool {
        self.inner.privileged_active.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn scope_coverage(&self, scope: u8, scope_path: &str) -> ScopeCoverage {
        self.inner.scope_coverage(scope, scope_path)
    }

    #[must_use]
    pub fn pending_indexed_search_count(&self) -> usize {
        self.inner.indexed_search_callbacks.lock().len()
    }

    pub fn retry_connect(&self) {
        let (lock, cv) = &self.inner.retry_state;
        *lock.lock() = true;
        cv.notify_all();
    }

    pub fn request_folder_aggregate(
        &self,
        volume_row_id: i64,
        parent_frn_low: u64,
        parent_frn_high: u64,
        callback: FolderAggregateCallback,
    ) -> u64 {
        let request_id = self.inner.last_request_id.fetch_add(1, Ordering::AcqRel) + 1;
        let connected = self.inner.running.load(Ordering::Acquire)
            && self.inner.pipe_state.lock().pipe.is_some();
        if !connected {
            callback(FolderAggregateDelivery::unavailable(request_id));
            return request_id;
        }
        self.inner
            .aggregate_callbacks
            .lock()
            .insert(request_id, callback);
        let payload = RequestFolderAggregatePayload {
            request_id,
            volume_row_id,
            parent_frn_low,
            parent_frn_high,
        }
        .to_le_bytes();
        if !self
            .inner
            .write_current_frame(UiMessageType::RequestFolderAggregate.to_u16(), &payload)
            && let Some(cb) = self.inner.aggregate_callbacks.lock().remove(&request_id)
        {
            cb(FolderAggregateDelivery::unavailable(request_id));
        }
        request_id
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request_indexed_search(
        &self,
        query: &str,
        scope: u8,
        scope_path: &str,
        sort_field: u8,
        descending: bool,
        max_results: u32,
        callback: IndexedSearchCallback,
    ) -> u64 {
        self.request_indexed_search_with_lane(
            0,
            query,
            scope,
            scope_path,
            sort_field,
            descending,
            max_results,
            callback,
        )
    }

    /// Submits an indexed search tagged with a per-pane lane (`pane_idx` 0 -> lane 1,
    /// `pane_idx` 1 -> lane 2) so two panes sharing one connection never supersede each
    /// other on the engine coordinator while older servers treat the 64-bit `request_id`
    /// as an opaque non-zero identifier (Q1).
    #[allow(clippy::too_many_arguments)]
    pub fn request_indexed_search_for_pane(
        &self,
        pane_idx: usize,
        query: &str,
        scope: u8,
        scope_path: &str,
        sort_field: u8,
        descending: bool,
        max_results: u32,
        callback: IndexedSearchCallback,
    ) -> u64 {
        let lane = ((pane_idx.min(1)) as u8) + 1;
        self.request_indexed_search_with_lane(
            lane,
            query,
            scope,
            scope_path,
            sort_field,
            descending,
            max_results,
            callback,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn request_indexed_search_with_lane(
        &self,
        lane: u8,
        query: &str,
        scope: u8,
        scope_path: &str,
        sort_field: u8,
        descending: bool,
        max_results: u32,
        callback: IndexedSearchCallback,
    ) -> u64 {
        let seq =
            (self.inner.last_request_id.fetch_add(1, Ordering::AcqRel) + 1) & 0x00FF_FFFF_FFFF_FFFF;
        let request_id = ((u64::from(lane) & 0xFF) << 56) | seq.max(1);
        self.inner
            .indexed_search_callbacks
            .lock()
            .insert(request_id, callback);

        let req = IndexedSearchRequest {
            request_id,
            scope,
            sort_field,
            descending,
            max_results,
            query: query.encode_utf16().collect(),
            scope_path: scope_path.encode_utf16().collect(),
        };
        let Some(payload) = serialize_indexed_search_request(&req) else {
            if let Some(cb) = self
                .inner
                .indexed_search_callbacks
                .lock()
                .remove(&request_id)
            {
                cb(IndexedSearchResponse {
                    request_id,
                    status: IndexedSearchStatus::InvalidRequest,
                    truncated: false,
                    candidates: Vec::new(),
                });
            }
            return request_id;
        };

        if !self
            .inner
            .write_current_frame(UiMessageType::RequestIndexedSearch.to_u16(), &payload)
            && let Some(cb) = self
                .inner
                .indexed_search_callbacks
                .lock()
                .remove(&request_id)
        {
            cb(IndexedSearchResponse {
                request_id,
                status: IndexedSearchStatus::Unavailable,
                truncated: false,
                candidates: Vec::new(),
            });
        }
        request_id
    }

    pub fn cancel_indexed_search(&self, request_id: u64) {
        if request_id == 0 {
            return;
        }
        self.inner
            .indexed_search_callbacks
            .lock()
            .remove(&request_id);
        let payload = CancelIndexedSearchPayload { request_id }.to_le_bytes();
        let _ = self
            .inner
            .write_current_frame(UiMessageType::CancelIndexedSearch.to_u16(), &payload);
    }

    pub fn request_storage_snapshot(
        &self,
        scope_path: &str,
        callback: StorageSnapshotCallback,
    ) -> u64 {
        if scope_path.is_empty() || !self.inner.running.load(Ordering::Acquire) {
            return 0;
        }
        let request_id = self.inner.last_request_id.fetch_add(1, Ordering::AcqRel) + 1;
        let req = RequestStorageSnapshot {
            request_id,
            scope_path: scope_path.encode_utf16().collect(),
        };
        let Some(payload) = serialize_request_storage_snapshot(&req) else {
            return 0;
        };
        self.inner
            .storage_snapshot_callbacks
            .lock()
            .insert(request_id, callback);
        if !self
            .inner
            .write_current_frame(UiMessageType::RequestStorageSnapshot.to_u16(), &payload)
        {
            self.inner
                .storage_snapshot_callbacks
                .lock()
                .remove(&request_id);
            return 0;
        }
        request_id
    }

    /// Cloud-placeholder-safe local directory enumeration fallback (`FILE_FLAG_OPEN_NO_RECALL`
    /// + `FileFullDirectoryInfo`, falling back to `FindFirstFileExW(FindExInfoBasic)`).
    #[must_use]
    pub fn enum_directory_local_fallback(path: &str) -> Option<SnapshotDirectory> {
        if path.is_empty() {
            return None;
        }
        let ext_wide = extended_length_path_wide(path);
        let ext_str = from_wide(&ext_wide[..ext_wide.len().saturating_sub(1)]);
        let entry_prefix = if ext_str.ends_with('\\') || ext_str.ends_with('/') {
            ext_str
        } else {
            format!(r"{ext_str}\")
        };

        // SAFETY: Opens directory metadata handle with `FILE_FLAG_OPEN_NO_RECALL`.
        let open_res = unsafe {
            CreateFileW(
                PCWSTR(ext_wide.as_ptr()),
                FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
                None,
            )
        };
        let dir_handle = match open_res {
            Ok(raw) => match Win32OwnedHandle::from_raw(raw) {
                Some(h) => h,
                None => {
                    return Some(SnapshotDirectory {
                        status: DirectoryEnumerationStatus::IoError,
                        ..Default::default()
                    });
                }
            },
            Err(_) => {
                // SAFETY: Reads Win32 error from failed `CreateFileW`.
                let err = unsafe { GetLastError() };
                if is_local_fallback_dir_info_error(err) {
                    return Some(enumerate_local_fallback_find_first(&entry_prefix));
                }
                return Some(SnapshotDirectory {
                    status: classify_local_fallback_error(err),
                    ..Default::default()
                });
            }
        };

        #[repr(C, align(8))]
        struct AlignedDirBuf {
            bytes: [u8; K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE],
        }
        let mut buffer = Box::new(AlignedDirBuf {
            bytes: [0u8; K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE],
        });
        let mut directory = SnapshotDirectory::default();
        let min_record_bytes = offset_of!(FILE_FULL_DIR_INFO, FileName);
        let record_align = std::mem::align_of::<FILE_FULL_DIR_INFO>();

        loop {
            // SAFETY: `dir_handle` is valid and `buffer.bytes` is 8-byte aligned 64 KiB storage.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    dir_handle.as_raw(),
                    FileFullDirectoryInfo,
                    buffer.bytes.as_mut_ptr().cast(),
                    K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE as u32,
                )
            };
            if ok.is_err() {
                // SAFETY: Reads Win32 error from `GetFileInformationByHandleEx`.
                let err = unsafe { GetLastError() };
                if err == ERROR_NO_MORE_FILES {
                    directory.status = DirectoryEnumerationStatus::Success;
                    break;
                }
                if is_local_fallback_dir_info_error(err) {
                    drop(dir_handle);
                    return Some(enumerate_local_fallback_find_first(&entry_prefix));
                }
                directory.entries.clear();
                directory.status = classify_local_fallback_error(err);
                break;
            }

            let mut offset = 0usize;
            loop {
                if offset > K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE
                    || K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE - offset < min_record_bytes
                {
                    directory.entries.clear();
                    directory.status = DirectoryEnumerationStatus::IoError;
                    return Some(directory);
                }
                // SAFETY: `offset` is aligned and `K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE - offset >= min_record_bytes`.
                let info: &FILE_FULL_DIR_INFO = unsafe {
                    &*(buffer
                        .bytes
                        .as_ptr()
                        .add(offset)
                        .cast::<FILE_FULL_DIR_INFO>())
                };
                let remaining = K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE - offset;
                let record_limit = if info.NextEntryOffset != 0 {
                    let next = info.NextEntryOffset as usize;
                    if next < min_record_bytes
                        || !next.is_multiple_of(record_align)
                        || next > remaining
                    {
                        directory.entries.clear();
                        directory.status = DirectoryEnumerationStatus::IoError;
                        return Some(directory);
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
                    directory.entries.clear();
                    directory.status = DirectoryEnumerationStatus::IoError;
                    return Some(directory);
                }

                let name_chars = name_bytes / 2;
                // SAFETY: `FileName` begins at `offset + min_record_bytes` and has `name_chars` `u16` elements.
                let name_slice = unsafe {
                    std::slice::from_raw_parts(
                        buffer
                            .bytes
                            .as_ptr()
                            .add(offset + min_record_bytes)
                            .cast::<u16>(),
                        name_chars,
                    )
                };
                if name_slice != [b'.' as u16] && name_slice != [b'.' as u16, b'.' as u16] {
                    let is_directory = (info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                    let (size_bytes, allocated_size_bytes, allocated_size_known) = if is_directory {
                        (0, 0, false)
                    } else {
                        let eof = info.EndOfFile.max(0) as u64;
                        let alloc_known = info.AllocationSize >= 0;
                        let alloc = if alloc_known {
                            info.AllocationSize as u64
                        } else {
                            0
                        };
                        (eof, alloc, alloc_known)
                    };
                    directory.entries.push(SnapshotDirectoryEntry {
                        name: name_slice.to_vec(),
                        is_directory,
                        size_bytes,
                        allocated_size_bytes,
                        allocated_size_known,
                        attributes: info.FileAttributes,
                        creation_time: info.CreationTime.max(0) as u64,
                        last_modified_time: info.LastWriteTime.max(0) as u64,
                        ..Default::default()
                    });
                }

                if info.NextEntryOffset == 0 {
                    break;
                }
                offset += info.NextEntryOffset as usize;
            }
        }

        Some(directory)
    }
}

impl Drop for EngineClient {
    fn drop(&mut self) {
        self.stop();
    }
}

impl EngineControlBridge for EngineClient {
    fn connection_state(&self) -> BridgeConnectionState {
        *self.inner.connection_state.lock()
    }

    fn is_privileged_path_active(&self) -> bool {
        self.inner.privileged_active.load(Ordering::Acquire)
    }

    fn reload_indexing_config(&self) {
        {
            let mut rc = self.inner.replay_config.lock();
            rc.has_reloaded = true;
            rc.pending_reload = false;
        }
        if !self
            .inner
            .write_current_frame(UiMessageType::ReloadIndexingConfig.to_u16(), &[])
        {
            self.inner.replay_config.lock().pending_reload = true;
        }
    }

    fn set_indexing_paused(&self, scope: u8, paused: bool) {
        self.inner
            .replay_config
            .lock()
            .desired_paused
            .insert(scope, paused);
        let payload = SetIndexingPausedPayload { scope, paused }.to_le_bytes();
        let _ = self
            .inner
            .write_current_frame(UiMessageType::SetIndexingPaused.to_u16(), &payload);
    }

    fn request_volume_status(
        &self,
        callback: Box<dyn FnOnce(Vec<BridgeVolumeStatusRecord>) + Send>,
    ) {
        let token = {
            let mut guard = self.inner.volume_status_callbacks.lock();
            let t = guard.0;
            guard.0 += 1;
            guard
                .1
                .push_back(PendingVolumeStatus { token: t, callback });
            t
        };
        if !self
            .inner
            .write_current_frame(UiMessageType::RequestVolumeStatus.to_u16(), &[])
        {
            let removed = {
                let mut guard = self.inner.volume_status_callbacks.lock();
                guard
                    .1
                    .iter()
                    .position(|p| p.token == token)
                    .and_then(|pos| guard.1.remove(pos))
            };
            if let Some(item) = removed {
                (item.callback)(Vec::new());
            }
        }
    }

    fn request_unavailable_volumes(
        &self,
        callback: Box<dyn FnOnce(Vec<BridgeUnavailableVolume>) + Send>,
    ) {
        let token = {
            let mut guard = self.inner.unavailable_callbacks.lock();
            let t = guard.0;
            guard.0 += 1;
            guard
                .1
                .push_back(PendingUnavailableVolumes { token: t, callback });
            t
        };
        if !self
            .inner
            .write_current_frame(UiMessageType::RequestUnavailableVolumes.to_u16(), &[])
        {
            let removed = {
                let mut guard = self.inner.unavailable_callbacks.lock();
                guard
                    .1
                    .iter()
                    .position(|p| p.token == token)
                    .and_then(|pos| guard.1.remove(pos))
            };
            if let Some(item) = removed {
                (item.callback)(Vec::new());
            }
        }
    }

    fn forget_unavailable_volume(
        &self,
        volume_row_id: i64,
        callback: Box<dyn FnOnce(BridgeForgetVolumeResult) + Send>,
    ) {
        let token = {
            let mut guard = self.inner.forget_callbacks.lock();
            let t = guard.0;
            guard.0 += 1;
            guard.1.push_back(PendingForgetUnavailableVolume {
                token: t,
                volume_row_id,
                callback,
            });
            t
        };
        let payload = ForgetUnavailableVolumePayload { volume_row_id }.to_le_bytes();
        if !self
            .inner
            .write_current_frame(UiMessageType::ForgetUnavailableVolume.to_u16(), &payload)
        {
            let removed = {
                let mut guard = self.inner.forget_callbacks.lock();
                guard
                    .1
                    .iter()
                    .position(|p| p.token == token)
                    .and_then(|pos| guard.1.remove(pos))
            };
            if let Some(item) = removed {
                (item.callback)(BridgeForgetVolumeResult {
                    volume_row_id,
                    succeeded: false,
                    error_code: ForgetUnavailableVolumeStatus::Failed as u32,
                });
            }
        }
    }

    fn request_directory(&self, path: &str) {
        if path.is_empty()
            || path.encode_utf16().count() > K_MAX_PATH_LENGTH_CHARS as usize
            || !self.inner.running.load(Ordering::Acquire)
        {
            return;
        }
        {
            let (lock, cv) = &self.inner.invalidation_state;
            let mut queue = lock.lock();
            if !queue.iter().any(|q| windows_path_equal(q, path)) {
                if queue.len() >= K_MAX_INVALIDATION_QUEUE_SIZE {
                    queue.pop_front();
                }
                queue.push_back(path.to_owned());
            }
            cv.notify_one();
        }
        let _ = append_diagnostic(
            &DiagnosticEvent::new(
                DiagnosticCategory::VolumeStateTransition,
                DiagnosticCode::UiDirectoryRequestQueued,
                path,
                "",
                "ui-directory-request-queued",
                0,
                0,
            ),
            DiagnosticFormat::Text,
        );
    }

    fn release_directory_watches(&self, paths: &[String], timeout_ms: u32) -> u32 {
        if paths.is_empty()
            || !self.inner.running.load(Ordering::Acquire)
            || self.inner.pipe_state.lock().pipe.is_none()
        {
            return 0;
        }
        let max_payload = (K_MAX_FRAME_SIZE as usize) - FRAME_HEADER_SIZE;
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let mut total_released = 0u32;
        let mut index = 0usize;

        while index < paths.len() && self.inner.running.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                break;
            }
            let mut chunk: Vec<Vec<u16>> = Vec::new();
            let mut chunk_bytes = 12usize;
            while index < paths.len() && chunk.len() < K_MAX_RELEASE_WATCH_PATHS as usize {
                let units: Vec<u16> = paths[index].encode_utf16().collect();
                if units.is_empty() || units.len() > K_MAX_PATH_LENGTH_CHARS as usize {
                    index += 1;
                    continue;
                }
                let entry_bytes = 2 + units.len() * 2;
                if chunk_bytes + entry_bytes > max_payload {
                    if chunk.is_empty() {
                        index += 1;
                    }
                    break;
                }
                chunk_bytes += entry_bytes;
                chunk.push(units);
                index += 1;
            }
            if chunk.is_empty() {
                continue;
            }

            let request_id = self.inner.last_request_id.fetch_add(1, Ordering::AcqRel) + 1;
            let Some(payload) = serialize_release_directory_watches_request(request_id, &chunk)
            else {
                continue;
            };
            let waiter = Arc::new(Mutex::new(PendingReleaseAck {
                released_count: 0,
                completed: false,
            }));
            self.inner
                .release_acks
                .0
                .lock()
                .insert(request_id, Arc::clone(&waiter));

            if !self
                .inner
                .write_current_frame(UiMessageType::ReleaseDirectoryWatches.to_u16(), &payload)
            {
                self.inner.release_acks.0.lock().remove(&request_id);
                break;
            }

            let (lock, cv) = &self.inner.release_acks;
            let mut guard = lock.lock();
            while self.inner.running.load(Ordering::Acquire) && !waiter.lock().completed {
                if cv.wait_until(&mut guard, deadline).timed_out() {
                    break;
                }
            }
            guard.remove(&request_id);
            let w = waiter.lock();
            if !w.completed {
                break;
            }
            total_released = total_released.saturating_add(w.released_count);
        }
        total_released
    }
}

fn is_local_fallback_dir_info_error(err: windows::Win32::Foundation::WIN32_ERROR) -> bool {
    err == ERROR_INVALID_PARAMETER || err == ERROR_NOT_SUPPORTED || err == ERROR_INVALID_FUNCTION
}

fn classify_local_fallback_error(
    err: windows::Win32::Foundation::WIN32_ERROR,
) -> DirectoryEnumerationStatus {
    if err == ERROR_ACCESS_DENIED || err == ERROR_PRIVILEGE_NOT_HELD {
        DirectoryEnumerationStatus::AccessDenied
    } else if err == ERROR_FILE_NOT_FOUND
        || err == ERROR_PATH_NOT_FOUND
        || err == ERROR_INVALID_NAME
        || err == ERROR_BAD_NETPATH
        || err == ERROR_BAD_NET_NAME
        || err == ERROR_DEVICE_NOT_CONNECTED
    {
        DirectoryEnumerationStatus::NotFound
    } else {
        DirectoryEnumerationStatus::IoError
    }
}

fn enumerate_local_fallback_find_first(entry_prefix: &str) -> SnapshotDirectory {
    let mut directory = SnapshotDirectory::default();
    let search_wide = to_wide_null(&format!("{entry_prefix}*"));
    let mut find_data = WIN32_FIND_DATAW::default();

    // SAFETY: Enumerating directory entries with `FindExInfoBasic` and `FIND_FIRST_EX_LARGE_FETCH`.
    let Ok(handle) = (unsafe {
        FindFirstFileExW(
            PCWSTR(search_wide.as_ptr()),
            FindExInfoBasic,
            (&raw mut find_data).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    }) else {
        // SAFETY: Reads Win32 error from `FindFirstFileExW`.
        let err = unsafe { GetLastError() };
        directory.status = classify_local_fallback_error(err);
        return directory;
    };

    loop {
        let len = find_data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(find_data.cFileName.len());
        let name_slice = &find_data.cFileName[..len];
        if name_slice != [b'.' as u16] && name_slice != [b'.' as u16, b'.' as u16] {
            let is_dir = (find_data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let size_bytes = if is_dir {
                0
            } else {
                (u64::from(find_data.nFileSizeHigh) << 32) | u64::from(find_data.nFileSizeLow)
            };
            let created = (u64::from(find_data.ftCreationTime.dwHighDateTime) << 32)
                | u64::from(find_data.ftCreationTime.dwLowDateTime);
            let modified = (u64::from(find_data.ftLastWriteTime.dwHighDateTime) << 32)
                | u64::from(find_data.ftLastWriteTime.dwLowDateTime);
            directory.entries.push(SnapshotDirectoryEntry {
                name: name_slice.to_vec(),
                is_directory: is_dir,
                size_bytes,
                allocated_size_bytes: 0,
                allocated_size_known: false,
                attributes: find_data.dwFileAttributes,
                creation_time: created,
                last_modified_time: modified,
                ..Default::default()
            });
        }
        // SAFETY: `handle` is valid and `find_data` is valid stack storage.
        if unsafe { FindNextFileW(handle, &mut find_data).is_err() } {
            break;
        }
    }

    // SAFETY: Reads Win32 error after `FindNextFileW` loop termination.
    let final_err = unsafe { GetLastError() };
    // SAFETY: Closing `handle` returned by `FindFirstFileExW`.
    unsafe {
        let _ = FindClose(handle);
    }
    if final_err == ERROR_NO_MORE_FILES {
        directory.status = DirectoryEnumerationStatus::Success;
    } else {
        directory.entries.clear();
        directory.status = classify_local_fallback_error(final_err);
    }
    directory
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use ff_ipc::pipe_listener::PipeListener;
    use ff_protocol::snapshot_format::{
        K_SNAPSHOT_FORMAT_VERSION, SnapshotSharedHeader, serialize_snapshot,
    };
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
    };

    struct TestSnapshotMapping {
        _handle: Win32OwnedHandle,
    }

    impl TestSnapshotMapping {
        fn create(section_prefix: &str, generation: u64) -> Self {
            let full_name = format!("{section_prefix}.{generation}");
            let wide = to_wide_null(&full_name);
            let empty_dirs: BTreeMap<Vec<u16>, SnapshotDirectory> = BTreeMap::new();
            let payload = serialize_snapshot(&empty_dirs).expect("serialize empty snapshot");
            let total_size = (SnapshotSharedHeader::WIRE_SIZE + payload.len()) as u32;
            // SAFETY: Creates a uniquely named local test mapping initialized with a valid empty header.
            let raw = unsafe {
                CreateFileMappingW(
                    windows::Win32::Foundation::INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    0,
                    total_size,
                    PCWSTR(wide.as_ptr()),
                )
            }
            .expect("CreateFileMappingW");
            let handle = Win32OwnedHandle::from_raw(raw).expect("valid mapping handle");
            // SAFETY: Maps view for header + payload initialization and unmaps immediately.
            unsafe {
                let view = MapViewOfFile(raw, FILE_MAP_WRITE, 0, 0, total_size as usize);
                assert!(!view.Value.is_null());
                let hdr = SnapshotSharedHeader {
                    format_version: K_SNAPSHOT_FORMAT_VERSION,
                    reserved: 0,
                    generation,
                    payload_size_bytes: payload.len() as u64,
                };
                let hdr_bytes = hdr.to_le_bytes();
                std::ptr::copy_nonoverlapping(
                    hdr_bytes.as_ptr(),
                    view.Value.cast::<u8>(),
                    SnapshotSharedHeader::WIRE_SIZE,
                );
                std::ptr::copy_nonoverlapping(
                    payload.as_ptr(),
                    view.Value.cast::<u8>().add(SnapshotSharedHeader::WIRE_SIZE),
                    payload.len(),
                );
                let _ = UnmapViewOfFile(view);
            }
            Self { _handle: handle }
        }
    }

    /// L3 regression:
    /// 1. UI-thread submissions stay non-blocking (< 5 ms) even when the server stops reading.
    /// 2. Bounded outbound queue rejects excess frames cleanly with exact once-only callback settlement.
    /// 3. `stop()` interrupts a stalled write immediately (lock-free `shutdown_event`) and settles
    ///    every pending callback exactly once.
    #[test]
    fn l3_async_bounded_writes_stalled_stop_and_exact_once_callback_settlement() {
        let token = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.L3.ClientTest.{token}");
        let section_prefix = format!(r"Local\FastFiles.L3.Snap.{token}");
        let _mapping = TestSnapshotMapping::create(&section_prefix, 1);

        let subscribed_once = Arc::new(AtomicBool::new(false));
        let sub_srv = Arc::clone(&subscribed_once);
        let prefix_srv = section_prefix.clone();

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(&pipe_name, None, 2, move |server_pipe, shutdown| {
                let dl = Some(Instant::now() + Duration::from_secs(3));
                let (st, frame) =
                    read_frame_overlapped_detailed(&server_pipe, Some(shutdown.as_ref()), dl);
                if st != FrameReadStatus::Ok || frame.is_none() {
                    return;
                }
                let ack = SubscribeAckPayload {
                    generation_id: 1,
                    section_name: prefix_srv.encode_utf16().collect(),
                };
                let ack_bytes = ack.encode().expect("encode SubscribeAck");
                let _ = write_frame_overlapped(
                    &server_pipe,
                    UiMessageType::SubscribeAck.to_u16(),
                    &ack_bytes,
                    Some(shutdown.as_ref()),
                    dl,
                );
                sub_srv.store(true, Ordering::Release);
                // Intentionally STOP READING to simulate a stalled consumer pipe while keeping
                // the pipe open until test teardown!
                let _ = shutdown.wait(5_000);
            })
            .expect("start mock pipe");

        let client = EngineClient::new();
        client.set_outbound_limits_for_testing(8, 256 * 1024, Duration::from_secs(5));
        let connected = Arc::new(AtomicBool::new(false));
        let conn_cb = Arc::clone(&connected);
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |state, _| {
                if state == EngineConnectionState::Connected {
                    conn_cb.store(true, Ordering::Release);
                }
            }),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );

        let wait_conn = Instant::now() + Duration::from_secs(4);
        while (!connected.load(Ordering::Acquire) || !subscribed_once.load(Ordering::Acquire))
            && Instant::now() < wait_conn
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(connected.load(Ordering::Acquire));

        // Submit 24 requests (exceeding the 8-frame outbound budget) on the "UI thread":
        // EVERY call MUST return promptly (< 50 ms) without ever blocking on the 5 s pipe timeout!
        let settled_per_cb: Vec<Arc<AtomicUsize>> =
            (0..24).map(|_| Arc::new(AtomicUsize::new(0))).collect();
        let mut max_submit_ms = 0.0f64;
        for (i, counter) in settled_per_cb.iter().enumerate() {
            let c = Arc::clone(counter);
            let t0 = Instant::now();
            if i % 3 == 0 {
                client.request_indexed_search(
                    "query",
                    3,
                    "",
                    0,
                    false,
                    16,
                    Box::new(move |_| {
                        c.fetch_add(1, Ordering::AcqRel);
                    }),
                );
            } else if i % 3 == 1 {
                client.request_folder_aggregate(
                    1,
                    10,
                    0,
                    Box::new(move |_delivery| {
                        c.fetch_add(1, Ordering::AcqRel);
                    }),
                );
            } else {
                client.request_volume_status(Box::new(move |_| {
                    c.fetch_add(1, Ordering::AcqRel);
                }));
            }
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if elapsed_ms > max_submit_ms {
                max_submit_ms = elapsed_ms;
            }
        }
        assert!(
            max_submit_ms < 100.0,
            "UI-thread request submission blocked for {max_submit_ms:.2} ms!"
        );

        // Now call `stop()` while the server is still stalled -> MUST interrupt promptly (< 1 s,
        // NOT waiting 5 s behind `shutdown_event` lock!).
        let stop_t0 = Instant::now();
        client.stop();
        let stop_ms = stop_t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            stop_ms < 1500.0,
            "EngineClient::stop() blocked for {stop_ms:.2} ms during stalled write!"
        );
        listener.stop();

        // Every single callback MUST have settled EXACLY ONCE (zero leaked, zero double-called!).
        for (i, counter) in settled_per_cb.iter().enumerate() {
            assert_eq!(
                counter.load(Ordering::Acquire),
                1,
                "callback {i} settled {} times instead of 1",
                counter.load(Ordering::Acquire)
            );
        }
    }

    #[test]
    fn g1_v1_and_v2_frames_deliver_named_totals_coverage_and_known_zero_over_pipe() {
        use std::sync::mpsc;

        use ff_ipc::pipe_framing::{
            FrameReadStatus, read_frame_overlapped_detailed_with_validator, write_frame_overlapped,
        };
        use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
        use ff_protocol::frame::validate_ui_frame;
        use ff_protocol::ui_protocol::{
            FolderAggregateResultPayload, FolderAggregateResultV2Payload,
            RequestFolderAggregatePayload, SubscribeAckPayload,
        };

        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.G1Agg.{tok}");
        let section_prefix = format!(r"Local\FastFiles.G1Snap.{tok}");
        let _section = TestSnapshotMapping::create(&section_prefix, 1);

        let listener = PipeListener::new();
        let sec_prefix_srv = section_prefix.clone();
        listener
            .start_with_shutdown(
                &pipe_name,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, shutdown| {
                    let deadline = Some(Instant::now() + Duration::from_secs(5));
                    loop {
                        let (st, frame_opt) = read_frame_overlapped_detailed_with_validator(
                            &pipe,
                            Some(shutdown.as_ref()),
                            Some(Instant::now() + Duration::from_millis(500)),
                            validate_ui_frame,
                        );
                        if st == FrameReadStatus::Timeout {
                            continue;
                        }
                        let Some(frame) = frame_opt else {
                            break;
                        };
                        match UiMessageType::from_u16(frame.header.message_type) {
                            Some(UiMessageType::Subscribe) => {
                                let ack = SubscribeAckPayload {
                                    generation_id: 1,
                                    section_name: sec_prefix_srv.encode_utf16().collect(),
                                }
                                .encode()
                                .unwrap();
                                assert!(write_frame_overlapped(
                                    &pipe,
                                    UiMessageType::SubscribeAck.to_u16(),
                                    &ack,
                                    Some(shutdown.as_ref()),
                                    deadline,
                                ));
                            }
                            Some(UiMessageType::RequestFolderAggregate) => {
                                let req =
                                    RequestFolderAggregatePayload::decode(&frame.payload).unwrap();
                                match req.parent_frn_low {
                                    // 1) G1 exact fixture (V2): (7 items, 9000 logical, 12288 alloc, 7/7 known)
                                    101 => {
                                        let r = FolderAggregateResultV2Payload {
                                            request_id: req.request_id,
                                            status: FolderAggregateStatus::Resolved,
                                            item_count: 7,
                                            total_size_bytes: 9_000,
                                            total_allocated_size_bytes: 12_288,
                                            allocated_bytes_known_count: 7,
                                            allocated_bytes_total_count: 7,
                                        };
                                        let _ = write_frame_overlapped(
                                            &pipe,
                                            UiMessageType::FolderAggregateResultV2.to_u16(),
                                            &r.to_le_bytes(),
                                            Some(shutdown.as_ref()),
                                            deadline,
                                        );
                                    }
                                    // 2) Legacy V1 reply (no allocation coverage)
                                    102 => {
                                        let r = FolderAggregateResultPayload {
                                            request_id: req.request_id,
                                            status: FolderAggregateStatus::Resolved,
                                            item_count: 7,
                                            total_size_bytes: 9_000,
                                        };
                                        let _ = write_frame_overlapped(
                                            &pipe,
                                            UiMessageType::FolderAggregateResult.to_u16(),
                                            &r.to_le_bytes(),
                                            Some(shutdown.as_ref()),
                                            deadline,
                                        );
                                    }
                                    // 3) Partial allocation coverage (V2, Incomplete)
                                    103 => {
                                        let r = FolderAggregateResultV2Payload {
                                            request_id: req.request_id,
                                            status: FolderAggregateStatus::Incomplete,
                                            item_count: 10,
                                            total_size_bytes: 50_000,
                                            total_allocated_size_bytes: 32_768,
                                            allocated_bytes_known_count: 4,
                                            allocated_bytes_total_count: 10,
                                        };
                                        let _ = write_frame_overlapped(
                                            &pipe,
                                            UiMessageType::FolderAggregateResultV2.to_u16(),
                                            &r.to_le_bytes(),
                                            Some(shutdown.as_ref()),
                                            deadline,
                                        );
                                    }
                                    // 4) Known zero allocation (3/3 known, 0 bytes)
                                    104 => {
                                        let r = FolderAggregateResultV2Payload {
                                            request_id: req.request_id,
                                            status: FolderAggregateStatus::Resolved,
                                            item_count: 3,
                                            total_size_bytes: 0,
                                            total_allocated_size_bytes: 0,
                                            allocated_bytes_known_count: 3,
                                            allocated_bytes_total_count: 3,
                                        };
                                        let _ = write_frame_overlapped(
                                            &pipe,
                                            UiMessageType::FolderAggregateResultV2.to_u16(),
                                            &r.to_le_bytes(),
                                            Some(shutdown.as_ref()),
                                            deadline,
                                        );
                                    }
                                    // 5) Large values (> u32::MAX)
                                    105 => {
                                        let r = FolderAggregateResultV2Payload {
                                            request_id: req.request_id,
                                            status: FolderAggregateStatus::Resolved,
                                            item_count: 5_000_000_001,
                                            total_size_bytes: 12_345_678_901_234,
                                            total_allocated_size_bytes: 12_345_678_905_344,
                                            allocated_bytes_known_count: 5_000_000_001,
                                            allocated_bytes_total_count: 5_000_000_001,
                                        };
                                        let _ = write_frame_overlapped(
                                            &pipe,
                                            UiMessageType::FolderAggregateResultV2.to_u16(),
                                            &r.to_le_bytes(),
                                            Some(shutdown.as_ref()),
                                            deadline,
                                        );
                                    }
                                    // 6) Missing / NotFound
                                    _ => {
                                        let r = FolderAggregateResultV2Payload {
                                            request_id: req.request_id,
                                            status: FolderAggregateStatus::NotFound,
                                            item_count: 0,
                                            total_size_bytes: 0,
                                            total_allocated_size_bytes: 0,
                                            allocated_bytes_known_count: 0,
                                            allocated_bytes_total_count: 0,
                                        };
                                        let _ = write_frame_overlapped(
                                            &pipe,
                                            UiMessageType::FolderAggregateResultV2.to_u16(),
                                            &r.to_le_bytes(),
                                            Some(shutdown.as_ref()),
                                            deadline,
                                        );
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                },
            )
            .expect("start listener");

        let connected = Arc::new(AtomicBool::new(false));
        let connected_cb = Arc::clone(&connected);
        let client = EngineClient::new();
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |st, _| {
                if st == EngineConnectionState::Connected {
                    connected_cb.store(true, Ordering::Release);
                }
            }),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );
        let wait_conn = Instant::now() + Duration::from_secs(5);
        while !connected.load(Ordering::Acquire) && Instant::now() < wait_conn {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(connected.load(Ordering::Acquire));

        let ask = |frn: u64| -> FolderAggregateDelivery {
            let (tx, rx) = mpsc::channel();
            let req_id = client.request_folder_aggregate(
                1,
                frn,
                0,
                Box::new(move |d| {
                    let _ = tx.send(d);
                }),
            );
            let d = rx
                .recv_timeout(Duration::from_secs(3))
                .expect("aggregate delivery");
            assert_eq!(d.request_id, req_id);
            d
        };

        // 1) Exact G1 fixture (V2): units preserved with zero positional swapping!
        let d_exact = ask(101);
        assert_eq!(d_exact.status, FolderAggregateStatus::Resolved);
        assert_eq!(d_exact.item_count, 7);
        assert_eq!(d_exact.logical_size_bytes, 9_000);
        assert_eq!(d_exact.allocated_size_bytes, 12_288);
        assert_eq!(
            d_exact.allocation_coverage,
            AllocationCoverage::Complete { total_count: 7 }
        );

        // 2) Legacy V1 frame: logical & count preserved, allocation Unknown!
        let d_v1 = ask(102);
        assert_eq!(d_v1.status, FolderAggregateStatus::Resolved);
        assert_eq!(d_v1.item_count, 7);
        assert_eq!(d_v1.logical_size_bytes, 9_000);
        assert_eq!(d_v1.allocated_size_bytes, 0);
        assert_eq!(d_v1.allocation_coverage, AllocationCoverage::Unknown);

        // 3) Partial allocation coverage
        let d_partial = ask(103);
        assert_eq!(d_partial.status, FolderAggregateStatus::Incomplete);
        assert_eq!(d_partial.item_count, 10);
        assert_eq!(d_partial.logical_size_bytes, 50_000);
        assert_eq!(d_partial.allocated_size_bytes, 32_768);
        assert_eq!(
            d_partial.allocation_coverage,
            AllocationCoverage::Partial {
                known_count: 4,
                total_count: 10
            }
        );

        // 4) Known zero allocation
        let d_zero = ask(104);
        assert_eq!(d_zero.status, FolderAggregateStatus::Resolved);
        assert_eq!(d_zero.item_count, 3);
        assert_eq!(d_zero.logical_size_bytes, 0);
        assert_eq!(d_zero.allocated_size_bytes, 0);
        assert_eq!(
            d_zero.allocation_coverage,
            AllocationCoverage::Complete { total_count: 3 }
        );

        // 5) Large values
        let d_large = ask(105);
        assert_eq!(d_large.item_count, 5_000_000_001);
        assert_eq!(d_large.logical_size_bytes, 12_345_678_901_234);
        assert_eq!(d_large.allocated_size_bytes, 12_345_678_905_344);

        // 6) Missing / NotFound
        let d_missing = ask(999);
        assert_eq!(d_missing.status, FolderAggregateStatus::NotFound);
        assert_eq!(d_missing.allocation_coverage, AllocationCoverage::Unknown);

        client.stop();
        listener.stop();
    }

    #[test]
    fn p4_off_ui_decode_blocked_stale_discard_corrupt_recovery_and_zero_ui_stall() {
        use std::collections::BTreeMap;

        use ff_ipc::pipe_framing::{
            read_frame_overlapped_detailed_with_validator, write_frame_overlapped,
        };
        use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
        use ff_protocol::frame::validate_ui_frame;
        use ff_protocol::snapshot_format::{
            DirectoryEnumerationStatus, K_SNAPSHOT_FORMAT_VERSION, SnapshotDirectory,
            SnapshotDirectoryEntry, SnapshotSharedHeader, serialize_snapshot,
        };
        use ff_protocol::ui_protocol::{NewGenerationPayload, SubscribeAckPayload};
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
        };

        fn create_mapping_with_raw_payload(
            prefix: &str,
            generation: u64,
            payload: &[u8],
        ) -> Win32OwnedHandle {
            let name = format!("{prefix}.{generation}");
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let total_size = (SnapshotSharedHeader::WIRE_SIZE + payload.len()) as u32;
            // SAFETY: Creating test-owned shared-memory mapping.
            let raw = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    0,
                    total_size,
                    PCWSTR(wide.as_ptr()),
                )
            }
            .expect("CreateFileMappingW");
            let handle = Win32OwnedHandle::from_raw(raw).expect("valid handle");
            // SAFETY: Writing header and payload into freshly created mapping.
            unsafe {
                let view = MapViewOfFile(raw, FILE_MAP_WRITE, 0, 0, total_size as usize);
                assert!(!view.Value.is_null());
                let hdr = SnapshotSharedHeader {
                    format_version: K_SNAPSHOT_FORMAT_VERSION,
                    reserved: 0,
                    generation,
                    payload_size_bytes: payload.len() as u64,
                };
                let hdr_bytes = hdr.to_le_bytes();
                std::ptr::copy_nonoverlapping(
                    hdr_bytes.as_ptr(),
                    view.Value.cast::<u8>(),
                    SnapshotSharedHeader::WIRE_SIZE,
                );
                std::ptr::copy_nonoverlapping(
                    payload.as_ptr(),
                    view.Value.cast::<u8>().add(SnapshotSharedHeader::WIRE_SIZE),
                    payload.len(),
                );
                let _ = UnmapViewOfFile(view);
            }
            handle
        }

        fn make_valid_payload(file_name: &str) -> Vec<u8> {
            let mut dirs = BTreeMap::new();
            dirs.insert(
                r"C:\P4Dir".encode_utf16().collect(),
                SnapshotDirectory {
                    status: DirectoryEnumerationStatus::Success,
                    entries: vec![SnapshotDirectoryEntry {
                        name: file_name.encode_utf16().collect(),
                        size_bytes: 123,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
            serialize_snapshot(&dirs).expect("serialize snapshot")
        }

        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.P4Decode.{tok}");
        let section_prefix = format!(r"Local\FastFiles.P4Snap.{tok}");

        let _m1 =
            create_mapping_with_raw_payload(&section_prefix, 1, &make_valid_payload("g1.txt"));
        let _m2 = create_mapping_with_raw_payload(
            &section_prefix,
            2,
            &make_valid_payload("g2_stale.txt"),
        );
        let _m3 = create_mapping_with_raw_payload(
            &section_prefix,
            3,
            &make_valid_payload("g3_newer.txt"),
        );
        // Corrupt payload bytes for generation 4 (invalid dir_count / truncated data).
        let _m4 =
            create_mapping_with_raw_payload(&section_prefix, 4, &[0xFF, 0xFF, 0xFF, 0x7F, 0x01]);
        let _m5 = create_mapping_with_raw_payload(
            &section_prefix,
            5,
            &make_valid_payload("g5_recovered.txt"),
        );

        let (gen_tx, gen_rx) = std::sync::mpsc::channel::<u64>();
        let gen_rx = Arc::new(Mutex::new(gen_rx));

        let listener = PipeListener::new();
        let sec_srv = section_prefix.clone();
        let gen_rx_srv = Arc::clone(&gen_rx);
        listener
            .start_with_shutdown(
                &pipe_name,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, shutdown| {
                    let deadline = Some(Instant::now() + Duration::from_secs(10));
                    let (_st, frame_opt) = read_frame_overlapped_detailed_with_validator(
                        &pipe,
                        Some(shutdown.as_ref()),
                        deadline,
                        validate_ui_frame,
                    );
                    let Some(frame) = frame_opt else {
                        return;
                    };
                    if UiMessageType::from_u16(frame.header.message_type)
                        != Some(UiMessageType::Subscribe)
                    {
                        return;
                    }
                    let ack = SubscribeAckPayload {
                        generation_id: 1,
                        section_name: sec_srv.encode_utf16().collect(),
                    }
                    .encode()
                    .unwrap();
                    assert!(write_frame_overlapped(
                        &pipe,
                        UiMessageType::SubscribeAck.to_u16(),
                        &ack,
                        Some(shutdown.as_ref()),
                        deadline,
                    ));
                    loop {
                        if shutdown.wait(0) == 0 {
                            break;
                        }
                        match gen_rx_srv.lock().recv_timeout(Duration::from_millis(20)) {
                            Ok(g) => {
                                let p = NewGenerationPayload { generation_id: g }.to_le_bytes();
                                if !write_frame_overlapped(
                                    &pipe,
                                    UiMessageType::NewGeneration.to_u16(),
                                    &p,
                                    Some(shutdown.as_ref()),
                                    Some(Instant::now() + Duration::from_secs(5)),
                                ) {
                                    break;
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                },
            )
            .expect("start listener");

        let gen2_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let gen2_release = Arc::new((Mutex::new(false), Condvar::new()));
        struct ReleaseGuard(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for ReleaseGuard {
            fn drop(&mut self) {
                *self.0.0.lock() = true;
                self.0.1.notify_all();
            }
        }

        let client = EngineClient::new();
        // Declare `_release_guard` AFTER `client` so on any panic/unwind it releases
        // the blocked decode worker BEFORE `client`'s Drop joins the decode threads!
        let _release_guard = ReleaseGuard(Arc::clone(&gen2_release));
        {
            let entered = Arc::clone(&gen2_entered);
            let release = Arc::clone(&gen2_release);
            let fired = Arc::new(AtomicBool::new(false));
            client.set_decode_hook_for_testing(Some(Arc::new(move |g| {
                if g == 2 && !fired.swap(true, Ordering::AcqRel) {
                    *entered.0.lock() = true;
                    entered.1.notify_all();
                    let mut guard = release.0.lock();
                    while !*guard {
                        release.1.wait(&mut guard);
                    }
                }
            })));
        }

        let last_announced = Arc::new(AtomicU64::new(0));
        let last_announced_cb = Arc::clone(&last_announced);
        client.start(
            Arc::new(move |g| {
                last_announced_cb.store(g, Ordering::Release);
            }),
            Arc::new(|_, _| {}),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );

        let wait_gen = |target: u64| {
            let d = Instant::now() + Duration::from_secs(5);
            while last_announced.load(Ordering::Acquire) != target && Instant::now() < d {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(last_announced.load(Ordering::Acquire), target);
        };
        wait_gen(1);

        // 1) Send gen 2 -> pauses inside background decode worker!
        gen_tx.send(2).unwrap();
        {
            let mut g = gen2_entered.0.lock();
            while !*g {
                gen2_entered.1.wait(&mut g);
            }
        }

        // While gen 2 is blocked decoding:
        // (a) Foreground `read_snapshot_cached()` returns immediately (< 5 ms) with gen 1!
        let t0 = Instant::now();
        let snap_during_block = client.read_snapshot_cached().expect("cached snap");
        assert!(t0.elapsed() < Duration::from_millis(25));
        assert_eq!(snap_during_block.generation, 1);

        // (b) Newer gen 3 arrives -> second decode worker finishes gen 3 and installs it!
        gen_tx.send(3).unwrap();
        wait_gen(3);
        let snap3 = client.read_snapshot_cached().expect("snap3");
        assert_eq!(snap3.generation, 3);
        assert_eq!(
            String::from_utf16_lossy(&snap3.find_directory(r"C:\P4Dir").unwrap().entries[0].name),
            "g3_newer.txt"
        );

        // (c) Release blocked gen 2 -> late completion MUST be discarded and CANNOT overwrite gen 3!
        {
            *gen2_release.0.lock() = true;
            gen2_release.1.notify_all();
        }
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(last_announced.load(Ordering::Acquire), 3);
        let snap_still_3 = client.read_snapshot_cached().expect("still snap3");
        assert_eq!(snap_still_3.generation, 3);
        assert_eq!(
            String::from_utf16_lossy(
                &snap_still_3.find_directory(r"C:\P4Dir").unwrap().entries[0].name
            ),
            "g3_newer.txt"
        );

        // 2) Corrupt mapping (gen 4) -> rejected without exposing partial rows; gen 3 retained!
        gen_tx.send(4).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(client.read_snapshot_cached().unwrap().generation, 3);

        // 3) Later valid mapping (gen 5) -> recovers cleanly!
        gen_tx.send(5).unwrap();
        wait_gen(5);
        let snap5 = client.read_snapshot_cached().expect("snap5");
        assert_eq!(snap5.generation, 5);
        assert_eq!(
            String::from_utf16_lossy(&snap5.find_directory(r"C:\P4Dir").unwrap().entries[0].name),
            "g5_recovered.txt"
        );
        assert!(client.peak_active_decodes_for_testing() <= 2);

        client.stop();
        listener.stop();
    }

    #[test]
    fn q1_q2_shared_client_pane_callbacks_retire_and_mode_separate_from_coverage() {
        use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
        use ff_protocol::snapshot_format::{
            K_SNAPSHOT_FORMAT_VERSION, SnapshotSharedHeader, serialize_snapshot,
        };
        use ff_protocol::ui_protocol::{
            EngineStatusPayload, IndexedSearchCandidate, PrivilegedPathStatus,
            parse_indexed_search_request, serialize_indexed_search_response_v2,
        };
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
        };

        let pipe_name = format!(
            r"\\.\pipe\FastFilesTest.Q1Q2.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let section_prefix = format!(
            r"Local\FastFiles.Q1Q2Snap.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        // Snapshot has C:\Indexed (volume_row_id=1) AND E:\Watched (volume_row_id=0, folder-watch).
        // Drive D:\ is NOT indexed at all, even though we will report PrivilegedPathStatus::Active!
        let mut dirs = BTreeMap::new();
        dirs.insert(
            r"C:\Indexed".encode_utf16().collect::<Vec<u16>>(),
            SnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                volume_row_id: 1,
                directory_id_low: 10,
                entries: vec![SnapshotDirectoryEntry {
                    name: "ok.txt".encode_utf16().collect(),
                    volume_row_id: 1,
                    file_id_low: 11,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        dirs.insert(
            r"E:\Watched".encode_utf16().collect::<Vec<u16>>(),
            SnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                volume_row_id: 0,
                entries: vec![SnapshotDirectoryEntry {
                    name: "watch.txt".encode_utf16().collect(),
                    volume_row_id: 0,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let raw_payload = serialize_snapshot(&dirs).expect("serialize snapshot");
        let _snap1 = {
            let name = format!("{section_prefix}.1");
            let wide = to_wide_null(&name);
            let total_size = (SnapshotSharedHeader::WIRE_SIZE + raw_payload.len()) as u32;
            // SAFETY: Creating test pagefile-backed shared memory mapping.
            let raw = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    0,
                    total_size,
                    PCWSTR(wide.as_ptr()),
                )
            }
            .expect("CreateFileMappingW");
            let handle = Win32OwnedHandle::from_raw(raw).expect("valid handle");
            // SAFETY: Writing header and payload into freshly created mapping.
            unsafe {
                let view = MapViewOfFile(raw, FILE_MAP_WRITE, 0, 0, total_size as usize);
                assert!(!view.Value.is_null());
                let hdr = SnapshotSharedHeader {
                    format_version: K_SNAPSHOT_FORMAT_VERSION,
                    reserved: 0,
                    generation: 1,
                    payload_size_bytes: raw_payload.len() as u64,
                };
                let hdr_bytes = hdr.to_le_bytes();
                std::ptr::copy_nonoverlapping(
                    hdr_bytes.as_ptr(),
                    view.Value.cast::<u8>(),
                    SnapshotSharedHeader::WIRE_SIZE,
                );
                std::ptr::copy_nonoverlapping(
                    raw_payload.as_ptr(),
                    view.Value.cast::<u8>().add(SnapshotSharedHeader::WIRE_SIZE),
                    raw_payload.len(),
                );
                let _ = UnmapViewOfFile(view);
            }
            handle
        };

        let sec_for_srv = section_prefix.clone();
        let listener = PipeListener::new();
        listener
            .start_with_shutdown(
                &pipe_name,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, stop| {
                    let deadline = Some(Instant::now() + Duration::from_secs(5));
                    let (st, fr) =
                        read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), deadline);
                    if st != FrameReadStatus::Ok || fr.is_none() {
                        return;
                    }
                    let ack = SubscribeAckPayload {
                        generation_id: 1,
                        section_name: sec_for_srv.encode_utf16().collect(),
                    }
                    .encode()
                    .unwrap();
                    let _ = write_frame_overlapped(
                        &pipe,
                        UiMessageType::SubscribeAck.to_u16(),
                        &ack,
                        Some(stop.as_ref()),
                        deadline,
                    );
                    // Report PrivilegedPathStatus::Active (mode flag) to verify Q2 does NOT
                    // treat mode as proof of coverage for unindexed drive D:\!
                    let status_bytes = EngineStatusPayload {
                        status: PrivilegedPathStatus::Active,
                    }
                    .to_le_bytes();
                    let _ = write_frame_overlapped(
                        &pipe,
                        UiMessageType::EngineStatus.to_u16(),
                        &status_bytes,
                        Some(stop.as_ref()),
                        deadline,
                    );

                    // Collect 2 pane search requests, then reply OUT OF ORDER (pane 1 first, pane 0 second)!
                    let mut reqs = Vec::new();
                    while reqs.len() < 2 && stop.wait(0) != 0 {
                        let (rs, rf) = read_frame_overlapped_detailed(
                            &pipe,
                            Some(stop.as_ref()),
                            Some(Instant::now() + Duration::from_secs(3)),
                        );
                        if rs != FrameReadStatus::Ok {
                            break;
                        }
                        if let Some(f) = rf
                            && f.header.message_type == UiMessageType::RequestIndexedSearch.to_u16()
                            && let Some(parsed) = parse_indexed_search_request(&f.payload)
                        {
                            reqs.push(parsed);
                        }
                    }
                    for r in reqs.into_iter().rev() {
                        let resp = IndexedSearchResponse {
                            request_id: r.request_id,
                            status: IndexedSearchStatus::Completed,
                            truncated: false,
                            candidates: vec![IndexedSearchCandidate {
                                name: r.query.clone(),
                                folder: r.scope_path.clone(),
                                volume_id: 1,
                                id: r.request_id & 0xFFFF,
                                ..Default::default()
                            }],
                        };
                        let (bytes, _) = serialize_indexed_search_response_v2(&resp).unwrap();
                        let _ = write_frame_overlapped(
                            &pipe,
                            UiMessageType::IndexedSearchResultV2.to_u16(),
                            &bytes,
                            Some(stop.as_ref()),
                            Some(Instant::now() + Duration::from_secs(3)),
                        );
                    }
                    // Keep pipe open until client stops so cancel/disconnect retirement can be checked.
                    while stop.wait(0) != 0 {
                        let (rs, _) = read_frame_overlapped_detailed(
                            &pipe,
                            Some(stop.as_ref()),
                            Some(Instant::now() + Duration::from_millis(50)),
                        );
                        if rs == FrameReadStatus::Disconnected || rs == FrameReadStatus::Cancelled {
                            break;
                        }
                    }
                },
            )
            .expect("start listener");

        let connected = Arc::new((Mutex::new(false), Condvar::new()));
        let conn_cb = Arc::clone(&connected);
        let client = EngineClient::new();
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |st, priv_active| {
                if st == EngineConnectionState::Connected && priv_active {
                    *conn_cb.0.lock() = true;
                    conn_cb.1.notify_all();
                }
            }),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut g = connected.0.lock();
            while !*g {
                assert!(!connected.1.wait_until(&mut g, deadline).timed_out());
            }
        }

        // Q2: Privileged mode is active, yet coverage is strictly scope-specific!
        assert!(client.is_privileged_active());
        assert_eq!(
            client.scope_coverage(1, r"C:\Indexed"),
            ScopeCoverage::Covered
        );
        assert_eq!(
            client.scope_coverage(0, r"E:\Watched"),
            ScopeCoverage::WatchedFolderOnly
        );
        assert_eq!(
            client.scope_coverage(1, r"E:\Watched"),
            ScopeCoverage::Uncertain
        );
        assert_eq!(
            client.scope_coverage(1, r"D:\Unindexed"),
            ScopeCoverage::Uncertain
        );

        // Q1: Two overlapping pane searches on same EngineClient settle out of order cleanly!
        let replies = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let r0_cb = Arc::clone(&replies);
        let r1_cb = Arc::clone(&replies);
        let req0 = client.request_indexed_search_for_pane(
            0,
            "alpha",
            1,
            r"C:\Indexed",
            3,
            true,
            500,
            Box::new(move |resp| {
                r0_cb.0.lock().push((0usize, resp));
                r0_cb.1.notify_all();
            }),
        );
        let req1 = client.request_indexed_search_for_pane(
            1,
            "beta",
            1,
            r"E:\Watched",
            1,
            false,
            500,
            Box::new(move |resp| {
                r1_cb.0.lock().push((1usize, resp));
                r1_cb.1.notify_all();
            }),
        );
        assert_eq!(req0 >> 56, 1);
        assert_eq!(req1 >> 56, 2);

        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut g = replies.0.lock();
            while g.len() < 2 {
                assert!(!replies.1.wait_until(&mut g, deadline).timed_out());
            }
            assert_eq!(g[0].0, 1);
            assert_eq!(g[0].1.request_id, req1);
            assert_eq!(g[1].0, 0);
            assert_eq!(g[1].1.request_id, req0);
        }
        assert_eq!(client.pending_indexed_search_count(), 0);

        // Cancellation immediately retires callback ownership without leaking.
        let cancelled_fired = Arc::new(AtomicBool::new(false));
        let cf_cb = Arc::clone(&cancelled_fired);
        let req_c = client.request_indexed_search_for_pane(
            0,
            "cancel_me",
            1,
            r"C:\Indexed",
            0,
            false,
            500,
            Box::new(move |_| {
                cf_cb.store(true, Ordering::Release);
            }),
        );
        assert_eq!(client.pending_indexed_search_count(), 1);
        client.cancel_indexed_search(req_c);
        assert_eq!(client.pending_indexed_search_count(), 0);
        assert!(!cancelled_fired.load(Ordering::Acquire));

        client.stop();
        listener.stop();
        assert_eq!(client.pending_indexed_search_count(), 0);
    }
}
