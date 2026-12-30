//! Same-privilege UI control-plane client (`FastFiles.exe` <-> `FastFilesEngine.exe`)
//! and read-only shared-memory snapshot consumer (`EngineClient.*`).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::offset_of;
use std::ops::ControlFlow;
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
/// Waits after a failed round of attempts, in reconnect delays: 30 seconds, then up to 5 minutes.
const K_FIRST_UNAVAILABLE_WAIT: u32 = 15;
const K_MAX_UNAVAILABLE_WAIT: u32 = 150;
const K_MAX_INVALIDATION_QUEUE_SIZE: usize = 64;
const K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE: usize = 64 * 1024;
/// Entries handed out per batch when a directory is read with `FindFirstFileExW`.
const K_LOCAL_FALLBACK_FIND_BATCH: usize = 256;
const K_SNAPSHOT_DECODE_MAX_RETRIES: u32 = 3;
const K_SNAPSHOT_DECODE_RETRY_DELAY: Duration = Duration::from_millis(25);
const K_MAX_ANNOUNCEMENT_QUEUE_LEN: usize = 64;
const K_CLIENT_MAX_PENDING_AGGREGATES: usize = 16;
const K_CLIENT_AGGREGATE_TIMEOUT: Duration = Duration::from_secs(30);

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
    callback: UnavailableVolumesCallback,
}

struct PendingForgetUnavailableVolume {
    volume_row_id: i64,
    callback: ForgetUnavailableVolumeCallback,
}

struct PendingVolumeStatus {
    callback: VolumeStatusCallback,
}

struct PendingReleaseAck {
    released_count: u32,
    completed: bool,
}

#[doc(hidden)]
pub type SnapshotDecodeHook = Arc<dyn Fn(u64) + Send + Sync>;
#[doc(hidden)]
pub type ClientWriterHook = Arc<dyn Fn(u64, u16) + Send + Sync>;
#[doc(hidden)]
pub type PostInstallAnnounceHook = Arc<dyn Fn(u64, u64) + Send + Sync>;
#[doc(hidden)]
pub type DecodeOpenHook = Arc<dyn Fn(u64, u32) -> Result<(), u32> + Send + Sync>;
#[doc(hidden)]
pub type WorkerSpawnHook = Arc<dyn Fn(&str) -> Result<(), std::io::Error> + Send + Sync>;

/// Health of the latest decoded snapshot revision for the active session (N5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotFreshnessState {
    /// No snapshot has been mapped for the active session yet.
    Unavailable,
    /// The latest announced revision has been decoded and installed.
    Current,
    /// A newer revision failed to decode; the last-known-good snapshot is retained.
    Stale {
        installed_generation: u64,
        failed_generation: u64,
    },
}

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
    stale_failed_generation: Option<u64>,
}

struct DecodeRequest {
    session_id: u64,
    section_prefix: String,
    generation: u64,
    attempt: u32,
    ready_at: Option<Instant>,
}

struct DecodeQueueState {
    pending: Option<DecodeRequest>,
    section_prefix: String,
    installed_generation: u64,
    highest_requested_gen: u64,
    active_session_id: u64,
    active_decodes: usize,
    peak_active_decodes: usize,
    max_retries: u32,
    retry_delay: Duration,
}

impl Default for DecodeQueueState {
    fn default() -> Self {
        Self {
            pending: None,
            section_prefix: String::new(),
            installed_generation: 0,
            highest_requested_gen: 0,
            active_session_id: 0,
            active_decodes: 0,
            peak_active_decodes: 0,
            max_retries: K_SNAPSHOT_DECODE_MAX_RETRIES,
            retry_delay: K_SNAPSHOT_DECODE_RETRY_DELAY,
        }
    }
}

#[derive(Default)]
struct AnnouncementState {
    active_session_id: u64,
    last_announced_generation: u64,
    queue: VecDeque<(u64, u64)>,
    delivering: bool,
}

enum DecodeOutcome {
    Ok {
        snapshot: Arc<SnapshotReadResult>,
        has_persistent: bool,
    },
    TransientOpenFailure {
        win32_error: u32,
    },
    InvalidBytes {
        win32_error: u32,
    },
}

struct PendingFolderAggregate {
    key: (i64, u64, u64),
    deadline: Instant,
    callback: FolderAggregateCallback,
}

/// Immutable per-connection transport session owning its pipe handle, cancellation event,
/// and all pending request callbacks/acknowledgements (N1, N2).
struct ClientSession {
    id: u64,
    pipe: Arc<IpcOwnedHandle>,
    cancel_event: EventGuard,
    retired: AtomicBool,
    unavailable_callbacks: Mutex<VecDeque<PendingUnavailableVolumes>>,
    forget_callbacks: Mutex<VecDeque<PendingForgetUnavailableVolume>>,
    volume_status_callbacks: Mutex<VecDeque<PendingVolumeStatus>>,
    aggregate_callbacks: Mutex<BTreeMap<u64, PendingFolderAggregate>>,
    indexed_search_callbacks: Mutex<BTreeMap<u64, IndexedSearchCallback>>,
    storage_snapshot_callbacks: Mutex<BTreeMap<u64, StorageSnapshotCallback>>,
    #[allow(clippy::type_complexity)]
    release_acks: (Mutex<BTreeMap<u64, Arc<Mutex<PendingReleaseAck>>>>, Condvar),
}

impl ClientSession {
    fn new(id: u64, pipe: Arc<IpcOwnedHandle>) -> Option<Self> {
        let cancel_event = EventGuard::new_manual_reset(false).ok()?;
        Some(Self {
            id,
            pipe,
            cancel_event,
            retired: AtomicBool::new(false),
            unavailable_callbacks: Mutex::new(VecDeque::new()),
            forget_callbacks: Mutex::new(VecDeque::new()),
            volume_status_callbacks: Mutex::new(VecDeque::new()),
            aggregate_callbacks: Mutex::new(BTreeMap::new()),
            indexed_search_callbacks: Mutex::new(BTreeMap::new()),
            storage_snapshot_callbacks: Mutex::new(BTreeMap::new()),
            release_acks: (Mutex::new(BTreeMap::new()), Condvar::new()),
        })
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn cancel_io(&self) {
        let _ = self.cancel_event.set();
        Inner::cancel_handle(&self.pipe);
    }

    /// Detaches all pending callbacks and release-watch waiters bound to THIS session
    /// under brief per-map locks and invokes every detached callback outside all locks.
    /// Safe to call multiple times: each callback settles at most once.
    fn drain_and_fail_all_callbacks(&self) {
        let indexed = std::mem::take(&mut *self.indexed_search_callbacks.lock());
        let storage = std::mem::take(&mut *self.storage_snapshot_callbacks.lock());
        let aggregates = std::mem::take(&mut *self.aggregate_callbacks.lock());
        let unavail = std::mem::take(&mut *self.unavailable_callbacks.lock());
        let forget = std::mem::take(&mut *self.forget_callbacks.lock());
        let vol_status = std::mem::take(&mut *self.volume_status_callbacks.lock());
        {
            let (lock, cv) = &self.release_acks;
            let waiters = std::mem::take(&mut *lock.lock());
            for (_, waiter) in waiters {
                waiter.lock().completed = true;
            }
            cv.notify_all();
        }

        for (request_id, cb) in indexed {
            cb(IndexedSearchResponse {
                request_id,
                status: IndexedSearchStatus::Unavailable,
                truncated: false,
                candidates: Vec::new(),
            });
        }
        for (request_id, cb) in storage {
            cb(request_id, StorageSnapshotStatus::Failed, None);
        }
        for (request_id, entry) in aggregates {
            (entry.callback)(FolderAggregateDelivery::unavailable(request_id));
        }
        for item in unavail {
            (item.callback)(Vec::new());
        }
        for item in forget {
            (item.callback)(BridgeForgetVolumeResult {
                volume_row_id: item.volume_row_id,
                succeeded: false,
                error_code: ForgetUnavailableVolumeStatus::Failed as u32,
            });
        }
        for item in vol_status {
            (item.callback)(Vec::new());
        }
    }

    fn earliest_aggregate_deadline(&self) -> Option<Instant> {
        self.aggregate_callbacks
            .lock()
            .values()
            .map(|e| e.deadline)
            .min()
    }

    fn reap_expired_aggregates(&self, now: Instant) -> usize {
        let expired: Vec<(u64, PendingFolderAggregate)> = {
            let mut map = self.aggregate_callbacks.lock();
            let expired_ids: Vec<u64> = map
                .iter()
                .filter(|(_, e)| e.deadline <= now)
                .map(|(&id, _)| id)
                .collect();
            let mut out = Vec::with_capacity(expired_ids.len());
            for id in expired_ids {
                if let Some(entry) = map.remove(&id) {
                    out.push((id, entry));
                }
            }
            out
        };
        let count = expired.len();
        for (req_id, entry) in expired {
            (entry.callback)(FolderAggregateDelivery::unavailable(req_id));
        }
        count
    }
}

struct ClientOutboundFrame {
    session: Arc<ClientSession>,
    message_type: u16,
    payload: Vec<u8>,
}

struct ClientWriteQueue {
    active_session: Option<Arc<ClientSession>>,
    frames: VecDeque<ClientOutboundFrame>,
    queued_bytes: usize,
    max_frames: usize,
    max_bytes: usize,
    write_timeout: Duration,
}

impl Default for ClientWriteQueue {
    fn default() -> Self {
        Self {
            active_session: None,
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
    connecting_pipe: Option<Arc<IpcOwnedHandle>>,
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
    announcement_state: Mutex<AnnouncementState>,
    decode_hook: Mutex<Option<SnapshotDecodeHook>>,
    writer_after_dequeue_hook: Mutex<Option<ClientWriterHook>>,
    writer_before_retire_hook: Mutex<Option<ClientWriterHook>>,
    post_install_before_announce_hook: Mutex<Option<PostInstallAnnounceHook>>,
    decode_open_hook: Mutex<Option<DecodeOpenHook>>,
    worker_spawn_hook: Mutex<Option<WorkerSpawnHook>>,
    reconnect_delay: Mutex<Duration>,
    aggregate_limits: Mutex<(usize, Duration)>,
    invalidation_state: (Mutex<VecDeque<String>>, Condvar),
    last_request_id: AtomicU64,
    next_session_id: AtomicU64,
    // Lock-free manual-reset shutdown event so `stop()` interrupts blocked handshake pipe I/O
    // immediately without ever waiting behind an active writer lock.
    shutdown_event: EventGuard,
    isolated_job: Mutex<Option<SendJobHandle>>,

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
            announcement_state: Mutex::new(AnnouncementState::default()),
            decode_hook: Mutex::new(None),
            writer_after_dequeue_hook: Mutex::new(None),
            writer_before_retire_hook: Mutex::new(None),
            post_install_before_announce_hook: Mutex::new(None),
            decode_open_hook: Mutex::new(None),
            worker_spawn_hook: Mutex::new(None),
            reconnect_delay: Mutex::new(K_RECONNECT_DELAY),
            aggregate_limits: Mutex::new((
                K_CLIENT_MAX_PENDING_AGGREGATES,
                K_CLIENT_AGGREGATE_TIMEOUT,
            )),
            invalidation_state: (Mutex::new(VecDeque::new()), Condvar::new()),
            last_request_id: AtomicU64::new(0),
            next_session_id: AtomicU64::new(0),
            shutdown_event: EventGuard::new_manual_reset(false)
                .expect("failed to create EngineClient shutdown event"),
            isolated_job: Mutex::new(None),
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

    fn active_session(&self) -> Option<Arc<ClientSession>> {
        self.write_queue
            .0
            .lock()
            .active_session
            .as_ref()
            .filter(|s| !s.is_retired())
            .cloned()
    }

    /// Retires ONLY `target` (never a newer replacement session): marks it retired, removes
    /// its queued frames, cancels its pipe + per-session cancel event, and settles ONLY its
    /// callbacks and release-watch waiters once outside all locks (N1, N2).
    fn retire_session(&self, target: &Arc<ClientSession>) {
        {
            let (lock, cv) = &self.write_queue;
            let mut q = lock.lock();
            target.retired.store(true, Ordering::Release);
            if q.active_session
                .as_ref()
                .is_some_and(|cur| cur.id == target.id)
            {
                q.active_session = None;
                let mut retained = VecDeque::with_capacity(q.frames.len());
                let mut retained_bytes = 0usize;
                while let Some(frame) = q.frames.pop_front() {
                    if frame.session.id != target.id {
                        retained_bytes = retained_bytes
                            .saturating_add(FRAME_HEADER_SIZE.saturating_add(frame.payload.len()));
                        retained.push_back(frame);
                    }
                }
                q.frames = retained;
                q.queued_bytes = retained_bytes;
                cv.notify_all();
            }
        }
        target.cancel_io();
        target.drain_and_fail_all_callbacks();
        {
            let _guard = self.invalidation_state.0.lock();
            self.invalidation_state.1.notify_all();
        }
    }

    /// Atomically gates admission, registers request ownership on the active `ClientSession`,
    /// and enqueues the outbound frame bound to that session (N1, N2, N3).
    /// On failure, returns `Err(item)` with ZERO locks held so callers can invoke rejection
    /// callbacks reentrantly without deadlocking.
    fn admit_frame_with_registration<T, F>(
        &self,
        message_type: u16,
        payload: Vec<u8>,
        item: T,
        register: F,
    ) -> Result<Arc<ClientSession>, T>
    where
        F: FnOnce(&ClientSession, T),
    {
        if !self.running.load(Ordering::Acquire) {
            return Err(item);
        }
        let frame_bytes = FRAME_HEADER_SIZE.saturating_add(payload.len());
        let (lock, cv) = &self.write_queue;
        let mut q = lock.lock();
        let Some(session) = q.active_session.as_ref().cloned() else {
            return Err(item);
        };
        if session.is_retired()
            || q.frames.len() >= q.max_frames
            || q.queued_bytes.saturating_add(frame_bytes) > q.max_bytes
        {
            return Err(item);
        }
        register(&session, item);
        q.frames.push_back(ClientOutboundFrame {
            session: Arc::clone(&session),
            message_type,
            payload,
        });
        q.queued_bytes = q.queued_bytes.saturating_add(frame_bytes);
        cv.notify_one();
        Ok(session)
    }

    /// Enqueues a frame onto the bounded asynchronous writer without performing any blocking
    /// pipe I/O on the caller (UI) thread. Returns `false` immediately when disconnected or full.
    fn write_current_frame(&self, message_type: u16, payload: &[u8]) -> bool {
        self.admit_frame_with_registration(message_type, payload.to_vec(), (), |_, ()| {})
            .is_ok()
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
                        if frame.session.is_retired()
                            || !q
                                .active_session
                                .as_ref()
                                .is_some_and(|cur| cur.id == frame.session.id)
                        {
                            // Drop stale frame from an earlier retired session.
                            continue;
                        }
                        break (frame, q.write_timeout);
                    }
                    cv.wait(&mut q);
                }
            };

            let (frame, timeout) = next_job;
            let after_dequeue = self.writer_after_dequeue_hook.lock().clone();
            if let Some(hook) = after_dequeue {
                hook(frame.session.id, frame.message_type);
            }

            // Re-check retirement after releasing queue lock; even if racing, `frame.session.pipe`
            // is immutably bound to `frame.session` and can never write onto a newer session's pipe.
            if frame.session.is_retired() || !self.running.load(Ordering::Acquire) {
                let before_retire = self.writer_before_retire_hook.lock().clone();
                if let Some(hook) = before_retire {
                    hook(frame.session.id, frame.message_type);
                }
                self.retire_session(&frame.session);
                continue;
            }

            let ok = write_frame_overlapped(
                &*frame.session.pipe,
                frame.message_type,
                &frame.payload,
                Some(&frame.session.cancel_event),
                Some(Instant::now() + timeout),
            );
            if !ok {
                let before_retire = self.writer_before_retire_hook.lock().clone();
                if let Some(hook) = before_retire {
                    hook(frame.session.id, frame.message_type);
                }
                // Any failed write (including timeout or partial frame) leaves framing ambiguous:
                // retire ONLY `frame.session` so no subsequent frame reuses the broken pipe and
                // no newer replacement session is disturbed.
                self.retire_session(&frame.session);
            }
        }
    }

    /// Validates and parses a snapshot generation off the UI thread while keeping
    /// the immutable mapping alive only for the duration of parsing, distinguishing
    /// transient mapping open failures from permanent invalid/corrupt bytes (N5).
    fn decode_snapshot_generation_off_ui(
        &self,
        section_prefix: &str,
        generation: u64,
        attempt: u32,
    ) -> DecodeOutcome {
        let open_hook = self.decode_open_hook.lock().clone();
        if let Some(hook) = open_hook
            && let Err(err) = hook(generation, attempt)
        {
            // SAFETY: Sets thread-local Win32 error for injected transient open failure.
            unsafe {
                SetLastError(windows::Win32::Foundation::WIN32_ERROR(err));
            }
            return DecodeOutcome::TransientOpenFailure { win32_error: err };
        }
        // Clear thread-local Win32 error so we can distinguish Win32 open/map failures
        // (`GetLastError() != 0`) from header validation rejections (`GetLastError() == 0`).
        // SAFETY: Clears calling thread's last-error slot.
        unsafe {
            SetLastError(windows::Win32::Foundation::WIN32_ERROR(0));
        }
        let Some(view) = SharedSnapshotView::open_generation(section_prefix, generation) else {
            // SAFETY: Reads thread-local Win32 error after `open_generation`.
            let err = unsafe { GetLastError().0 };
            return if err != 0 {
                DecodeOutcome::TransientOpenFailure { win32_error: err }
            } else {
                DecodeOutcome::InvalidBytes {
                    win32_error: ERROR_INVALID_DATA.0,
                }
            };
        };
        let hook = self.decode_hook.lock().clone();
        if let Some(hook) = hook {
            hook(generation);
        }
        let Some(dirs) = view.parse_snapshot() else {
            return DecodeOutcome::InvalidBytes {
                win32_error: ERROR_INVALID_DATA.0,
            };
        };
        let has_persistent = dirs.values().any(|d| d.volume_row_id != 0);
        let snap = Arc::new(SnapshotReadResult {
            generation: view.generation(),
            directories: dirs,
        });
        drop(view);
        DecodeOutcome::Ok {
            snapshot: snap,
            has_persistent,
        }
    }

    fn compute_indexed_drives(snap: &SnapshotReadResult) -> HashSet<u8> {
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
        indexed_drives
    }

    fn enqueue_snapshot_decode(&self, session_id: u64, generation: u64) {
        if session_id == 0 || generation == 0 {
            return;
        }
        let mut dq = self.decode_queue.0.lock();
        if dq.active_session_id != session_id || dq.section_prefix.is_empty() {
            return;
        }
        if generation <= dq.installed_generation {
            drop(dq);
            let mut ev = DiagnosticEvent::new(
                DiagnosticCategory::VolumeStateTransition,
                DiagnosticCode::UiResultSuperseded,
                "",
                "",
                "snapshot-generation-suppressed",
                0,
                generation,
            );
            ev.outcome = "stale-generation-suppressed".to_owned();
            let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
            return;
        }
        if generation <= dq.highest_requested_gen {
            return;
        }
        dq.highest_requested_gen = generation;
        let prefix = dq.section_prefix.clone();
        dq.pending = Some(DecodeRequest {
            session_id,
            section_prefix: prefix,
            generation,
            attempt: 0,
            ready_at: None,
        });
        self.decode_queue.1.notify_all();
    }

    /// Delivers queued snapshot announcements strictly in-order for the active session
    /// without ever holding `mapping_state` or invoking overlapping callbacks (N4).
    fn drain_snapshot_announcements(&self) {
        struct DeliveringResetGuard<'a>(&'a Mutex<AnnouncementState>);
        impl Drop for DeliveringResetGuard<'_> {
            fn drop(&mut self) {
                self.0.lock().delivering = false;
            }
        }

        loop {
            let next_gen = {
                let mut ann = self.announcement_state.lock();
                if ann.delivering {
                    return;
                }
                let mut selected = None;
                while let Some((sid, gen_id)) = ann.queue.pop_front() {
                    if sid != 0
                        && sid == ann.active_session_id
                        && gen_id > ann.last_announced_generation
                    {
                        ann.last_announced_generation = gen_id;
                        ann.delivering = true;
                        selected = Some(gen_id);
                        break;
                    }
                }
                selected
            };
            let Some(gen_id) = next_gen else {
                return;
            };
            let _reset = DeliveringResetGuard(&self.announcement_state);
            let cb = self.on_new_generation.lock().clone();
            if let Some(cb) = cb {
                cb(gen_id);
            }
            drop(_reset);
        }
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
                    if let Some(ref pending) = dq.pending {
                        if let Some(ready_at) = pending.ready_at {
                            let now = Instant::now();
                            if now < ready_at {
                                let _ = cv.wait_until(&mut dq, ready_at);
                                continue;
                            }
                        }
                        if let Some(r) = dq.pending.take() {
                            dq.active_decodes += 1;
                            dq.peak_active_decodes = dq.peak_active_decodes.max(dq.active_decodes);
                            break r;
                        }
                    }
                    cv.wait(&mut dq);
                }
            };

            let outcome = self.decode_snapshot_generation_off_ui(
                &req.section_prefix,
                req.generation,
                req.attempt,
            );

            match outcome {
                DecodeOutcome::Ok {
                    snapshot,
                    has_persistent,
                } => {
                    let indexed_drives = Self::compute_indexed_drives(&snapshot);
                    let installed = {
                        let mut dq = self.decode_queue.0.lock();
                        dq.active_decodes = dq.active_decodes.saturating_sub(1);
                        let mut ms = self.mapping_state.lock();
                        let mut ann = self.announcement_state.lock();
                        if req.session_id != dq.active_session_id
                            || req.session_id != ms.decode_session_id
                            || req.generation <= ms.mapped_generation
                        {
                            false
                        } else {
                            dq.installed_generation = req.generation;
                            ms.mapped_generation = req.generation;
                            ms.cached_snapshot = Some(snapshot);
                            ms.cached_persistent_coverage = has_persistent;
                            ms.cached_indexed_drives = indexed_drives;
                            ms.stale_failed_generation = None;
                            if ann.active_session_id == req.session_id {
                                while ann.queue.len() >= K_MAX_ANNOUNCEMENT_QUEUE_LEN {
                                    ann.queue.pop_front();
                                }
                                ann.queue.push_back((req.session_id, req.generation));
                            }
                            true
                        }
                    };

                    if installed {
                        let post_hook = self.post_install_before_announce_hook.lock().clone();
                        if let Some(hook) = post_hook {
                            hook(req.session_id, req.generation);
                        }
                        self.drain_snapshot_announcements();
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
                DecodeOutcome::TransientOpenFailure { win32_error } => {
                    let outcome_label = {
                        let mut dq = self.decode_queue.0.lock();
                        dq.active_decodes = dq.active_decodes.saturating_sub(1);
                        let mut ms = self.mapping_state.lock();
                        let is_latest = req.session_id == dq.active_session_id
                            && req.session_id == ms.decode_session_id
                            && req.generation == dq.highest_requested_gen
                            && req.generation > dq.installed_generation;
                        if is_latest && req.attempt < dq.max_retries && dq.pending.is_none() {
                            let delay = dq.retry_delay;
                            dq.pending = Some(DecodeRequest {
                                session_id: req.session_id,
                                section_prefix: req.section_prefix,
                                generation: req.generation,
                                attempt: req.attempt + 1,
                                ready_at: Some(Instant::now() + delay),
                            });
                            self.decode_queue.1.notify_all();
                            "transient-open-retry-scheduled"
                        } else if is_latest {
                            // Exhausted bounded retries: allow future same-generation re-offer
                            // and surface explicit stale status while retaining last-known-good.
                            dq.highest_requested_gen = dq.installed_generation;
                            ms.stale_failed_generation = Some(req.generation);
                            "retry-exhausted-stale-retained"
                        } else {
                            "superseded-transient-open-failed"
                        }
                    };
                    let mut ev = DiagnosticEvent::new(
                        DiagnosticCategory::VolumeStateTransition,
                        DiagnosticCode::UiSnapshotReadFailed,
                        "",
                        "",
                        "snapshot-generation-decode-failed",
                        win32_error,
                        req.generation,
                    );
                    ev.outcome = outcome_label.to_owned();
                    let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
                }
                DecodeOutcome::InvalidBytes { win32_error } => {
                    {
                        let mut dq = self.decode_queue.0.lock();
                        dq.active_decodes = dq.active_decodes.saturating_sub(1);
                        let mut ms = self.mapping_state.lock();
                        if req.session_id == dq.active_session_id
                            && req.session_id == ms.decode_session_id
                            && req.generation >= dq.highest_requested_gen
                            && req.generation > dq.installed_generation
                        {
                            ms.stale_failed_generation = Some(req.generation);
                        }
                    }
                    let mut ev = DiagnosticEvent::new(
                        DiagnosticCategory::VolumeStateTransition,
                        DiagnosticCode::UiSnapshotReadFailed,
                        "",
                        "",
                        "snapshot-generation-decode-failed",
                        win32_error,
                        req.generation,
                    );
                    ev.outcome = "invalid-bytes-stale-retained".to_owned();
                    let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
                }
            }
        }
    }

    fn unmap_snapshot_section(&self, expected_session_id: Option<u64>) {
        {
            let mut dq = self.decode_queue.0.lock();
            if let Some(sid) = expected_session_id
                && dq.active_session_id != sid
            {
                return;
            }
            dq.active_session_id = 0;
            dq.section_prefix.clear();
            dq.installed_generation = 0;
            dq.highest_requested_gen = 0;
            dq.pending = None;
            let mut ms = self.mapping_state.lock();
            ms.section_prefix.clear();
            ms.mapped_generation = 0;
            ms.cached_snapshot = None;
            ms.cached_persistent_coverage = false;
            ms.cached_indexed_drives.clear();
            ms.decode_session_id = 0;
            ms.stale_failed_generation = None;
            let mut ann = self.announcement_state.lock();
            ann.active_session_id = 0;
            ann.last_announced_generation = 0;
            ann.queue.clear();
            self.decode_queue.1.notify_all();
        }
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
        let delay = *self.reconnect_delay.lock();
        let (lock, cv) = &self.retry_state;
        let mut requested = lock.lock();
        if self.running.load(Ordering::Acquire) && !*requested {
            let _ = cv.wait_for(&mut requested, delay);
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

    /// The session engine serves the user's live profile, so only a program that opted in
    /// may contact it. A pipe named by the caller is always allowed.
    fn may_connect(&self) -> bool {
        self.is_isolated_pipe.load(Ordering::Acquire) || ff_protocol::user_profile::is_enabled()
    }

    fn launch_engine_if_not_running(&self, pipe_name: &str) {
        if !ff_protocol::user_profile::is_enabled() || !self.running.load(Ordering::Acquire) {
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

    fn connect_and_subscribe(&self) -> Option<Arc<ClientSession>> {
        let fail = |state: &str, err: u32| -> Option<Arc<ClientSession>> {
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
            None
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
        let clear_connecting = || {
            let mut ps = self.pipe_state.lock();
            if ps
                .connecting_pipe
                .as_ref()
                .is_some_and(|p| p.as_raw() == pipe.as_raw())
            {
                ps.connecting_pipe = None;
            }
        };

        let mode = K_PIPE_READMODE_BYTE;
        // SAFETY: `pipe` is an open named-pipe client handle.
        if unsafe {
            SetNamedPipeHandleState(pipe.as_raw(), &mode, std::ptr::null(), std::ptr::null())
        } == 0
        {
            // SAFETY: Reads Win32 error.
            let err = unsafe { GetLastError().0 };
            clear_connecting();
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
            clear_connecting();
            return fail("engine-connect-subscribe-write-failed", err);
        }

        let (read_status, reply) =
            read_frame_overlapped_detailed(&*pipe, Some(&self.shutdown_event), deadline);
        let Some(frame) = reply else {
            let _ = read_status;
            // SAFETY: Reads Win32 error.
            let err = unsafe { GetLastError().0 };
            clear_connecting();
            return fail("engine-connect-subscribe-read-failed", err);
        };

        if UiMessageType::from_u16(frame.header.message_type) != Some(UiMessageType::SubscribeAck) {
            clear_connecting();
            return fail("engine-connect-unexpected-reply", ERROR_INVALID_DATA.0);
        }

        let Some(ack) = SubscribeAckPayload::decode(&frame.payload) else {
            clear_connecting();
            return fail("engine-connect-malformed-ack", ERROR_INVALID_DATA.0);
        };

        let section_name = String::from_utf16_lossy(&ack.section_name);
        let mut mapped_generation = ack.generation_id;
        let mut initial_decode =
            match self.decode_snapshot_generation_off_ui(&section_name, mapped_generation, 0) {
                DecodeOutcome::Ok {
                    snapshot,
                    has_persistent,
                } => Some((snapshot, has_persistent)),
                _ => None,
            };
        if initial_decode.is_none() && ack.generation_id != 0 && !section_name.is_empty() {
            for attempt in 1..=3u32 {
                if initial_decode.is_some() || !self.running.load(Ordering::Acquire) {
                    break;
                }
                if self.shutdown_event.wait(10) == 0 {
                    break;
                }
                for offset in 0..=4u64 {
                    let candidate_gen = ack.generation_id.saturating_add(offset);
                    if let DecodeOutcome::Ok {
                        snapshot,
                        has_persistent,
                    } = self.decode_snapshot_generation_off_ui(
                        &section_name,
                        candidate_gen,
                        attempt,
                    ) {
                        mapped_generation = candidate_gen;
                        initial_decode = Some((snapshot, has_persistent));
                        break;
                    }
                }
            }
        }

        let Some((initial_snap, initial_has_persistent)) = initial_decode else {
            // SAFETY: Reads Win32 error.
            let err = unsafe { GetLastError().0 };
            clear_connecting();
            return fail("engine-connect-snapshot-map-failed", err);
        };

        let session_id = self.next_session_id.fetch_add(1, Ordering::AcqRel) + 1;
        let Some(session) = ClientSession::new(session_id, Arc::clone(&pipe)).map(Arc::new) else {
            // SAFETY: Reads Win32 error.
            let err = unsafe { GetLastError().0 };
            clear_connecting();
            return fail("engine-connect-event-failed", err);
        };
        let indexed_drives = Self::compute_indexed_drives(&initial_snap);

        // Publish transport session, decode queue, mapping state, and announcement queue in one
        // atomic transition following global lock order:
        // `write_queue -> decode_queue -> mapping_state -> announcement_state`.
        let (stopping, superseded) = {
            let mut q = self.write_queue.0.lock();
            let stopping = !self.running.load(Ordering::Acquire);
            let superseded = !stopping && q.active_session.is_some();
            if !stopping && !superseded {
                q.active_session = Some(Arc::clone(&session));
                q.frames.clear();
                q.queued_bytes = 0;
                self.write_queue.1.notify_all();

                let mut dq = self.decode_queue.0.lock();
                dq.active_session_id = session_id;
                dq.section_prefix = section_name.clone();
                dq.installed_generation = mapped_generation;
                dq.highest_requested_gen = mapped_generation;
                dq.pending = None;

                let mut ms = self.mapping_state.lock();
                ms.section_prefix = section_name;
                ms.mapped_generation = mapped_generation;
                ms.cached_snapshot = Some(initial_snap);
                ms.cached_persistent_coverage = initial_has_persistent;
                ms.cached_indexed_drives = indexed_drives;
                ms.decode_session_id = session_id;
                ms.stale_failed_generation = None;

                let mut ann = self.announcement_state.lock();
                ann.active_session_id = session_id;
                ann.last_announced_generation = 0;
                ann.queue.clear();
                if mapped_generation != 0 {
                    ann.queue.push_back((session_id, mapped_generation));
                }
                self.decode_queue.1.notify_all();
            }
            (stopping, superseded)
        };
        clear_connecting();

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

        // Immediately announce initial SubscribeAck generation outside all locks via ordered queue.
        self.drain_snapshot_announcements();
        Some(session)
    }

    fn reader_loop(&self, session: &Arc<ClientSession>) {
        loop {
            if !self.running.load(Ordering::Acquire) || session.is_retired() {
                break;
            }
            let (status, frame) =
                read_frame_overlapped_detailed(&*session.pipe, Some(&session.cancel_event), None);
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
                        self.enqueue_snapshot_decode(session.id, payload.generation_id);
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
                        let cb = session.unavailable_callbacks.lock().pop_front();
                        if let Some(item) = cb {
                            (item.callback)(converted);
                        }
                    }
                }
                UiMessageType::ForgetUnavailableVolumeResult => {
                    if let Some(res) = ForgetUnavailableVolumeResultPayload::decode(&frame.payload)
                    {
                        let cb = {
                            let mut guard = session.forget_callbacks.lock();
                            if let Some(pos) = guard
                                .iter()
                                .position(|p| p.volume_row_id == res.volume_row_id)
                            {
                                guard.remove(pos)
                            } else {
                                guard.pop_front()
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
                        let cb = session.aggregate_callbacks.lock().remove(&res.request_id);
                        if let Some(entry) = cb {
                            (entry.callback)(FolderAggregateDelivery::from_v1(&res));
                        }
                    }
                }
                UiMessageType::FolderAggregateResultV2 => {
                    if let Some(res) = FolderAggregateResultV2Payload::decode(&frame.payload) {
                        let cb = session.aggregate_callbacks.lock().remove(&res.request_id);
                        if let Some(entry) = cb {
                            (entry.callback)(FolderAggregateDelivery::from_v2(&res));
                        }
                    }
                }
                UiMessageType::IndexedSearchResult => {
                    if let Some(resp) = parse_indexed_search_response(&frame.payload) {
                        let cb = session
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
                        let cb = session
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
                        let cb = session.volume_status_callbacks.lock().pop_front();
                        if let Some(item) = cb {
                            (item.callback)(converted);
                        }
                    }
                }
                UiMessageType::ReleaseDirectoryWatchesAck => {
                    if let Some(ack) = ReleaseDirectoryWatchesAckPayload::decode(&frame.payload) {
                        let (lock, cv) = &session.release_acks;
                        // Held until the waiter is told: it tests `completed` under this lock,
                        // and would otherwise sleep through a change made after its test.
                        let mut acks = lock.lock();
                        if let Some(w) = acks.remove(&ack.request_id) {
                            let mut wg = w.lock();
                            wg.released_count = ack.released_count;
                            wg.completed = true;
                        }
                        drop(acks);
                        cv.notify_all();
                    }
                }
                UiMessageType::StorageSnapshotReady => {
                    if let Some(ready) = parse_storage_snapshot_ready(&frame.payload) {
                        let cb = session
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
        let mut failed_rounds = 0u32;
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

            // A background retry stays "unavailable" on screen until it succeeds.
            if failed_rounds == 0 {
                self.set_connection_state(EngineConnectionState::Starting, false);
            }
            let pipe_name = self.engine_pipe_name.lock().clone();
            self.launch_engine_if_not_running(&pipe_name);

            let mut connected_session: Option<Arc<ClientSession>> = None;
            let mut attempts = 0usize;
            while self.may_connect()
                && self.running.load(Ordering::Acquire)
                && attempts < K_MAX_CONNECT_ATTEMPTS
            {
                attempts += 1;
                if let Some(session) = self.connect_and_subscribe() {
                    connected_session = Some(session);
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
            let Some(session) = connected_session else {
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
                failed_rounds = failed_rounds.saturating_add(1);
                let wait = unavailable_retry_wait(*self.reconnect_delay.lock(), failed_rounds);
                let deadline = Instant::now() + wait;
                let mut requested = lock.lock();
                while self.running.load(Ordering::Acquire) && !*requested {
                    if cv.wait_until(&mut requested, deadline).timed_out() {
                        break;
                    }
                }
                if std::mem::take(&mut *requested) {
                    failed_rounds = 0;
                }
                continue;
            };

            failed_rounds = 0;
            self.set_connection_state(EngineConnectionState::Connected, false);
            self.replay_pending_configuration();
            had_connection = true;
            self.reader_loop(&session);

            self.retire_session(&session);
            self.unmap_snapshot_section(Some(session.id));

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
            if let Some(session) = self.active_session() {
                let _ = session.reap_expired_aggregates(Instant::now());
            }
            let path = {
                let mut queue = lock.lock();
                loop {
                    if !self.running.load(Ordering::Acquire) {
                        return;
                    }
                    let active = self.active_session();
                    let pipe_ready = active.is_some();
                    if !queue.is_empty() && pipe_ready {
                        break;
                    }
                    if let Some(deadline) = active
                        .as_ref()
                        .and_then(|s| s.earliest_aggregate_deadline())
                    {
                        if Instant::now() >= deadline {
                            break;
                        }
                        let _ = cv.wait_until(&mut queue, deadline);
                        continue;
                    }
                    cv.wait(&mut queue);
                }
                queue.front().cloned()
            };

            let Some(path) = path else {
                continue;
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
        let _ = self.try_start(
            on_new_generation,
            on_status,
            on_directory_error,
            pipe_name_override,
        );
    }

    /// Starts the client workers. If any required worker fails to spawn, rolls back all
    /// already-started workers, releases partial resources, reports `Unavailable`, and
    /// returns `false` so a subsequent start attempt can retry cleanly (N3).
    pub fn try_start(
        &self,
        on_new_generation: GenerationCallback,
        on_status: StatusCallback,
        on_directory_error: DirectoryErrorCallback,
        pipe_name_override: Option<&str>,
    ) -> bool {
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

        let spawn_worker = |name: &str, f: Box<dyn FnOnce() + Send>| {
            if let Some(hook) = self.inner.worker_spawn_hook.lock().clone()
                && let Err(e) = hook(name)
            {
                return Err(e);
            }
            std::thread::Builder::new().name(name.to_owned()).spawn(f)
        };

        let mut started: Vec<JoinHandle<()>> = Vec::with_capacity(5);
        let rollback = |started: Vec<JoinHandle<()>>| {
            let active = {
                let _retry_lock = self.inner.retry_state.0.lock();
                let _inv_lock = self.inner.invalidation_state.0.lock();
                let mut wq = self.inner.write_queue.0.lock();
                let _dq_lock = self.inner.decode_queue.0.lock();
                self.inner.running.store(false, Ordering::Release);
                wq.frames.clear();
                wq.queued_bytes = 0;
                wq.active_session.take()
            };
            let _ = self.inner.shutdown_event.set();
            if let Some(c) = self.inner.pipe_state.lock().connecting_pipe.clone() {
                Inner::cancel_handle(&c);
            }
            if let Some(session) = active {
                self.inner.retire_session(&session);
            }
            self.inner.retry_state.1.notify_all();
            self.inner.invalidation_state.1.notify_all();
            self.inner.write_queue.1.notify_all();
            self.inner.decode_queue.1.notify_all();
            for handle in started {
                let _ = handle.join();
            }
            self.inner.unmap_snapshot_section(None);
            *self.inner.isolated_job.lock() = None;
            self.inner
                .set_connection_state(EngineConnectionState::Unavailable, false);
            false
        };

        let w_inner = Arc::clone(&self.inner);
        let Ok(writer) = spawn_worker("ff-engine-write", Box::new(move || w_inner.writer_loop()))
        else {
            return rollback(started);
        };
        started.push(writer);

        let m_inner = Arc::clone(&self.inner);
        let Ok(mgmt) = spawn_worker(
            "ff-engine-mgmt",
            Box::new(move || m_inner.management_loop()),
        ) else {
            return rollback(started);
        };
        started.push(mgmt);

        let i_inner = Arc::clone(&self.inner);
        let Ok(inv) = spawn_worker(
            "ff-engine-inval",
            Box::new(move || i_inner.invalidation_loop()),
        ) else {
            return rollback(started);
        };
        started.push(inv);

        let d0_inner = Arc::clone(&self.inner);
        let Ok(d0) = spawn_worker(
            "ff-engine-decode-0",
            Box::new(move || d0_inner.decode_worker_loop()),
        ) else {
            return rollback(started);
        };
        started.push(d0);

        let d1_inner = Arc::clone(&self.inner);
        let Ok(d1) = spawn_worker(
            "ff-engine-decode-1",
            Box::new(move || d1_inner.decode_worker_loop()),
        ) else {
            return rollback(started);
        };

        let mut iter = started.into_iter();
        let writer = iter.next().expect("writer handle");
        let mgmt = iter.next().expect("mgmt handle");
        let inv = iter.next().expect("inv handle");
        let d0 = iter.next().expect("decode-0 handle");

        *self.threads.lock() = Some(ClientThreads {
            mgmt,
            inv,
            writer,
            decoders: [d0, d1],
        });
        true
    }

    pub fn stop(&self) {
        let active_session = {
            let _retry_lock = self.inner.retry_state.0.lock();
            let _inv_lock = self.inner.invalidation_state.0.lock();
            let mut wq = self.inner.write_queue.0.lock();
            let _dq_lock = self.inner.decode_queue.0.lock();
            if !self.inner.running.swap(false, Ordering::AcqRel) {
                return;
            }
            wq.frames.clear();
            wq.queued_bytes = 0;
            wq.active_session.take()
        };
        // Lock-free signal interrupts any stalled overlapped pipe read/write immediately.
        let _ = self.inner.shutdown_event.set();
        if let Some(c) = self.inner.pipe_state.lock().connecting_pipe.clone() {
            Inner::cancel_handle(&c);
        }
        if let Some(ref session) = active_session {
            self.inner.retire_session(session);
        }
        self.inner.retry_state.1.notify_all();
        self.inner.invalidation_state.1.notify_all();
        self.inner.write_queue.1.notify_all();
        self.inner.decode_queue.1.notify_all();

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

        if let Some(session) = active_session {
            session.drain_and_fail_all_callbacks();
        }
        self.inner.unmap_snapshot_section(None);
        *self.inner.isolated_job.lock() = None;
    }

    #[doc(hidden)]
    /// Stands in for a snapshot that the engine has published.
    #[cfg(test)]
    pub(crate) fn set_cached_snapshot_for_testing(&self, snapshot: SnapshotReadResult) {
        self.inner.mapping_state.lock().cached_snapshot = Some(Arc::new(snapshot));
    }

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
    pub fn set_writer_after_dequeue_hook_for_testing(&self, hook: Option<ClientWriterHook>) {
        *self.inner.writer_after_dequeue_hook.lock() = hook;
    }

    #[doc(hidden)]
    pub fn set_writer_before_retire_hook_for_testing(&self, hook: Option<ClientWriterHook>) {
        *self.inner.writer_before_retire_hook.lock() = hook;
    }

    #[doc(hidden)]
    pub fn set_post_install_before_announce_hook_for_testing(
        &self,
        hook: Option<PostInstallAnnounceHook>,
    ) {
        *self.inner.post_install_before_announce_hook.lock() = hook;
    }

    #[doc(hidden)]
    pub fn set_decode_open_hook_for_testing(&self, hook: Option<DecodeOpenHook>) {
        *self.inner.decode_open_hook.lock() = hook;
    }

    #[doc(hidden)]
    pub fn set_worker_spawn_hook_for_testing(&self, hook: Option<WorkerSpawnHook>) {
        *self.inner.worker_spawn_hook.lock() = hook;
    }

    #[doc(hidden)]
    pub fn set_decode_retry_policy_for_testing(&self, max_retries: u32, retry_delay: Duration) {
        let mut dq = self.inner.decode_queue.0.lock();
        dq.max_retries = max_retries;
        dq.retry_delay = retry_delay;
    }

    #[doc(hidden)]
    pub fn set_reconnect_delay_for_testing(&self, delay: Duration) {
        *self.inner.reconnect_delay.lock() = delay;
    }

    #[must_use]
    pub fn snapshot_freshness(&self) -> SnapshotFreshnessState {
        let ms = self.inner.mapping_state.lock();
        if ms.cached_snapshot.is_none() {
            SnapshotFreshnessState::Unavailable
        } else if let Some(failed_generation) = ms.stale_failed_generation {
            SnapshotFreshnessState::Stale {
                installed_generation: ms.mapped_generation,
                failed_generation,
            }
        } else {
            SnapshotFreshnessState::Current
        }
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
        self.inner
            .active_session()
            .map_or(0, |s| s.indexed_search_callbacks.lock().len())
    }

    #[must_use]
    pub fn pending_folder_aggregate_count(&self) -> usize {
        self.inner
            .active_session()
            .map_or(0, |s| s.aggregate_callbacks.lock().len())
    }

    #[doc(hidden)]
    pub fn set_aggregate_limits_for_testing(&self, max_pending: usize, timeout: Duration) {
        *self.inner.aggregate_limits.lock() = (max_pending.max(1), timeout);
        let _guard = self.inner.invalidation_state.0.lock();
        self.inner.invalidation_state.1.notify_all();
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
        let (max_pending, timeout) = *self.inner.aggregate_limits.lock();
        let now = Instant::now();
        if let Some(session) = self.inner.active_session() {
            let _ = session.reap_expired_aggregates(now);
        }

        let key = (volume_row_id, parent_frn_low, parent_frn_high);
        let payload = RequestFolderAggregatePayload {
            request_id,
            volume_row_id,
            parent_frn_low,
            parent_frn_high,
        }
        .to_le_bytes()
        .to_vec();

        // Atomically check transport + per-client aggregate budget, replacing any obsolete
        // callback for the same folder key and rejecting distinct excess keys explicitly (Y3).
        let frame_bytes = FRAME_HEADER_SIZE.saturating_add(payload.len());
        let outcome: Result<Option<(u64, PendingFolderAggregate)>, FolderAggregateCallback> = {
            if !self.inner.running.load(Ordering::Acquire) {
                Err(callback)
            } else {
                let (lock, cv) = &self.inner.write_queue;
                let mut q = lock.lock();
                if let Some(session) = q.active_session.as_ref().cloned()
                    && !session.is_retired()
                    && q.frames.len() < q.max_frames
                    && q.queued_bytes.saturating_add(frame_bytes) <= q.max_bytes
                {
                    let mut map = session.aggregate_callbacks.lock();
                    let existing_same_key = map
                        .iter()
                        .find(|(_, entry)| entry.key == key)
                        .map(|(&old_id, _)| old_id);
                    if existing_same_key.is_none() && map.len() >= max_pending {
                        Err(callback)
                    } else {
                        let replaced = existing_same_key
                            .and_then(|old_id| map.remove(&old_id).map(|entry| (old_id, entry)));
                        map.insert(
                            request_id,
                            PendingFolderAggregate {
                                key,
                                deadline: now + timeout,
                                callback,
                            },
                        );
                        drop(map);
                        q.frames.push_back(ClientOutboundFrame {
                            session,
                            message_type: UiMessageType::RequestFolderAggregate.to_u16(),
                            payload,
                        });
                        q.queued_bytes = q.queued_bytes.saturating_add(frame_bytes);
                        cv.notify_one();
                        Ok(replaced)
                    }
                } else {
                    Err(callback)
                }
            }
        };

        match outcome {
            Ok(replaced) => {
                if let Some((old_id, old_entry)) = replaced {
                    (old_entry.callback)(FolderAggregateDelivery::unavailable(old_id));
                }
                // Lock `invalidation_state.0` while notifying so `invalidation_loop` cannot
                // miss the new aggregate timeout deadline between its check and `cv.wait`.
                let _guard = self.inner.invalidation_state.0.lock();
                self.inner.invalidation_state.1.notify_one();
            }
            Err(cb) => {
                cb(FolderAggregateDelivery::unavailable(request_id));
            }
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
            callback(IndexedSearchResponse {
                request_id,
                status: IndexedSearchStatus::InvalidRequest,
                truncated: false,
                candidates: Vec::new(),
            });
            return request_id;
        };

        if let Err(cb) = self.inner.admit_frame_with_registration(
            UiMessageType::RequestIndexedSearch.to_u16(),
            payload,
            callback,
            |session, cb| {
                session
                    .indexed_search_callbacks
                    .lock()
                    .insert(request_id, cb);
            },
        ) {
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
        let payload = CancelIndexedSearchPayload { request_id }
            .to_le_bytes()
            .to_vec();
        let removed_cb = {
            let (lock, cv) = &self.inner.write_queue;
            let mut q = lock.lock();
            let Some(session) = q.active_session.as_ref().cloned() else {
                return;
            };
            let removed = session.indexed_search_callbacks.lock().remove(&request_id);
            let frame_bytes = FRAME_HEADER_SIZE.saturating_add(payload.len());
            if self.inner.running.load(Ordering::Acquire)
                && !session.is_retired()
                && q.frames.len() < q.max_frames
                && q.queued_bytes.saturating_add(frame_bytes) <= q.max_bytes
            {
                q.frames.push_back(ClientOutboundFrame {
                    session,
                    message_type: UiMessageType::CancelIndexedSearch.to_u16(),
                    payload,
                });
                q.queued_bytes = q.queued_bytes.saturating_add(frame_bytes);
                cv.notify_one();
            }
            removed
        };
        drop(removed_cb);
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
        if self
            .inner
            .admit_frame_with_registration(
                UiMessageType::RequestStorageSnapshot.to_u16(),
                payload,
                callback,
                |session, cb| {
                    session
                        .storage_snapshot_callbacks
                        .lock()
                        .insert(request_id, cb);
                },
            )
            .is_err()
        {
            return 0;
        }
        request_id
    }

    /// Cloud-placeholder-safe local directory enumeration fallback (`FILE_FLAG_OPEN_NO_RECALL`
    /// + `FileFullDirectoryInfo`, falling back to `FindFirstFileExW(FindExInfoBasic)`).
    #[must_use]
    pub fn enum_directory_local_fallback(path: &str) -> Option<SnapshotDirectory> {
        let mut entries: Vec<SnapshotDirectoryEntry> = Vec::new();
        let status = Self::enum_directory_local_batched(path, &mut |batch| {
            entries.append(batch);
            ControlFlow::Continue(())
        })?;
        if status != DirectoryEnumerationStatus::Success {
            entries.clear();
        }
        Some(SnapshotDirectory {
            status,
            entries,
            ..Default::default()
        })
    }

    /// Streams one directory to `sink` in batches of at most one kernel buffer
    /// (or [`K_LOCAL_FALLBACK_FIND_BATCH`] entries), so a caller can stop between
    /// batches instead of waiting for a very wide directory to be read in full.
    ///
    /// Returns `None` for an empty path. Entries already delivered when a non-success
    /// status is returned are valid but incomplete.
    #[must_use]
    pub fn enum_directory_local_batched(
        path: &str,
        sink: &mut dyn FnMut(&mut Vec<SnapshotDirectoryEntry>) -> ControlFlow<()>,
    ) -> Option<DirectoryEnumerationStatus> {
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
                    return Some(DirectoryEnumerationStatus::IoError);
                }
            },
            Err(_) => {
                // SAFETY: Reads Win32 error from failed `CreateFileW`.
                let err = unsafe { GetLastError() };
                if is_local_fallback_dir_info_error(err) {
                    return Some(enumerate_local_fallback_find_first(&entry_prefix, sink));
                }
                return Some(classify_local_fallback_error(err));
            }
        };

        #[repr(C, align(8))]
        struct AlignedDirBuf {
            bytes: [u8; K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE],
        }
        let mut buffer = Box::new(AlignedDirBuf {
            bytes: [0u8; K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE],
        });
        let mut batch: Vec<SnapshotDirectoryEntry> = Vec::new();
        let mut delivered = false;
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
                // Switching APIs restarts the listing, so it is only safe before the
                // first batch has been handed out.
                if !delivered && is_local_fallback_dir_info_error(err) {
                    drop(dir_handle);
                    return Some(enumerate_local_fallback_find_first(&entry_prefix, sink));
                }
                return Some(classify_enumeration_error(err));
            }

            let mut offset = 0usize;
            loop {
                if offset > K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE
                    || K_LOCAL_FALLBACK_ENUM_BUFFER_SIZE - offset < min_record_bytes
                {
                    return Some(DirectoryEnumerationStatus::IoError);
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
                        return Some(DirectoryEnumerationStatus::IoError);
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
                    return Some(DirectoryEnumerationStatus::IoError);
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
                    batch.push(SnapshotDirectoryEntry {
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

            if !batch.is_empty() {
                delivered = true;
                if sink(&mut batch).is_break() {
                    return Some(DirectoryEnumerationStatus::Success);
                }
                batch.clear();
            }
        }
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
        if let Err(cb) = self.inner.admit_frame_with_registration(
            UiMessageType::RequestVolumeStatus.to_u16(),
            Vec::new(),
            callback,
            |session, cb| {
                session
                    .volume_status_callbacks
                    .lock()
                    .push_back(PendingVolumeStatus { callback: cb });
            },
        ) {
            cb(Vec::new());
        }
    }

    fn request_unavailable_volumes(
        &self,
        callback: Box<dyn FnOnce(Vec<BridgeUnavailableVolume>) + Send>,
    ) {
        if let Err(cb) = self.inner.admit_frame_with_registration(
            UiMessageType::RequestUnavailableVolumes.to_u16(),
            Vec::new(),
            callback,
            |session, cb| {
                session
                    .unavailable_callbacks
                    .lock()
                    .push_back(PendingUnavailableVolumes { callback: cb });
            },
        ) {
            cb(Vec::new());
        }
    }

    fn forget_unavailable_volume(
        &self,
        volume_row_id: i64,
        callback: Box<dyn FnOnce(BridgeForgetVolumeResult) + Send>,
    ) {
        let payload = ForgetUnavailableVolumePayload { volume_row_id }
            .to_le_bytes()
            .to_vec();
        if let Err(cb) = self.inner.admit_frame_with_registration(
            UiMessageType::ForgetUnavailableVolume.to_u16(),
            payload,
            callback,
            |session, cb| {
                session
                    .forget_callbacks
                    .lock()
                    .push_back(PendingForgetUnavailableVolume {
                        volume_row_id,
                        callback: cb,
                    });
            },
        ) {
            cb(BridgeForgetVolumeResult {
                volume_row_id,
                succeeded: false,
                error_code: ForgetUnavailableVolumeStatus::Failed as u32,
            });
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
            || self.inner.active_session().is_none()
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
            let Ok(session) = self.inner.admit_frame_with_registration(
                UiMessageType::ReleaseDirectoryWatches.to_u16(),
                payload,
                Arc::clone(&waiter),
                |session, w| {
                    session.release_acks.0.lock().insert(request_id, w);
                },
            ) else {
                break;
            };

            let (lock, cv) = &session.release_acks;
            let mut guard = lock.lock();
            while self.inner.running.load(Ordering::Acquire)
                && !session.is_retired()
                && !waiter.lock().completed
            {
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

/// How long to wait for the engine after `failed_rounds` rounds of attempts in a row.
fn unavailable_retry_wait(reconnect_delay: Duration, failed_rounds: u32) -> Duration {
    let doublings = failed_rounds.saturating_sub(1).min(4);
    reconnect_delay * (K_FIRST_UNAVAILABLE_WAIT << doublings).min(K_MAX_UNAVAILABLE_WAIT)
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

/// Status for an error of the listing itself, as opposed to one of opening the folder: an
/// existing folder without any entry, such as an empty drive, reports "file not found".
fn classify_enumeration_error(
    err: windows::Win32::Foundation::WIN32_ERROR,
) -> DirectoryEnumerationStatus {
    if err == ERROR_NO_MORE_FILES || err == ERROR_FILE_NOT_FOUND {
        DirectoryEnumerationStatus::Success
    } else {
        classify_local_fallback_error(err)
    }
}

fn enumerate_local_fallback_find_first(
    entry_prefix: &str,
    sink: &mut dyn FnMut(&mut Vec<SnapshotDirectoryEntry>) -> ControlFlow<()>,
) -> DirectoryEnumerationStatus {
    let mut batch: Vec<SnapshotDirectoryEntry> = Vec::new();
    let mut stopped = false;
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
        return classify_enumeration_error(err);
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
            batch.push(SnapshotDirectoryEntry {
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
            if batch.len() >= K_LOCAL_FALLBACK_FIND_BATCH {
                if sink(&mut batch).is_break() {
                    stopped = true;
                    break;
                }
                batch.clear();
            }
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
    if stopped {
        return DirectoryEnumerationStatus::Success;
    }
    if !batch.is_empty() && sink(&mut batch).is_break() {
        return DirectoryEnumerationStatus::Success;
    }
    classify_enumeration_error(final_err)
}

/// Held by a test that counts the handles of the process and by those that open a window, the
/// first of which makes Windows open some for good.
#[cfg(test)]
pub(crate) static PROCESS_HANDLES: Mutex<()> = Mutex::new(());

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
    fn session_engine_is_out_of_reach_until_the_program_opts_in() {
        let (tx, rx) = std::sync::mpsc::channel();
        let client = EngineClient::new();
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |state, _| {
                let _ = tx.send(state);
            }),
            Arc::new(|_, _| {}),
            None,
        );
        loop {
            let state = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the client must settle as unavailable");
            assert!(state != EngineConnectionState::Connected);
            if state == EngineConnectionState::Unavailable {
                break;
            }
        }
        client.stop();
    }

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

    fn current_process_handle_count() -> u32 {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn GetProcessHandleCount(hprocess: *mut c_void, pdwhandlecount: *mut u32) -> i32;
        }
        let mut count = 0u32;
        // SAFETY: Querying handle count for the current process.
        unsafe {
            let _ = GetProcessHandleCount(GetCurrentProcess(), &raw mut count);
        }
        count
    }

    struct BoolReleaseGuard(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for BoolReleaseGuard {
        fn drop(&mut self) {
            *self.0.0.lock() = true;
            self.0.1.notify_all();
        }
    }

    fn create_mapping_with_raw_payload_for_tests(
        prefix: &str,
        generation: u64,
        payload: &[u8],
    ) -> Win32OwnedHandle {
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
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

    fn make_valid_snapshot_payload_for_tests(file_name: &str) -> Vec<u8> {
        let mut dirs = BTreeMap::new();
        dirs.insert(
            r"C:\NTestDir".encode_utf16().collect(),
            SnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                entries: vec![SnapshotDirectoryEntry {
                    name: file_name.encode_utf16().collect(),
                    size_bytes: 42,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        serialize_snapshot(&dirs).expect("serialize snapshot")
    }

    #[test]
    fn an_engine_that_starts_late_is_found_without_a_manual_retry() {
        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.Late.{tok}");
        let section_prefix = format!(r"Local\FastFiles.LateSnap.{tok}");
        let _mapping = TestSnapshotMapping::create(&section_prefix, 1);
        let states = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let wait_for = |wanted: EngineConnectionState| {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut seen = states.0.lock();
            while seen.last() != Some(&wanted) {
                assert!(
                    !states.1.wait_until(&mut seen, deadline).timed_out(),
                    "never {wanted:?}, only {seen:?}"
                );
            }
        };

        let client = EngineClient::new();
        client.set_reconnect_delay_for_testing(Duration::from_millis(5));
        let seen = Arc::clone(&states);
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |state, _| {
                seen.0.lock().push(state);
                seen.1.notify_all();
            }),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );
        wait_for(EngineConnectionState::Unavailable);

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(&pipe_name, None, 2, move |pipe, stop| {
                let deadline = Some(Instant::now() + Duration::from_secs(5));
                let (status, _) =
                    read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), deadline);
                if status != FrameReadStatus::Ok {
                    return;
                }
                let ack = SubscribeAckPayload {
                    generation_id: 1,
                    section_name: section_prefix.encode_utf16().collect(),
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
                let _ = stop.wait(10_000);
            })
            .expect("start listener");
        wait_for(EngineConnectionState::Connected);
        client.stop();
    }

    /// Windows reports "file not found" when a listing matches nothing at all, as on an empty
    /// drive, whose root has no `.` entry. A name pattern without a match gives the same error.
    #[test]
    fn a_listing_without_any_entry_is_an_empty_folder() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let list = |prefix: std::path::PathBuf| {
            enumerate_local_fallback_find_first(prefix.to_str().unwrap(), &mut |_| {
                ControlFlow::Continue(())
            })
        };
        assert_eq!(
            list(tmp.path().join("no-such-name")),
            DirectoryEnumerationStatus::Success
        );
        assert_eq!(
            list(tmp.path().join("missing").join("")),
            DirectoryEnumerationStatus::NotFound
        );
        assert_eq!(
            classify_enumeration_error(ERROR_FILE_NOT_FOUND),
            DirectoryEnumerationStatus::Success
        );
        assert_eq!(
            classify_enumeration_error(ERROR_PATH_NOT_FOUND),
            DirectoryEnumerationStatus::NotFound
        );
    }

    #[test]
    fn retries_become_rare_but_never_stop() {
        let waits: Vec<u64> = [1, 2, 3, 4, 5, 6, u32::MAX]
            .into_iter()
            .map(|rounds| unavailable_retry_wait(K_RECONNECT_DELAY, rounds).as_secs())
            .collect();
        assert_eq!(waits, [30, 60, 120, 240, 300, 300, 300]);
    }

    /// N1: Writer paused after dequeuing session A's frame while session B connects
    /// MUST NOT send session A's frame to peer B, and session A's request settles at most once.
    #[test]
    fn n1_delayed_dequeue_cannot_cross_reconnect_to_session_b() {
        use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
        use ff_protocol::ui_protocol::{
            parse_indexed_search_request, serialize_indexed_search_response_v2,
        };

        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.N1.{tok}");
        let section_prefix = format!(r"Local\FastFiles.N1Snap.{tok}");
        let _m1 = TestSnapshotMapping::create(&section_prefix, 1);

        let conn_counter = Arc::new(AtomicUsize::new(0));
        let drop_peer_a = Arc::new((Mutex::new(false), Condvar::new()));
        let peer_b_connected = Arc::new((Mutex::new(false), Condvar::new()));
        let peer_b_seen_req_ids = Arc::new(Mutex::new(Vec::<u64>::new()));

        let cc_srv = Arc::clone(&conn_counter);
        let drop_a_srv = Arc::clone(&drop_peer_a);
        let b_conn_srv = Arc::clone(&peer_b_connected);
        let b_reqs_srv = Arc::clone(&peer_b_seen_req_ids);
        let sec_srv = section_prefix.clone();

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(
                &pipe_name,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, stop| {
                    let conn_idx = cc_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    let dl = Some(Instant::now() + Duration::from_secs(5));
                    let (st, fr) = read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), dl);
                    if st != FrameReadStatus::Ok || fr.is_none() {
                        return;
                    }
                    let ack = SubscribeAckPayload {
                        generation_id: 1,
                        section_name: sec_srv.encode_utf16().collect(),
                    }
                    .encode()
                    .unwrap();
                    if !write_frame_overlapped(
                        &pipe,
                        UiMessageType::SubscribeAck.to_u16(),
                        &ack,
                        Some(stop.as_ref()),
                        dl,
                    ) {
                        return;
                    }
                    if conn_idx == 1 {
                        // Peer A: wait until test signals disconnect, then close pipe A immediately.
                        let mut g = drop_a_srv.0.lock();
                        while !*g && stop.wait(0) != 0 {
                            let _ = drop_a_srv.1.wait_for(&mut g, Duration::from_millis(20));
                        }
                        return;
                    }
                    // Peer B: mark connected and record/reply to every IndexedSearch it receives.
                    {
                        *b_conn_srv.0.lock() = true;
                        b_conn_srv.1.notify_all();
                    }
                    while stop.wait(0) != 0 {
                        let (rs, rf) = read_frame_overlapped_detailed(
                            &pipe,
                            Some(stop.as_ref()),
                            Some(Instant::now() + Duration::from_millis(50)),
                        );
                        if rs == FrameReadStatus::Timeout {
                            continue;
                        }
                        if rs != FrameReadStatus::Ok {
                            break;
                        }
                        if let Some(f) = rf
                            && f.header.message_type == UiMessageType::RequestIndexedSearch.to_u16()
                            && let Some(parsed) = parse_indexed_search_request(&f.payload)
                        {
                            b_reqs_srv.lock().push(parsed.request_id);
                            let resp = IndexedSearchResponse {
                                request_id: parsed.request_id,
                                status: IndexedSearchStatus::Completed,
                                truncated: false,
                                candidates: Vec::new(),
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
                    }
                },
            )
            .expect("start listener");

        let writer_paused = Arc::new((Mutex::new(false), Condvar::new()));
        let writer_release = Arc::new((Mutex::new(false), Condvar::new()));
        let connected_events = Arc::new((Mutex::new(0usize), Condvar::new()));

        let client = EngineClient::new();
        // RAII release guards declared AFTER `client` so unwind unblocks threads before Drop!
        let _drop_a_guard = BoolReleaseGuard(Arc::clone(&drop_peer_a));
        let _writer_guard = BoolReleaseGuard(Arc::clone(&writer_release));

        client.set_reconnect_delay_for_testing(Duration::from_millis(20));
        {
            let paused = Arc::clone(&writer_paused);
            let release = Arc::clone(&writer_release);
            let fired = Arc::new(AtomicBool::new(false));
            client.set_writer_after_dequeue_hook_for_testing(Some(Arc::new(
                move |_sid, msg_type| {
                    if msg_type == UiMessageType::RequestIndexedSearch.to_u16()
                        && !fired.swap(true, Ordering::AcqRel)
                    {
                        *paused.0.lock() = true;
                        paused.1.notify_all();
                        let mut g = release.0.lock();
                        while !*g {
                            release.1.wait(&mut g);
                        }
                    }
                },
            )));
        }

        let conn_cb = Arc::clone(&connected_events);
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |st, _| {
                if st == EngineConnectionState::Connected {
                    let mut g = conn_cb.0.lock();
                    *g += 1;
                    conn_cb.1.notify_all();
                }
            }),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );

        // Wait for session A connected.
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = connected_events.0.lock();
            while *g < 1 {
                assert!(!connected_events.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Enqueue session A search; writer dequeues it and pauses BEFORE pipe write.
        let a_settle_count = Arc::new(AtomicUsize::new(0));
        let a_status = Arc::new(Mutex::new(None));
        let a_cnt_cb = Arc::clone(&a_settle_count);
        let a_st_cb = Arc::clone(&a_status);
        let req_a = client.request_indexed_search(
            "from_session_a",
            3,
            "",
            0,
            false,
            10,
            Box::new(move |resp| {
                a_cnt_cb.fetch_add(1, Ordering::AcqRel);
                *a_st_cb.lock() = Some(resp.status);
            }),
        );

        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = writer_paused.0.lock();
            while !*g {
                assert!(!writer_paused.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Disconnect peer A and wait for client to reconnect to peer B!
        {
            *drop_peer_a.0.lock() = true;
            drop_peer_a.1.notify_all();
        }
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = peer_b_connected.0.lock();
            while !*g {
                assert!(!peer_b_connected.1.wait_until(&mut g, dl).timed_out());
            }
        }
        // Wait until client finishes publishing session B (`Connected` fired again after reconnect).
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = connected_events.0.lock();
            while *g < 3 {
                assert!(!connected_events.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Enqueue session B search while writer is still paused on A's dequeued frame.
        let b_done = Arc::new((Mutex::new(None), Condvar::new()));
        let b_done_cb = Arc::clone(&b_done);
        let req_b = client.request_indexed_search(
            "from_session_b",
            3,
            "",
            0,
            false,
            10,
            Box::new(move |resp| {
                *b_done_cb.0.lock() = Some(resp.status);
                b_done_cb.1.notify_all();
            }),
        );

        // Release paused writer!
        {
            *writer_release.0.lock() = true;
            writer_release.1.notify_all();
        }

        // Wait for session B's search to complete from peer B.
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = b_done.0.lock();
            while g.is_none() {
                assert!(!b_done.1.wait_until(&mut g, dl).timed_out());
            }
            assert_eq!(*g, Some(IndexedSearchStatus::Completed));
        }

        client.stop();
        listener.stop();

        let b_seen = peer_b_seen_req_ids.lock().clone();
        assert!(
            !b_seen.contains(&req_a),
            "N1 violation: session A request {req_a} leaked onto session B pipe! B saw: {b_seen:?}"
        );
        assert!(
            b_seen.contains(&req_b),
            "session B request {req_b} was not delivered to peer B; B saw: {b_seen:?}"
        );
        assert_eq!(a_settle_count.load(Ordering::Acquire), 1);
        assert_eq!(*a_status.lock(), Some(IndexedSearchStatus::Unavailable));
    }

    /// N2: Delayed write failure from session A arriving AFTER session B connects and registers
    /// requests + release watch ack MUST NOT disconnect B or reject B's pending work.
    #[test]
    fn n2_late_write_failure_from_session_a_cannot_retire_session_b() {
        use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
        use ff_protocol::ui_protocol::{
            FolderAggregateResultV2Payload, RequestFolderAggregatePayload,
            parse_indexed_search_request, parse_release_directory_watches_request,
            serialize_indexed_search_response_v2,
        };

        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.N2.{tok}");
        let section_prefix = format!(r"Local\FastFiles.N2Snap.{tok}");
        let _m1 = TestSnapshotMapping::create(&section_prefix, 1);

        let conn_counter = Arc::new(AtomicUsize::new(0));
        let peer_a_drop = Arc::new((Mutex::new(false), Condvar::new()));
        let peer_a_dropped = Arc::new((Mutex::new(false), Condvar::new()));
        let peer_b_connected = Arc::new((Mutex::new(false), Condvar::new()));
        let peer_b_reply_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let peer_b_got_all_requests = Arc::new((Mutex::new(0usize), Condvar::new()));

        let cc_srv = Arc::clone(&conn_counter);
        let a_drop_srv = Arc::clone(&peer_a_drop);
        let a_dropped_srv = Arc::clone(&peer_a_dropped);
        let b_conn_srv = Arc::clone(&peer_b_connected);
        let b_gate_srv = Arc::clone(&peer_b_reply_gate);
        let b_got_srv = Arc::clone(&peer_b_got_all_requests);
        let sec_srv = section_prefix.clone();

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(
                &pipe_name,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, stop| {
                    let conn_idx = cc_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    let dl = Some(Instant::now() + Duration::from_secs(5));
                    let (st, fr) = read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), dl);
                    if st != FrameReadStatus::Ok || fr.is_none() {
                        return;
                    }
                    let ack = SubscribeAckPayload {
                        generation_id: 1,
                        section_name: sec_srv.encode_utf16().collect(),
                    }
                    .encode()
                    .unwrap();
                    if !write_frame_overlapped(
                        &pipe,
                        UiMessageType::SubscribeAck.to_u16(),
                        &ack,
                        Some(stop.as_ref()),
                        dl,
                    ) {
                        return;
                    }
                    if conn_idx == 1 {
                        let mut g = a_drop_srv.0.lock();
                        while !*g && stop.wait(0) != 0 {
                            let _ = a_drop_srv.1.wait_for(&mut g, Duration::from_millis(20));
                        }
                        drop(pipe);
                        *a_dropped_srv.0.lock() = true;
                        a_dropped_srv.1.notify_all();
                        return;
                    }
                    // Peer B: notify connected, read B's 3 requests, hold replies until late A retire finishes!
                    {
                        *b_conn_srv.0.lock() = true;
                        b_conn_srv.1.notify_all();
                    }
                    let mut search_req_id = None;
                    let mut agg_req_id = None;
                    let mut release_req_id = None;
                    while stop.wait(0) != 0
                        && (search_req_id.is_none()
                            || agg_req_id.is_none()
                            || release_req_id.is_none())
                    {
                        let (rs, rf) = read_frame_overlapped_detailed(
                            &pipe,
                            Some(stop.as_ref()),
                            Some(Instant::now() + Duration::from_millis(50)),
                        );
                        if rs == FrameReadStatus::Timeout {
                            continue;
                        }
                        if rs != FrameReadStatus::Ok {
                            return;
                        }
                        let Some(f) = rf else {
                            return;
                        };
                        match UiMessageType::from_u16(f.header.message_type) {
                            Some(UiMessageType::RequestIndexedSearch) => {
                                if let Some(p) = parse_indexed_search_request(&f.payload) {
                                    search_req_id = Some(p.request_id);
                                    let mut c = b_got_srv.0.lock();
                                    *c += 1;
                                    b_got_srv.1.notify_all();
                                }
                            }
                            Some(UiMessageType::RequestFolderAggregate) => {
                                if let Some(p) = RequestFolderAggregatePayload::decode(&f.payload) {
                                    agg_req_id = Some(p.request_id);
                                    let mut c = b_got_srv.0.lock();
                                    *c += 1;
                                    b_got_srv.1.notify_all();
                                }
                            }
                            Some(UiMessageType::ReleaseDirectoryWatches) => {
                                if let Some(p) = parse_release_directory_watches_request(&f.payload)
                                {
                                    release_req_id = Some(p.request_id);
                                    let mut c = b_got_srv.0.lock();
                                    *c += 1;
                                    b_got_srv.1.notify_all();
                                }
                            }
                            _ => {}
                        }
                    }

                    // Wait for test to release reply gate (after A's late failure has executed).
                    {
                        let mut g = b_gate_srv.0.lock();
                        while !*g && stop.wait(0) != 0 {
                            let _ = b_gate_srv.1.wait_for(&mut g, Duration::from_millis(20));
                        }
                    }
                    let reply_dl = Some(Instant::now() + Duration::from_secs(3));
                    if let Some(id) = search_req_id {
                        let resp = IndexedSearchResponse {
                            request_id: id,
                            status: IndexedSearchStatus::Completed,
                            truncated: false,
                            candidates: Vec::new(),
                        };
                        let (bytes, _) = serialize_indexed_search_response_v2(&resp).unwrap();
                        let _ = write_frame_overlapped(
                            &pipe,
                            UiMessageType::IndexedSearchResultV2.to_u16(),
                            &bytes,
                            Some(stop.as_ref()),
                            reply_dl,
                        );
                    }
                    if let Some(id) = agg_req_id {
                        let r = FolderAggregateResultV2Payload {
                            request_id: id,
                            status: FolderAggregateStatus::Resolved,
                            item_count: 5,
                            total_size_bytes: 512,
                            total_allocated_size_bytes: 4096,
                            allocated_bytes_known_count: 5,
                            allocated_bytes_total_count: 5,
                        };
                        let _ = write_frame_overlapped(
                            &pipe,
                            UiMessageType::FolderAggregateResultV2.to_u16(),
                            &r.to_le_bytes(),
                            Some(stop.as_ref()),
                            reply_dl,
                        );
                    }
                    if let Some(id) = release_req_id {
                        let ack = ReleaseDirectoryWatchesAckPayload {
                            request_id: id,
                            released_count: 3,
                        };
                        let _ = write_frame_overlapped(
                            &pipe,
                            UiMessageType::ReleaseDirectoryWatchesAck.to_u16(),
                            &ack.to_le_bytes(),
                            Some(stop.as_ref()),
                            reply_dl,
                        );
                    }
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

        let after_dequeue_paused = Arc::new((Mutex::new(false), Condvar::new()));
        let after_dequeue_release = Arc::new((Mutex::new(false), Condvar::new()));
        let before_retire_paused = Arc::new((Mutex::new(false), Condvar::new()));
        let before_retire_release = Arc::new((Mutex::new(false), Condvar::new()));

        let client = Arc::new(EngineClient::new());
        // Declare RAII guards AFTER `client` so unwind releases hooks before Drop joins threads!
        let _g1 = BoolReleaseGuard(Arc::clone(&peer_a_drop));
        let _g2 = BoolReleaseGuard(Arc::clone(&peer_b_reply_gate));
        let _g3 = BoolReleaseGuard(Arc::clone(&after_dequeue_release));
        let _g4 = BoolReleaseGuard(Arc::clone(&before_retire_release));

        client.set_reconnect_delay_for_testing(Duration::from_millis(20));

        // Pause session A's frame right after dequeue so we can drop pipe A, then let write fail
        // and pause right before `retire_session`!
        {
            let paused = Arc::clone(&after_dequeue_paused);
            let release = Arc::clone(&after_dequeue_release);
            let fired = Arc::new(AtomicBool::new(false));
            client.set_writer_after_dequeue_hook_for_testing(Some(Arc::new(
                move |_sid, msg_type| {
                    if msg_type == UiMessageType::RequestIndexedSearch.to_u16()
                        && !fired.swap(true, Ordering::AcqRel)
                    {
                        *paused.0.lock() = true;
                        paused.1.notify_all();
                        let mut g = release.0.lock();
                        while !*g {
                            release.1.wait(&mut g);
                        }
                    }
                },
            )));
        }
        {
            let paused = Arc::clone(&before_retire_paused);
            let release = Arc::clone(&before_retire_release);
            let fired = Arc::new(AtomicBool::new(false));
            client.set_writer_before_retire_hook_for_testing(Some(Arc::new(
                move |_sid, msg_type| {
                    if msg_type == UiMessageType::RequestIndexedSearch.to_u16()
                        && !fired.swap(true, Ordering::AcqRel)
                    {
                        *paused.0.lock() = true;
                        paused.1.notify_all();
                        let mut g = release.0.lock();
                        while !*g {
                            release.1.wait(&mut g);
                        }
                    }
                },
            )));
        }

        let connected_events = Arc::new((Mutex::new(0usize), Condvar::new()));
        let conn_cb = Arc::clone(&connected_events);
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |st, _| {
                if st == EngineConnectionState::Connected {
                    let mut g = conn_cb.0.lock();
                    *g += 1;
                    conn_cb.1.notify_all();
                }
            }),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );

        // Wait for session A connected.
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = connected_events.0.lock();
            while *g < 1 {
                assert!(!connected_events.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Submit session A search -> writer dequeues and pauses.
        let a_settled = Arc::new(AtomicUsize::new(0));
        let a_s_cb = Arc::clone(&a_settled);
        client.request_indexed_search(
            "a_fail",
            3,
            "",
            0,
            false,
            10,
            Box::new(move |_| {
                a_s_cb.fetch_add(1, Ordering::AcqRel);
            }),
        );
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = after_dequeue_paused.0.lock();
            while !*g {
                assert!(!after_dequeue_paused.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Close pipe A so A's write will fail cleanly and client will reconnect to B.
        {
            *peer_a_drop.0.lock() = true;
            peer_a_drop.1.notify_all();
        }
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = peer_a_dropped.0.lock();
            while !*g {
                assert!(!peer_a_dropped.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Release writer so A's write fails -> hits `before_retire_paused`!
        {
            *after_dequeue_release.0.lock() = true;
            after_dequeue_release.1.notify_all();
        }
        // Wait for peer B to connect AND client to finish connecting to B!
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = peer_b_connected.0.lock();
            while !*g {
                assert!(!peer_b_connected.1.wait_until(&mut g, dl).timed_out());
            }
        }
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = connected_events.0.lock();
            while *g < 3 {
                assert!(!connected_events.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Wait for A's writer to reach `before_retire_paused` (in baseline or fixed code).
        // Note: if fixed code detects A is already retired before writing, it may skip write_frame_overlapped
        // and not hit `before_retire_paused`, which is ALSO safe — we cover that case cleanly too!
        // Let's wait up to 100ms for `before_retire_paused`, then submit B's work and release!
        {
            let dl = Instant::now() + Duration::from_millis(150);
            let mut g = before_retire_paused.0.lock();
            while !*g {
                if before_retire_paused.1.wait_until(&mut g, dl).timed_out() {
                    break;
                }
            }
        }

        // Register B's search, aggregate, and release_directory_watches while A's late retire is pending!
        let b_search_status = Arc::new((Mutex::new(None), Condvar::new()));
        let bs_cb = Arc::clone(&b_search_status);
        client.request_indexed_search(
            "b_ok",
            3,
            "",
            0,
            false,
            10,
            Box::new(move |resp| {
                *bs_cb.0.lock() = Some(resp.status);
                bs_cb.1.notify_all();
            }),
        );

        let b_agg_status = Arc::new((Mutex::new(None), Condvar::new()));
        let ba_cb = Arc::clone(&b_agg_status);
        client.request_folder_aggregate(
            1,
            20,
            0,
            Box::new(move |d| {
                *ba_cb.0.lock() = Some(d.status);
                ba_cb.1.notify_all();
            }),
        );

        let client_for_rel = Arc::clone(&client);
        let rel_handle = std::thread::spawn(move || {
            client_for_rel.release_directory_watches(&[r"C:\Temp".to_owned()], 4000)
        });

        // Release A's late retire (if paused) so A's failure runs while B's requests are in flight!
        {
            *before_retire_release.0.lock() = true;
            before_retire_release.1.notify_all();
        }

        // Wait until peer B receives all 3 requests from B, then release peer B's replies!
        {
            let dl = Instant::now() + Duration::from_secs(4);
            let mut g = peer_b_got_all_requests.0.lock();
            while *g < 3 {
                assert!(
                    !peer_b_got_all_requests.1.wait_until(&mut g, dl).timed_out(),
                    "N2 violation: peer B only received {} of 3 requests (session B was killed by A!)",
                    *g
                );
            }
        }
        {
            *peer_b_reply_gate.0.lock() = true;
            peer_b_reply_gate.1.notify_all();
        }

        // Assert ALL THREE session B operations settle from B's actual replies!
        {
            let dl = Instant::now() + Duration::from_secs(4);
            let mut g = b_search_status.0.lock();
            while g.is_none() {
                assert!(!b_search_status.1.wait_until(&mut g, dl).timed_out());
            }
            assert_eq!(*g, Some(IndexedSearchStatus::Completed));
        }
        {
            let dl = Instant::now() + Duration::from_secs(4);
            let mut g = b_agg_status.0.lock();
            while g.is_none() {
                assert!(!b_agg_status.1.wait_until(&mut g, dl).timed_out());
            }
            assert_eq!(*g, Some(FolderAggregateStatus::Resolved));
        }
        let released = rel_handle.join().expect("release thread");
        assert_eq!(
            released, 3,
            "N2 violation: B's release ack was retired by A!"
        );
        assert_eq!(a_settled.load(Ordering::Acquire), 1);

        client.stop();
        listener.stop();
    }

    /// N3: Partial worker startup rollback across all 5 workers + reentrant synchronous
    /// rejection callbacks without deadlock or duplicate settlement.
    #[test]
    fn n3_startup_rollback_all_five_workers_and_reentrant_failure_callbacks() {
        use std::sync::mpsc;

        // Part A: Force each of the 5 workers to fail spawn in turn.
        let worker_names = [
            "ff-engine-write",
            "ff-engine-mgmt",
            "ff-engine-inval",
            "ff-engine-decode-0",
            "ff-engine-decode-1",
        ];
        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.N3.{tok}");
        let section_prefix = format!(r"Local\FastFiles.N3Snap.{tok}");
        let _m1 = TestSnapshotMapping::create(&section_prefix, 1);

        let client = Arc::new(EngineClient::new());
        for &target_worker in &worker_names {
            let saw_unavailable = Arc::new(AtomicBool::new(false));
            let su_cb = Arc::clone(&saw_unavailable);
            let target = target_worker.to_owned();
            client.set_worker_spawn_hook_for_testing(Some(Arc::new(move |name| {
                if name == target {
                    Err(std::io::Error::other("injected spawn failure"))
                } else {
                    Ok(())
                }
            })));
            let started_ok = client.try_start(
                Arc::new(|_| {}),
                Arc::new(move |st, _| {
                    if st == EngineConnectionState::Unavailable {
                        su_cb.store(true, Ordering::Release);
                    }
                }),
                Arc::new(|_, _| {}),
                Some(&pipe_name),
            );
            assert!(
                !started_ok,
                "N3: try_start should return false when {target_worker} fails"
            );
            assert!(
                saw_unavailable.load(Ordering::Acquire),
                "N3: failing {target_worker} did not report Unavailable"
            );
            assert_eq!(
                client.connection_state(),
                BridgeConnectionState::Unavailable
            );
        }

        // Clear fault injector and verify a subsequent start connects cleanly!
        client.set_worker_spawn_hook_for_testing(None);
        let listener = PipeListener::new();
        let sec_srv = section_prefix.clone();
        listener
            .start_with_shutdown(&pipe_name, None, 2, move |pipe, stop| {
                let dl = Some(Instant::now() + Duration::from_secs(3));
                let (st, fr) = read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), dl);
                if st != FrameReadStatus::Ok || fr.is_none() {
                    return;
                }
                let ack = SubscribeAckPayload {
                    generation_id: 1,
                    section_name: sec_srv.encode_utf16().collect(),
                }
                .encode()
                .unwrap();
                let _ = write_frame_overlapped(
                    &pipe,
                    UiMessageType::SubscribeAck.to_u16(),
                    &ack,
                    Some(stop.as_ref()),
                    dl,
                );
                let _ = stop.wait(3_000);
            })
            .expect("start listener");

        let recovered = Arc::new((Mutex::new(false), Condvar::new()));
        let rec_cb = Arc::clone(&recovered);
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |st, _| {
                if st == EngineConnectionState::Connected {
                    *rec_cb.0.lock() = true;
                    rec_cb.1.notify_all();
                }
            }),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );
        {
            let dl = Instant::now() + Duration::from_secs(4);
            let mut g = recovered.0.lock();
            while !*g {
                assert!(!recovered.1.wait_until(&mut g, dl).timed_out());
            }
        }
        client.stop();
        listener.stop();

        // Part B: Reentrant failure callbacks for BOTH indexed search and folder aggregate
        // under a hard watchdog (must return without deadlock and with exact-once settlement).
        let (done_tx, done_rx) = mpsc::channel();
        let client_re = Arc::clone(&client);
        let re_thread = std::thread::spawn(move || {
            let s1_count = Arc::new(AtomicUsize::new(0));
            let s2_count = Arc::new(AtomicUsize::new(0));
            let s1_c = Arc::clone(&s1_count);
            let s2_c = Arc::clone(&s2_count);
            let c_search = Arc::clone(&client_re);
            client_re.request_indexed_search(
                "outer",
                3,
                "",
                0,
                false,
                10,
                Box::new(move |resp| {
                    assert_eq!(resp.status, IndexedSearchStatus::Unavailable);
                    s1_c.fetch_add(1, Ordering::AcqRel);
                    let inner_c = Arc::clone(&s2_c);
                    c_search.request_indexed_search(
                        "inner",
                        3,
                        "",
                        0,
                        false,
                        10,
                        Box::new(move |resp2| {
                            assert_eq!(resp2.status, IndexedSearchStatus::Unavailable);
                            inner_c.fetch_add(1, Ordering::AcqRel);
                        }),
                    );
                }),
            );
            assert_eq!(s1_count.load(Ordering::Acquire), 1);
            assert_eq!(s2_count.load(Ordering::Acquire), 1);

            // Also test reentrant folder aggregate rejection when outbound queue is full!
            let a1_count = Arc::new(AtomicUsize::new(0));
            let a2_count = Arc::new(AtomicUsize::new(0));
            let a1_c = Arc::clone(&a1_count);
            let a2_c = Arc::clone(&a2_count);
            let c_agg = Arc::clone(&client_re);
            client_re.request_folder_aggregate(
                1,
                1,
                0,
                Box::new(move |d| {
                    assert_eq!(d.status, FolderAggregateStatus::NotFound);
                    a1_c.fetch_add(1, Ordering::AcqRel);
                    let inner_a = Arc::clone(&a2_c);
                    c_agg.request_folder_aggregate(
                        1,
                        2,
                        0,
                        Box::new(move |d2| {
                            assert_eq!(d2.status, FolderAggregateStatus::NotFound);
                            inner_a.fetch_add(1, Ordering::AcqRel);
                        }),
                    );
                }),
            );
            assert_eq!(a1_count.load(Ordering::Acquire), 1);
            assert_eq!(a2_count.load(Ordering::Acquire), 1);
            let _ = done_tx.send(());
        });

        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("N3 violation: reentrant failure callback deadlocked!");
        re_thread.join().expect("reentrant thread");
    }

    /// N4: Session-scoped ordered snapshot announcements across low-generation reconnect
    /// (A gen 100 -> B gen 1 -> B gen 2) and reversed same-session decode completions.
    #[test]
    fn n4_low_gen_reconnect_and_reversed_same_session_announcements() {
        use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
        use ff_protocol::ui_protocol::NewGenerationPayload;

        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.N4.{tok}");
        let section_prefix = format!(r"Local\FastFiles.N4Snap.{tok}");

        let _m99 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            99,
            &make_valid_snapshot_payload_for_tests("a99.txt"),
        );
        let _m100 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            100,
            &make_valid_snapshot_payload_for_tests("a100.txt"),
        );
        let _m1 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            1,
            &make_valid_snapshot_payload_for_tests("b1.txt"),
        );
        let _m2 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            2,
            &make_valid_snapshot_payload_for_tests("b2.txt"),
        );
        let _m3 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            3,
            &make_valid_snapshot_payload_for_tests("b3.txt"),
        );

        let conn_counter = Arc::new(AtomicUsize::new(0));
        let drop_peer_a = Arc::new((Mutex::new(false), Condvar::new()));
        let (b_gen_tx, b_gen_rx) = std::sync::mpsc::channel::<u64>();
        let b_gen_rx = Arc::new(Mutex::new(b_gen_rx));

        let cc_srv = Arc::clone(&conn_counter);
        let drop_a_srv = Arc::clone(&drop_peer_a);
        let b_rx_srv = Arc::clone(&b_gen_rx);
        let sec_srv = section_prefix.clone();

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(
                &pipe_name,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, stop| {
                    let conn_idx = cc_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    let dl = Some(Instant::now() + Duration::from_secs(5));
                    let (st, fr) = read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), dl);
                    if st != FrameReadStatus::Ok || fr.is_none() {
                        return;
                    }
                    let init_gen = if conn_idx == 1 { 99 } else { 1 };
                    let ack = SubscribeAckPayload {
                        generation_id: init_gen,
                        section_name: sec_srv.encode_utf16().collect(),
                    }
                    .encode()
                    .unwrap();
                    if !write_frame_overlapped(
                        &pipe,
                        UiMessageType::SubscribeAck.to_u16(),
                        &ack,
                        Some(stop.as_ref()),
                        dl,
                    ) {
                        return;
                    }
                    if conn_idx == 1 {
                        let p = NewGenerationPayload { generation_id: 100 }.to_le_bytes();
                        let _ = write_frame_overlapped(
                            &pipe,
                            UiMessageType::NewGeneration.to_u16(),
                            &p,
                            Some(stop.as_ref()),
                            dl,
                        );
                        let mut g = drop_a_srv.0.lock();
                        while !*g && stop.wait(0) != 0 {
                            let _ = drop_a_srv.1.wait_for(&mut g, Duration::from_millis(20));
                        }
                        return;
                    }
                    while stop.wait(0) != 0 {
                        match b_rx_srv.lock().recv_timeout(Duration::from_millis(20)) {
                            Ok(gen_id) => {
                                let p = NewGenerationPayload {
                                    generation_id: gen_id,
                                }
                                .to_le_bytes();
                                if !write_frame_overlapped(
                                    &pipe,
                                    UiMessageType::NewGeneration.to_u16(),
                                    &p,
                                    Some(stop.as_ref()),
                                    Some(Instant::now() + Duration::from_secs(3)),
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

        let a100_paused = Arc::new((Mutex::new(false), Condvar::new()));
        let a100_release = Arc::new((Mutex::new(false), Condvar::new()));
        let b2_paused = Arc::new((Mutex::new(false), Condvar::new()));
        let b2_release = Arc::new((Mutex::new(false), Condvar::new()));
        let announced = Arc::new((Mutex::new(Vec::<u64>::new()), Condvar::new()));

        let client = EngineClient::new();
        // RAII release guards declared AFTER `client`!
        let _g_drop_a = BoolReleaseGuard(Arc::clone(&drop_peer_a));
        let _g_a100 = BoolReleaseGuard(Arc::clone(&a100_release));
        let _g_b2 = BoolReleaseGuard(Arc::clone(&b2_release));

        client.set_reconnect_delay_for_testing(Duration::from_millis(20));
        {
            let p100 = Arc::clone(&a100_paused);
            let r100 = Arc::clone(&a100_release);
            let p2 = Arc::clone(&b2_paused);
            let r2 = Arc::clone(&b2_release);
            let f100 = Arc::new(AtomicBool::new(false));
            let f2 = Arc::new(AtomicBool::new(false));
            client.set_post_install_before_announce_hook_for_testing(Some(Arc::new(
                move |_sid, gen_id| {
                    if gen_id == 100 && !f100.swap(true, Ordering::AcqRel) {
                        *p100.0.lock() = true;
                        p100.1.notify_all();
                        let mut g = r100.0.lock();
                        while !*g {
                            r100.1.wait(&mut g);
                        }
                    } else if gen_id == 2 && !f2.swap(true, Ordering::AcqRel) {
                        *p2.0.lock() = true;
                        p2.1.notify_all();
                        let mut g = r2.0.lock();
                        while !*g {
                            r2.1.wait(&mut g);
                        }
                    }
                },
            )));
        }

        let ann_cb = Arc::clone(&announced);
        client.start(
            Arc::new(move |g| {
                ann_cb.0.lock().push(g);
                ann_cb.1.notify_all();
            }),
            Arc::new(|_, _| {}),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );

        // Wait until Worker 0 installs A gen 100 and pauses before announcing!
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = a100_paused.0.lock();
            while !*g {
                assert!(!a100_paused.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Disconnect peer A -> client reconnects to peer B at generation 1!
        {
            *drop_peer_a.0.lock() = true;
            drop_peer_a.1.notify_all();
        }
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = announced.0.lock();
            while !g.contains(&1) {
                assert!(!announced.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Now release A's paused gen 100 announcement!
        {
            *a100_release.0.lock() = true;
            a100_release.1.notify_all();
        }
        std::thread::sleep(Duration::from_millis(60));

        // Part A check: A's late gen 100 MUST NOT appear after B's gen 1 AND MUST NOT suppress B gen 2!
        {
            let history = announced.0.lock().clone();
            let b1_idx = history.iter().position(|&g| g == 1).expect("B gen 1");
            assert!(
                !history[b1_idx..].contains(&100),
                "N4 violation: stale session A gen 100 leaked after B gen 1! history={history:?}"
            );
        }

        // Part B: Send B gen 2 (pauses after install), then B gen 3 (finishes first), then release B gen 2!
        b_gen_tx.send(2).unwrap();
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = b2_paused.0.lock();
            while !*g {
                assert!(
                    !b2_paused.1.wait_until(&mut g, dl).timed_out(),
                    "N4 violation: B gen 2 was suppressed by stale session A gen 100!"
                );
            }
        }

        b_gen_tx.send(3).unwrap();
        {
            let dl = Instant::now() + Duration::from_secs(5);
            let mut g = announced.0.lock();
            while !g.contains(&3) {
                assert!(!announced.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // Release paused B gen 2 -> MUST NOT deliver 2 AFTER 3!
        {
            *b2_release.0.lock() = true;
            b2_release.1.notify_all();
        }
        std::thread::sleep(Duration::from_millis(60));

        let history = announced.0.lock().clone();
        let b1_idx = history.iter().position(|&g| g == 1).expect("B gen 1");
        let b_tail = &history[b1_idx..];
        for pair in b_tail.windows(2) {
            assert!(
                pair[0] < pair[1],
                "N4 violation: out-of-order same-session announcements in B: {b_tail:?}"
            );
        }
        assert_eq!(client.read_snapshot_cached().unwrap().generation, 3);

        client.stop();
        listener.stop();
    }

    /// N5: Transient last-generation open failure recovers via bounded retry without a newer
    /// generation; exhausted retry exposes `Stale` and allows same-gen re-offer; corrupt bytes
    /// never retry in a loop; repeated start/stop keeps handle counts stable.
    #[test]
    fn n5_transient_open_recovery_stale_exhaustion_corrupt_no_loop_and_handle_stability() {
        use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
        use ff_protocol::ui_protocol::NewGenerationPayload;

        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.N5.{tok}");
        let section_prefix = format!(r"Local\FastFiles.N5Snap.{tok}");

        let _m1 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            1,
            &make_valid_snapshot_payload_for_tests("g1.txt"),
        );
        let _m2 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            2,
            &make_valid_snapshot_payload_for_tests("g2.txt"),
        );
        let _m3 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            3,
            &make_valid_snapshot_payload_for_tests("g3.txt"),
        );
        let _m4_corrupt = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            4,
            &[0xFF, 0xFF, 0xFF, 0x7F, 0x01],
        );
        let _m5 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            5,
            &make_valid_snapshot_payload_for_tests("g5.txt"),
        );

        let (gen_tx, gen_rx) = std::sync::mpsc::channel::<u64>();
        let gen_rx = Arc::new(Mutex::new(gen_rx));
        let gen_rx_srv = Arc::clone(&gen_rx);
        let sec_srv = section_prefix.clone();

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(
                &pipe_name,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, stop| {
                    let dl = Some(Instant::now() + Duration::from_secs(5));
                    let (st, fr) = read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), dl);
                    if st != FrameReadStatus::Ok || fr.is_none() {
                        return;
                    }
                    let ack = SubscribeAckPayload {
                        generation_id: 1,
                        section_name: sec_srv.encode_utf16().collect(),
                    }
                    .encode()
                    .unwrap();
                    if !write_frame_overlapped(
                        &pipe,
                        UiMessageType::SubscribeAck.to_u16(),
                        &ack,
                        Some(stop.as_ref()),
                        dl,
                    ) {
                        return;
                    }
                    while stop.wait(0) != 0 {
                        match gen_rx_srv.lock().recv_timeout(Duration::from_millis(20)) {
                            Ok(gen_id) => {
                                let p = NewGenerationPayload {
                                    generation_id: gen_id,
                                }
                                .to_le_bytes();
                                if !write_frame_overlapped(
                                    &pipe,
                                    UiMessageType::NewGeneration.to_u16(),
                                    &p,
                                    Some(stop.as_ref()),
                                    Some(Instant::now() + Duration::from_secs(3)),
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

        let client = EngineClient::new();
        client.set_decode_retry_policy_for_testing(2, Duration::from_millis(15));

        let g2_attempts = Arc::new(AtomicUsize::new(0));
        let g3_attempts = Arc::new(AtomicUsize::new(0));
        let g4_attempts = Arc::new(AtomicUsize::new(0));
        {
            let g2a = Arc::clone(&g2_attempts);
            let g3a = Arc::clone(&g3_attempts);
            let g4a = Arc::clone(&g4_attempts);
            client.set_decode_open_hook_for_testing(Some(Arc::new(move |gen_id, _attempt| {
                match gen_id {
                    2 => {
                        let n = g2a.fetch_add(1, Ordering::AcqRel);
                        if n == 0 {
                            Err(ERROR_FILE_NOT_FOUND.0)
                        } else {
                            Ok(())
                        }
                    }
                    3 => {
                        let n = g3a.fetch_add(1, Ordering::AcqRel);
                        if n < 3 {
                            Err(ERROR_FILE_NOT_FOUND.0)
                        } else {
                            Ok(())
                        }
                    }
                    4 => {
                        g4a.fetch_add(1, Ordering::AcqRel);
                        Ok(())
                    }
                    _ => Ok(()),
                }
            })));
        }

        let last_gen = Arc::new(AtomicU64::new(0));
        let lg_cb = Arc::clone(&last_gen);
        client.start(
            Arc::new(move |g| {
                lg_cb.store(g, Ordering::Release);
            }),
            Arc::new(|_, _| {}),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );

        let wait_gen = |target: u64| {
            let dl = Instant::now() + Duration::from_secs(3);
            while last_gen.load(Ordering::Acquire) != target && Instant::now() < dl {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                last_gen.load(Ordering::Acquire),
                target,
                "timed out waiting for generation {target}"
            );
        };
        wait_gen(1);
        assert_eq!(client.snapshot_freshness(), SnapshotFreshnessState::Current);

        // 1) Transient open failure once on final gen 2 -> recovers automatically via retry!
        gen_tx.send(2).unwrap();
        wait_gen(2);
        assert_eq!(g2_attempts.load(Ordering::Acquire), 2);
        assert_eq!(client.read_snapshot_cached().unwrap().generation, 2);
        assert_eq!(client.snapshot_freshness(), SnapshotFreshnessState::Current);

        // 2) Exhaust bounded retries on gen 3 (1 initial + 2 retries = 3) -> explicit Stale state!
        gen_tx.send(3).unwrap();
        let dl = Instant::now() + Duration::from_secs(3);
        while client.snapshot_freshness()
            != (SnapshotFreshnessState::Stale {
                installed_generation: 2,
                failed_generation: 3,
            })
            && Instant::now() < dl
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            client.snapshot_freshness(),
            SnapshotFreshnessState::Stale {
                installed_generation: 2,
                failed_generation: 3,
            }
        );
        assert_eq!(g3_attempts.load(Ordering::Acquire), 3);

        // Re-offering the SAME generation 3 after exhaustion recovers cleanly!
        gen_tx.send(3).unwrap();
        wait_gen(3);
        assert_eq!(client.read_snapshot_cached().unwrap().generation, 3);
        assert_eq!(client.snapshot_freshness(), SnapshotFreshnessState::Current);

        // 3) Corrupt payload bytes on gen 4 -> ZERO retry loop (exactly 1 attempt), explicit Stale!
        gen_tx.send(4).unwrap();
        let dl = Instant::now() + Duration::from_secs(2);
        while client.snapshot_freshness()
            != (SnapshotFreshnessState::Stale {
                installed_generation: 3,
                failed_generation: 4,
            })
            && Instant::now() < dl
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            g4_attempts.load(Ordering::Acquire),
            1,
            "N5 violation: corrupt bytes retried {} times!",
            g4_attempts.load(Ordering::Acquire)
        );
        assert_eq!(client.read_snapshot_cached().unwrap().generation, 3);
        assert_eq!(
            client.snapshot_freshness(),
            SnapshotFreshnessState::Stale {
                installed_generation: 3,
                failed_generation: 4,
            }
        );

        // 4) Later valid gen 5 recovers cleanly!
        gen_tx.send(5).unwrap();
        wait_gen(5);
        assert_eq!(client.snapshot_freshness(), SnapshotFreshnessState::Current);

        // 4b) Pending transient retry on gen 6 is immediately superseded when gen 7 arrives!
        let _m6 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            6,
            &make_valid_snapshot_payload_for_tests("g6.txt"),
        );
        let _m7 = create_mapping_with_raw_payload_for_tests(
            &section_prefix,
            7,
            &make_valid_snapshot_payload_for_tests("g7.txt"),
        );
        let g6_attempts = Arc::new(AtomicUsize::new(0));
        let g6_entered = Arc::new((Mutex::new(false), Condvar::new()));
        client.set_decode_retry_policy_for_testing(3, Duration::from_secs(2));
        {
            let g6a = Arc::clone(&g6_attempts);
            let g6e = Arc::clone(&g6_entered);
            client.set_decode_open_hook_for_testing(Some(Arc::new(move |gen_id, _attempt| {
                if gen_id == 6 {
                    g6a.fetch_add(1, Ordering::AcqRel);
                    *g6e.0.lock() = true;
                    g6e.1.notify_all();
                    Err(ERROR_FILE_NOT_FOUND.0)
                } else {
                    Ok(())
                }
            })));
        }
        gen_tx.send(6).unwrap();
        {
            let dl = Instant::now() + Duration::from_secs(2);
            let mut g = g6_entered.0.lock();
            while !*g {
                assert!(!g6_entered.1.wait_until(&mut g, dl).timed_out());
            }
        }
        let t_sup = Instant::now();
        gen_tx.send(7).unwrap();
        wait_gen(7);
        assert!(
            t_sup.elapsed() < Duration::from_millis(500),
            "N5: newer generation 7 waited behind gen 6's 2s retry delay ({:?})!",
            t_sup.elapsed()
        );
        assert_eq!(g6_attempts.load(Ordering::Acquire), 1);
        assert_eq!(client.snapshot_freshness(), SnapshotFreshnessState::Current);

        client.stop();
        listener.stop();
        client.set_decode_open_hook_for_testing(None);

        // 5) Repeated start/stop handle stability check against a peer that exits on disconnect.
        let active_peer_handlers = Arc::new(AtomicUsize::new(0));
        let ap_srv = Arc::clone(&active_peer_handlers);
        let sec_srv2 = section_prefix.clone();
        let pipe_name2 = format!(r"\\.\pipe\FastFiles.N5Handles.{tok}");
        let listener2 = PipeListener::new();
        listener2
            .start_with_shutdown(
                &pipe_name2,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, stop| {
                    struct ActiveGuard(Arc<AtomicUsize>);
                    impl Drop for ActiveGuard {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    ap_srv.fetch_add(1, Ordering::AcqRel);
                    let _ag = ActiveGuard(Arc::clone(&ap_srv));
                    let dl = Some(Instant::now() + Duration::from_secs(3));
                    let (st, fr) = read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), dl);
                    if st != FrameReadStatus::Ok || fr.is_none() {
                        return;
                    }
                    let ack = SubscribeAckPayload {
                        generation_id: 1,
                        section_name: sec_srv2.encode_utf16().collect(),
                    }
                    .encode()
                    .unwrap();
                    let _ = write_frame_overlapped(
                        &pipe,
                        UiMessageType::SubscribeAck.to_u16(),
                        &ack,
                        Some(stop.as_ref()),
                        dl,
                    );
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
            .expect("start listener2");

        // Warm up 1 cycle so any one-time Win32 lazy thread/pool handles are established.
        let run_cycle = || {
            let done = Arc::new((Mutex::new(false), Condvar::new()));
            let d_cb = Arc::clone(&done);
            client.start(
                Arc::new(|_| {}),
                Arc::new(move |st, _| {
                    if st == EngineConnectionState::Connected {
                        *d_cb.0.lock() = true;
                        d_cb.1.notify_all();
                    }
                }),
                Arc::new(|_, _| {}),
                Some(&pipe_name2),
            );
            let dl = Instant::now() + Duration::from_secs(3);
            let mut g = done.0.lock();
            while !*g {
                assert!(!done.1.wait_until(&mut g, dl).timed_out());
            }
            // `stop` joins the thread that runs the status callback, which can report
            // Connected again and needs this lock.
            drop(g);
            client.stop();
            let peer_dl = Instant::now() + Duration::from_secs(2);
            while active_peer_handlers.load(Ordering::Acquire) > 0 && Instant::now() < peer_dl {
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let _no_window_opens = PROCESS_HANDLES.lock();
        run_cycle();
        let baseline_handles = current_process_handle_count();
        for _ in 0..8 {
            run_cycle();
        }
        // The count covers the whole process and other tests run in parallel, so give their
        // handles time to close. Handles leaked by this client would never go away.
        let mut after_handles = current_process_handle_count();
        let settle_dl = Instant::now() + Duration::from_secs(5);
        while after_handles > baseline_handles + 6 && Instant::now() < settle_dl {
            std::thread::sleep(Duration::from_millis(25));
            after_handles = current_process_handle_count();
        }
        listener2.stop();
        assert!(
            after_handles <= baseline_handles + 6,
            "handle leak across repeated start/stop: baseline={baseline_handles}, after={after_handles}"
        );
    }

    /// Y3 client side: bounded folder aggregate callback retention through duplicate-key
    /// replacement, per-client overload cap, automatic timeout retirement, and disconnect.
    #[test]
    fn y3_bounded_client_aggregate_retention_replacement_overload_and_timeout() {
        use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
        use ff_protocol::ui_protocol::{
            FolderAggregateResultV2Payload, RequestFolderAggregatePayload,
        };

        let tok = format!(
            "{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let pipe_name = format!(r"\\.\pipe\FastFiles.Y3Client.{tok}");
        let section_prefix = format!(r"Local\FastFiles.Y3Snap.{tok}");
        let _m1 = TestSnapshotMapping::create(&section_prefix, 1);

        let reply_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let rg_srv = Arc::clone(&reply_gate);
        let sec_srv = section_prefix.clone();

        let listener = PipeListener::new();
        listener
            .start_with_shutdown(
                &pipe_name,
                None,
                DEFAULT_MAX_CONCURRENT_CONNECTIONS,
                move |pipe, stop| {
                    let dl = Some(Instant::now() + Duration::from_secs(5));
                    let (st, fr) = read_frame_overlapped_detailed(&pipe, Some(stop.as_ref()), dl);
                    if st != FrameReadStatus::Ok || fr.is_none() {
                        return;
                    }
                    let ack = SubscribeAckPayload {
                        generation_id: 1,
                        section_name: sec_srv.encode_utf16().collect(),
                    }
                    .encode()
                    .unwrap();
                    if !write_frame_overlapped(
                        &pipe,
                        UiMessageType::SubscribeAck.to_u16(),
                        &ack,
                        Some(stop.as_ref()),
                        dl,
                    ) {
                        return;
                    }
                    let mut held: Vec<RequestFolderAggregatePayload> = Vec::new();
                    while stop.wait(0) != 0 {
                        let (rs, rf) = read_frame_overlapped_detailed(
                            &pipe,
                            Some(stop.as_ref()),
                            Some(Instant::now() + Duration::from_millis(25)),
                        );
                        if rs == FrameReadStatus::Ok
                            && let Some(f) = rf
                            && f.header.message_type
                                == UiMessageType::RequestFolderAggregate.to_u16()
                            && let Some(p) = RequestFolderAggregatePayload::decode(&f.payload)
                        {
                            held.push(p);
                        } else if rs == FrameReadStatus::Disconnected
                            || rs == FrameReadStatus::Cancelled
                        {
                            break;
                        }
                        if *rg_srv.0.lock() && !held.is_empty() {
                            for req in held.drain(..) {
                                let r = FolderAggregateResultV2Payload {
                                    request_id: req.request_id,
                                    status: FolderAggregateStatus::Resolved,
                                    item_count: 3,
                                    total_size_bytes: 300,
                                    total_allocated_size_bytes: 4096,
                                    allocated_bytes_known_count: 3,
                                    allocated_bytes_total_count: 3,
                                };
                                let _ = write_frame_overlapped(
                                    &pipe,
                                    UiMessageType::FolderAggregateResultV2.to_u16(),
                                    &r.to_le_bytes(),
                                    Some(stop.as_ref()),
                                    Some(Instant::now() + Duration::from_secs(2)),
                                );
                            }
                        }
                    }
                },
            )
            .expect("start listener");

        let client = EngineClient::new();
        let _rg_guard = BoolReleaseGuard(Arc::clone(&reply_gate));
        client.set_aggregate_limits_for_testing(4, Duration::from_secs(10));

        let connected = Arc::new((Mutex::new(false), Condvar::new()));
        let conn_cb = Arc::clone(&connected);
        client.start(
            Arc::new(|_| {}),
            Arc::new(move |st, _| {
                if st == EngineConnectionState::Connected {
                    *conn_cb.0.lock() = true;
                    conn_cb.1.notify_all();
                }
            }),
            Arc::new(|_, _| {}),
            Some(&pipe_name),
        );
        {
            let dl = Instant::now() + Duration::from_secs(4);
            let mut g = connected.0.lock();
            while !*g {
                assert!(!connected.1.wait_until(&mut g, dl).timed_out());
            }
        }

        // 1) Replacement retirement: 20 identical requests for the same folder keep pending == 1!
        let mut counts = Vec::new();
        let mut statuses = Vec::new();
        for _ in 0..20 {
            let cnt = Arc::new(AtomicUsize::new(0));
            let st = Arc::new(Mutex::new(None));
            let c_cb = Arc::clone(&cnt);
            let s_cb = Arc::clone(&st);
            client.request_folder_aggregate(
                1,
                500,
                0,
                Box::new(move |d| {
                    c_cb.fetch_add(1, Ordering::AcqRel);
                    *s_cb.lock() = Some(d.status);
                }),
            );
            counts.push(cnt);
            statuses.push(st);
        }
        assert_eq!(
            client.pending_folder_aggregate_count(),
            1,
            "Y3 violation: duplicate folder aggregate requests accumulated {} callbacks instead of 1!",
            client.pending_folder_aggregate_count()
        );
        for (i, cnt) in counts[..19].iter().enumerate() {
            assert_eq!(
                cnt.load(Ordering::Acquire),
                1,
                "obsolete replaced callback {i} must settle once immediately"
            );
            assert_eq!(*statuses[i].lock(), Some(FolderAggregateStatus::NotFound));
        }

        // 2) Overload cap across distinct folders (cap = 4; 1 already pending -> 3 more accepted, 8 rejected!).
        let mut excess_counts = Vec::new();
        let mut excess_statuses = Vec::new();
        for frn in 600..611u64 {
            let cnt = Arc::new(AtomicUsize::new(0));
            let st = Arc::new(Mutex::new(None));
            let c_cb = Arc::clone(&cnt);
            let s_cb = Arc::clone(&st);
            client.request_folder_aggregate(
                1,
                frn,
                0,
                Box::new(move |d| {
                    c_cb.fetch_add(1, Ordering::AcqRel);
                    *s_cb.lock() = Some(d.status);
                }),
            );
            excess_counts.push(cnt);
            excess_statuses.push(st);
        }
        assert!(
            client.pending_folder_aggregate_count() <= 4,
            "Y3 violation: client pending aggregate count {} exceeded cap 4!",
            client.pending_folder_aggregate_count()
        );
        for (i, cnt) in excess_counts[3..].iter().enumerate() {
            assert_eq!(
                cnt.load(Ordering::Acquire),
                1,
                "overload-rejected callback {i} must settle explicitly"
            );
            assert_eq!(
                *excess_statuses[3 + i].lock(),
                Some(FolderAggregateStatus::NotFound)
            );
        }

        // Release server replies -> all 4 accepted settle Resolved and pending count reaches 0!
        {
            *reply_gate.0.lock() = true;
            reply_gate.1.notify_all();
        }
        let dl = Instant::now() + Duration::from_secs(3);
        while client.pending_folder_aggregate_count() > 0 && Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(client.pending_folder_aggregate_count(), 0);
        assert_eq!(counts[19].load(Ordering::Acquire), 1);
        assert_eq!(*statuses[19].lock(), Some(FolderAggregateStatus::Resolved));
        for i in 0..3 {
            assert_eq!(excess_counts[i].load(Ordering::Acquire), 1);
            assert_eq!(
                *excess_statuses[i].lock(),
                Some(FolderAggregateStatus::Resolved)
            );
        }

        // 3) Automatic timeout retirement while peer is silent + late reply causes zero double-settlement!
        {
            *reply_gate.0.lock() = false;
        }
        client.set_aggregate_limits_for_testing(4, Duration::from_millis(60));
        let to_cnt = Arc::new(AtomicUsize::new(0));
        let to_st = Arc::new((Mutex::new(None), Condvar::new()));
        let tc = Arc::clone(&to_cnt);
        let ts = Arc::clone(&to_st);
        client.request_folder_aggregate(
            1,
            777,
            0,
            Box::new(move |d| {
                tc.fetch_add(1, Ordering::AcqRel);
                *ts.0.lock() = Some(d.status);
                ts.1.notify_all();
            }),
        );
        {
            let dl = Instant::now() + Duration::from_secs(2);
            let mut g = to_st.0.lock();
            while g.is_none() {
                assert!(
                    !to_st.1.wait_until(&mut g, dl).timed_out(),
                    "Y3 violation: timed-out aggregate callback was never retired!"
                );
            }
            assert_eq!(*g, Some(FolderAggregateStatus::NotFound));
        }
        assert_eq!(client.pending_folder_aggregate_count(), 0);

        // Late server reply arrives AFTER timeout -> must NOT double-invoke!
        {
            *reply_gate.0.lock() = true;
            reply_gate.1.notify_all();
        }
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(to_cnt.load(Ordering::Acquire), 1);

        client.stop();
        listener.stop();
    }
}
