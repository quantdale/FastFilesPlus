//! UI control-plane pipe server (`\\.\pipe\FastFiles.Ui.Ctrl.<SessionId>`),
//! per-client coalesced `BroadcastWorker`, 4-worker deduplicated `RequestDirectory`
//! pipeline, `SearchCoordinator` (2 active / 8 queued + cancellation/supersession),
//! bounded recency-ordered working set (16384 indexed / 1024 degraded),
//! in-place watcher patching, and `StorageSnapshot` export.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ff_indexstore::identity::{FileId, VolumeKey, VolumeRowId};
use ff_ipc::handle::{EventGuard, OwnedHandle};
use ff_ipc::pipe_framing::{
    FrameReadStatus, read_frame_overlapped_detailed_with_validator, write_frame_overlapped,
};
use ff_ipc::pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener};
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::frame::validate_ui_frame;
use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES, PooledSnapshotDirectory,
    PooledSnapshotDirectoryBuilder, SnapshotDirectory, SnapshotDirectoryEntry,
    serialized_pooled_directory_bytes,
};
use ff_protocol::storage_snapshot::StorageSnapshotPayload;
use ff_protocol::ui_protocol::{
    CancelIndexedSearchPayload, DirectoryErrorPayload, DirectoryErrorReason, EngineStatusPayload,
    FolderAggregateResultV2Payload, FolderAggregateStatus, ForgetUnavailableVolumePayload,
    ForgetUnavailableVolumeResultPayload, IndexedSearchRequest, IndexedSearchResponse,
    IndexedSearchStatus, NewGenerationPayload, PrivilegedPathStatus,
    ReleaseDirectoryWatchesAckPayload, RequestDirectoryPayload, RequestFolderAggregatePayload,
    SetIndexingPausedPayload, StorageSnapshotReady, StorageSnapshotStatus, SubscribeAckPayload,
    UiMessageType, VolumeStatusRecord, encode_unavailable_volumes, encode_volume_status,
    parse_indexed_search_request, parse_release_directory_watches_request,
    parse_request_storage_snapshot, serialize_indexed_search_response,
    serialize_indexed_search_response_v2, serialize_storage_snapshot_ready,
};
use ff_protocol::windows_path::{compare_windows_path_u16, is_same_or_descendant_windows_path_u16};
use ff_setup::identifiers::ui_ctrl_pipe_name;
use ff_setup::security_descriptors::build_current_user_pipe_security_descriptor;
use parking_lot::{Condvar, Mutex, MutexGuard};
use windows_sys::Win32::Foundation::{GetLastError, HANDLE};
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::background_crawler::BackgroundVolumeCrawler;
use crate::degraded_enumerator::{EnumerationStatus, enumerate_directory_degraded};
use crate::directory_watcher::DirectoryWatcher;
use crate::index_pipeline::{IndexPipeline, K_INITIAL_INDEXED_EXPORT_DIRECTORIES};
use crate::snapshot_publisher::{SnapshotPublisher, StorageSnapshotPublisher};
use crate::volume_identity::resolve_drive_letter_for_volume_key;
use crate::volume_session_manager::VolumeSessionManager;
use crate::win32_util::{create_guid_braced_string, normalize_path_u16};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
}

type ActivityCallback = Arc<dyn Fn() + Send + Sync>;
type ActiveClientCountCallback = Arc<dyn Fn(usize) + Send + Sync>;

const K_DIRECTORY_WORKER_COUNT: usize = 4;
const K_MAX_QUEUED_DIRECTORY_REQUESTS: usize = 32;
const K_MAX_DIRECTORY_REQUESTERS_PER_PATH: usize = 16;
const K_MAX_CONCURRENT_ACTIVE_SEARCHES: usize = 2;
const K_MAX_QUEUED_SEARCHES: usize = 8;
const K_MAX_CONCURRENT_ACTIVE_AGGREGATES: usize = 2;
const K_MAX_QUEUED_AGGREGATES: usize = 32;
const K_MAX_AGGREGATE_WAITERS_PER_CLIENT: usize = 16;
const K_MAX_AGGREGATE_WAITERS_PER_KEY: usize = 32;
const K_MAX_AGGREGATE_WAITERS_TOTAL: usize = 128;
const K_MAX_INDEXED_WATCHED_DIRECTORIES: usize = 16_384;
const K_MAX_DEGRADED_WATCHED_DIRECTORIES: usize = 1_024;
/// Requester of work that the engine starts itself. Client ids start at 1.
const K_NO_CLIENT: u64 = 0;
const K_PIPE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const K_REBALANCE_BATCH_THRESHOLD: usize = 64;
const K_DEFAULT_MAX_OUTBOUND_DISCRETE_FRAMES: usize = 64;
const K_DEFAULT_MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;
const K_FAIR_DISCRETE_BURST_QUOTA: usize = 4;

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiServerWorkerKind {
    Writer,
    Reader,
    DirectoryWorker,
}

#[doc(hidden)]
pub type UiServerSpawnFaultInjector = Arc<dyn Fn(UiServerWorkerKind) -> bool + Send + Sync>;

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiServerDirectoryHookPoint {
    AfterInsertBeforeWatchRegister,
    BeforeWatchCallbackApply,
    BeforeReleaseUnwatch,
}

#[doc(hidden)]
pub type UiServerDirectoryHook = Arc<dyn Fn(UiServerDirectoryHookPoint, &[u16]) + Send + Sync>;

#[doc(hidden)]
pub type DirectoryEnumeratorFaultInjector =
    Arc<dyn Fn(&[u16]) -> Option<DirectoryEnumerationStatus> + Send + Sync>;

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiServerPublishHookPoint {
    /// After inputs were captured and before oversized entries are replaced.
    BeforeOversizeAccounting,
    AfterExportBeforeCommit,
    /// Before the publisher decides whether to retire or run another pass.
    BeforePublisherRetire,
}

#[doc(hidden)]
pub type UiServerPublishHook = Arc<dyn Fn(UiServerPublishHookPoint, u64) + Send + Sync>;

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiServerAggregateHookPoint {
    AfterCancelObservedBeforeFinish,
}

#[doc(hidden)]
pub type UiServerAggregateHook = Arc<dyn Fn(UiServerAggregateHookPoint, u64) + Send + Sync>;

#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AggregateWaiterDiagnostics {
    pub total_waiters: usize,
    pub peak_total_waiters: usize,
    pub peak_client_waiters: usize,
    pub rejected_waiters: u64,
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublishStats {
    pub publish_calls: u64,
    pub committed_generations: u64,
    pub skipped_unchanged: u64,
    pub volume_export_calls: u64,
    pub oversized_demand_rejections: u64,
    pub last_warmup_dirs: usize,
    pub last_demand_dirs: usize,
    pub last_encoded_bytes: usize,
}

#[derive(Default)]
struct PublishCoordinatorState {
    in_flight: bool,
    /// Ticket of the newest publish call, and the newest ticket whose inputs a finished pass covered.
    requested: u64,
    completed: u64,
    last_published_sig: Option<(u64, u64)>,
    stats: PublishStats,
}

struct PublishBudgets {
    global_warmup_dir_budget: usize,
    max_payload_bytes: usize,
}

impl Default for PublishBudgets {
    fn default() -> Self {
        Self {
            global_warmup_dir_budget: K_INITIAL_INDEXED_EXPORT_DIRECTORIES.min(512),
            max_payload_bytes: K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES,
        }
    }
}

struct OutboundFrame {
    msg_type: UiMessageType,
    payload: Vec<u8>,
}

struct ClientOutboundQueue {
    closed: bool,
    subscribed: bool,
    pending_new_generation: Option<u64>,
    pending_engine_status: Option<PrivilegedPathStatus>,
    pending_volume_status: Option<Vec<u8>>,
    discrete_frames: VecDeque<OutboundFrame>,
    queued_discrete_bytes: usize,
    active_write_bytes: usize,
    discrete_sent_since_state: usize,
    max_discrete_frames: usize,
    max_total_bytes: usize,
}

impl ClientOutboundQueue {
    fn with_limits(max_discrete_frames: usize, max_total_bytes: usize) -> Self {
        Self {
            closed: false,
            subscribed: false,
            pending_new_generation: None,
            pending_engine_status: None,
            pending_volume_status: None,
            discrete_frames: VecDeque::new(),
            queued_discrete_bytes: 0,
            active_write_bytes: 0,
            discrete_sent_since_state: 0,
            max_discrete_frames: max_discrete_frames.max(1),
            max_total_bytes: max_total_bytes.max(ff_protocol::frame::FRAME_HEADER_SIZE + 1),
        }
    }

    fn has_pending_state(&self) -> bool {
        self.pending_engine_status.is_some()
            || self.pending_volume_status.is_some()
            || self.pending_new_generation.is_some()
    }
}

struct ClientSession {
    id: u64,
    pipe: Arc<OwnedHandle>,
    outbound_mutex: Mutex<ClientOutboundQueue>,
    outbound_cv: Condvar,
    disconnect_requested: AtomicBool,
    write_timeout: Duration,
    writer_thread: Mutex<Option<JoinHandle<()>>>,
}

impl ClientSession {
    fn enqueue_discrete(&self, msg_type: UiMessageType, payload: Vec<u8>) {
        let frame_bytes = ff_protocol::frame::FRAME_HEADER_SIZE.saturating_add(payload.len());
        let overloaded = {
            let mut guard = self.outbound_mutex.lock();
            if guard.closed {
                return;
            }
            let total_if_added = guard
                .queued_discrete_bytes
                .saturating_add(guard.active_write_bytes)
                .saturating_add(frame_bytes);
            if guard.discrete_frames.len() >= guard.max_discrete_frames
                || total_if_added > guard.max_total_bytes
            {
                // Explicit overload disconnect for THIS stalled peer only: drop queued backlog,
                // mark closed, and cancel pipe I/O so both reader and writer retire immediately.
                guard.closed = true;
                guard.discrete_frames.clear();
                guard.queued_discrete_bytes = 0;
                guard.pending_new_generation = None;
                guard.pending_engine_status = None;
                guard.pending_volume_status = None;
                self.disconnect_requested.store(true, Ordering::Release);
                self.outbound_cv.notify_all();
                true
            } else {
                guard
                    .discrete_frames
                    .push_back(OutboundFrame { msg_type, payload });
                guard.queued_discrete_bytes =
                    guard.queued_discrete_bytes.saturating_add(frame_bytes);
                self.outbound_cv.notify_one();
                false
            }
        };
        if overloaded {
            self.cancel_pipe_io();
        }
    }

    fn enqueue_new_generation(&self, generation_id: u64) {
        let mut guard = self.outbound_mutex.lock();
        if guard.closed || !guard.subscribed {
            return;
        }
        guard.pending_new_generation = Some(generation_id);
        self.outbound_cv.notify_one();
    }

    fn enqueue_engine_status(&self, status: PrivilegedPathStatus) {
        let mut guard = self.outbound_mutex.lock();
        if guard.closed || !guard.subscribed {
            return;
        }
        guard.pending_engine_status = Some(status);
        self.outbound_cv.notify_one();
    }

    fn enqueue_volume_status(&self, payload: Vec<u8>) {
        let mut guard = self.outbound_mutex.lock();
        if guard.closed || !guard.subscribed {
            return;
        }
        guard.pending_volume_status = Some(payload);
        self.outbound_cv.notify_one();
    }

    fn cancel_pipe_io(&self) {
        // SAFETY: `self.pipe` is owned via `Arc<OwnedHandle>` for the lifetime of this call.
        unsafe {
            let _ = CancelIoEx(self.pipe.as_raw(), ptr::null());
        }
    }

    fn request_close(&self) {
        self.disconnect_requested.store(true, Ordering::Release);
        {
            let mut guard = self.outbound_mutex.lock();
            guard.closed = true;
            guard.discrete_frames.clear();
            guard.queued_discrete_bytes = 0;
            guard.pending_new_generation = None;
            guard.pending_engine_status = None;
            guard.pending_volume_status = None;
            self.outbound_cv.notify_all();
        }
    }

    fn request_close_and_cancel(&self) {
        self.request_close();
        self.cancel_pipe_io();
    }
}

#[derive(Debug, Clone)]
struct QueuedDirectoryWork {
    requesters: Vec<u64>,
    path_u16: Vec<u16>,
    release_seq_at_enqueue: u64,
}

struct DirectoryQueueState {
    stopping: bool,
    workers_available: bool,
    queue: VecDeque<QueuedDirectoryWork>,
    in_queue_keys: HashSet<Vec<u16>>,
}

struct QueuedSearchJob {
    job_seq: u64,
    client_id: u64,
    request_id: u64,
    request: IndexedSearchRequest,
}

const K_SEARCH_LANE_SHIFT: u32 = 56;

#[inline]
const fn search_lane_of(request_id: u64) -> u8 {
    let raw = (request_id >> K_SEARCH_LANE_SHIFT) as u8;
    if raw <= 2 { raw } else { 0 }
}

struct SearchCoordinatorState {
    stopping: bool,
    active_count: usize,
    next_job_seq: u64,
    queue: VecDeque<QueuedSearchJob>,
    latest_job_by_lane: HashMap<(u64, u8), (u64, u64)>,
    active_jobs: HashSet<u64>,
    cancelled_jobs: HashSet<u64>,
}

struct SearchCoordinator {
    state: Mutex<SearchCoordinatorState>,
    cv: Condvar,
    drained_cv: Condvar,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl SearchCoordinator {
    fn new() -> Self {
        Self {
            state: Mutex::new(SearchCoordinatorState {
                stopping: false,
                active_count: 0,
                next_job_seq: 1,
                queue: VecDeque::new(),
                latest_job_by_lane: HashMap::new(),
                active_jobs: HashSet::new(),
                cancelled_jobs: HashSet::new(),
            }),
            cv: Condvar::new(),
            drained_cv: Condvar::new(),
            workers: Mutex::new(Vec::new()),
        }
    }

    fn start(&self, server: &Arc<UiServer>) {
        {
            let mut guard = self.state.lock();
            guard.stopping = false;
            guard.queue.clear();
            guard.active_jobs.clear();
            guard.cancelled_jobs.clear();
            guard.latest_job_by_lane.clear();
        }
        let mut handles = self.workers.lock();
        handles.clear();
        for idx in 0..K_MAX_CONCURRENT_ACTIVE_SEARCHES {
            let srv = Arc::clone(server);
            if let Ok(h) = thread::Builder::new()
                .name(format!("ff-ui-search-{idx}"))
                .spawn(move || srv.search_worker_loop())
            {
                handles.push(h);
            }
        }
    }

    fn begin_shutdown(&self) {
        let mut guard = self.state.lock();
        guard.stopping = true;
        guard.queue.clear();
        self.cv.notify_all();
    }

    fn stop(&self) {
        self.begin_shutdown();
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.workers.lock());
        for h in handles {
            let _ = h.join();
        }
        let mut guard = self.state.lock();
        while guard.active_count > 0 {
            self.drained_cv.wait(&mut guard);
        }
    }

    /// Enqueues a search request for `client_id` keyed by `(client_id, lane)`.
    /// Legacy untagged requests (`lane == 0`) preserve exact per-client supersession;
    /// dual-pane tagged requests (`lane == 1` or `2`) execute and cancel independently
    /// on the same connection. Returns `(job_seq, superseded_request_id)` so callers can
    /// deliver a terminal `Cancelled` reply for any server-superseded request.
    fn enqueue(
        &self,
        client_id: u64,
        request: IndexedSearchRequest,
    ) -> Result<(u64, Option<u64>), (u64, IndexedSearchStatus)> {
        let request_id = request.request_id;
        let lane = search_lane_of(request_id);
        let mut guard = self.state.lock();
        if guard.stopping {
            return Err((request_id, IndexedSearchStatus::Unavailable));
        }

        let mut superseded_req_id = None;
        if let Some((prev_req_id, prev_seq)) =
            guard.latest_job_by_lane.get(&(client_id, lane)).copied()
        {
            let was_queued = guard.queue.iter().any(|j| j.job_seq == prev_seq);
            let was_active = guard.active_jobs.contains(&prev_seq);
            let was_already_cancelled = guard.cancelled_jobs.contains(&prev_seq);
            if (was_queued || was_active) && !was_already_cancelled {
                superseded_req_id = Some(prev_req_id);
            }
            if was_active {
                guard.cancelled_jobs.insert(prev_seq);
            }
            guard.queue.retain(|j| j.job_seq != prev_seq);
        }

        if guard.queue.len() >= K_MAX_QUEUED_SEARCHES {
            return Err((request_id, IndexedSearchStatus::Unavailable));
        }

        let job_seq = guard.next_job_seq;
        guard.next_job_seq = guard.next_job_seq.wrapping_add(1).max(1);
        guard
            .latest_job_by_lane
            .insert((client_id, lane), (request_id, job_seq));

        guard.queue.push_back(QueuedSearchJob {
            job_seq,
            client_id,
            request_id,
            request,
        });
        self.cv.notify_one();
        Ok((job_seq, superseded_req_id))
    }

    fn cancel(&self, client_id: u64, request_id: u64) {
        let lane = search_lane_of(request_id);
        let mut guard = self.state.lock();
        let before_len = guard.queue.len();
        guard
            .queue
            .retain(|j| !(j.client_id == client_id && j.request_id == request_id));
        let removed_from_queue = guard.queue.len() < before_len;

        if let Some(&(latest_req, latest_seq)) = guard.latest_job_by_lane.get(&(client_id, lane))
            && latest_req == request_id
        {
            if removed_from_queue {
                guard.latest_job_by_lane.remove(&(client_id, lane));
            } else if guard.active_jobs.contains(&latest_seq) {
                guard.cancelled_jobs.insert(latest_seq);
            }
        }
    }

    fn remove_client(&self, client_id: u64) {
        let mut guard = self.state.lock();
        guard.queue.retain(|j| j.client_id != client_id);
        let keys: Vec<(u64, u8)> = guard
            .latest_job_by_lane
            .keys()
            .copied()
            .filter(|&(cid, _)| cid == client_id)
            .collect();
        for key in keys {
            if let Some((_, seq)) = guard.latest_job_by_lane.remove(&key)
                && guard.active_jobs.contains(&seq)
            {
                guard.cancelled_jobs.insert(seq);
            }
        }
    }

    fn is_job_cancelled(&self, client_id: u64, request_id: u64, job_seq: u64) -> bool {
        let lane = search_lane_of(request_id);
        let guard = self.state.lock();
        guard.stopping
            || guard.cancelled_jobs.contains(&job_seq)
            || guard
                .latest_job_by_lane
                .get(&(client_id, lane))
                .is_none_or(|&(_, latest_seq)| latest_seq != job_seq)
    }

    fn finish_job(&self, client_id: u64, request_id: u64, job_seq: u64) {
        let lane = search_lane_of(request_id);
        let mut guard = self.state.lock();
        guard.active_jobs.remove(&job_seq);
        guard.cancelled_jobs.remove(&job_seq);
        if guard
            .latest_job_by_lane
            .get(&(client_id, lane))
            .is_some_and(|&(_, seq)| seq == job_seq)
        {
            guard.latest_job_by_lane.remove(&(client_id, lane));
        }
        guard.active_count = guard.active_count.saturating_sub(1);
        if guard.active_count == 0 {
            self.drained_cv.notify_all();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct AggregateKey {
    volume_row_id: VolumeRowId,
    parent_frn: FileId,
}

#[derive(Debug, Clone, Copy)]
struct AggregateWaiter {
    client_id: u64,
    request_id: u64,
}

struct CoalescedAggregateJob {
    job_seq: u64,
    key: AggregateKey,
    accepting_waiters: bool,
    proven_revision: (u64, u64),
    waiters: Vec<AggregateWaiter>,
}

struct AggregateCoordinatorState {
    stopping: bool,
    active_count: usize,
    next_job_seq: u64,
    queue: VecDeque<AggregateKey>,
    queued_jobs: HashMap<AggregateKey, CoalescedAggregateJob>,
    active_jobs: HashMap<u64, CoalescedAggregateJob>,
    active_key_to_seq: HashMap<AggregateKey, u64>,
    waiters_by_client: HashMap<u64, usize>,
    waiters_by_key: HashMap<AggregateKey, usize>,
    total_waiters: usize,
    peak_total_waiters: usize,
    peak_client_waiters: usize,
    rejected_waiters: u64,
    completed_traversals: u64,
    coalesced_requests: u64,
}

impl AggregateCoordinatorState {
    fn can_admit_waiter(&self, client_id: u64, key: AggregateKey) -> bool {
        self.total_waiters < K_MAX_AGGREGATE_WAITERS_TOTAL
            && self.waiters_by_client.get(&client_id).copied().unwrap_or(0)
                < K_MAX_AGGREGATE_WAITERS_PER_CLIENT
            && self.waiters_by_key.get(&key).copied().unwrap_or(0) < K_MAX_AGGREGATE_WAITERS_PER_KEY
    }

    fn record_waiter_added(&mut self, client_id: u64, key: AggregateKey) {
        let client_cnt = self.waiters_by_client.entry(client_id).or_insert(0);
        *client_cnt += 1;
        self.peak_client_waiters = self.peak_client_waiters.max(*client_cnt);
        let key_cnt = self.waiters_by_key.entry(key).or_insert(0);
        *key_cnt += 1;
        self.total_waiters += 1;
        self.peak_total_waiters = self.peak_total_waiters.max(self.total_waiters);
    }

    fn record_waiters_removed(&mut self, key: AggregateKey, client_id: u64, count: usize) {
        if count == 0 {
            return;
        }
        if let Some(c) = self.waiters_by_client.get_mut(&client_id) {
            *c = c.saturating_sub(count);
            if *c == 0 {
                self.waiters_by_client.remove(&client_id);
            }
        }
        if let Some(k) = self.waiters_by_key.get_mut(&key) {
            *k = k.saturating_sub(count);
            if *k == 0 {
                self.waiters_by_key.remove(&key);
            }
        }
        self.total_waiters = self.total_waiters.saturating_sub(count);
    }

    fn close_job_admission(&mut self, job_seq: u64) {
        if let Some(job) = self.active_jobs.get_mut(&job_seq) {
            job.accepting_waiters = false;
            let key = job.key;
            if self.active_key_to_seq.get(&key) == Some(&job_seq) {
                self.active_key_to_seq.remove(&key);
            }
        }
    }
}

struct AggregateCoordinator {
    state: Mutex<AggregateCoordinatorState>,
    cv: Condvar,
    drained_cv: Condvar,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl AggregateCoordinator {
    fn new() -> Self {
        Self {
            state: Mutex::new(AggregateCoordinatorState {
                stopping: false,
                active_count: 0,
                next_job_seq: 1,
                queue: VecDeque::new(),
                queued_jobs: HashMap::new(),
                active_jobs: HashMap::new(),
                active_key_to_seq: HashMap::new(),
                waiters_by_client: HashMap::new(),
                waiters_by_key: HashMap::new(),
                total_waiters: 0,
                peak_total_waiters: 0,
                peak_client_waiters: 0,
                rejected_waiters: 0,
                completed_traversals: 0,
                coalesced_requests: 0,
            }),
            cv: Condvar::new(),
            drained_cv: Condvar::new(),
            workers: Mutex::new(Vec::new()),
        }
    }

    fn start(&self, server: &Arc<UiServer>) {
        {
            let mut guard = self.state.lock();
            guard.stopping = false;
            guard.queue.clear();
            guard.queued_jobs.clear();
            guard.active_jobs.clear();
            guard.active_key_to_seq.clear();
            guard.waiters_by_client.clear();
            guard.waiters_by_key.clear();
            guard.total_waiters = 0;
        }
        let mut handles = self.workers.lock();
        handles.clear();
        for idx in 0..K_MAX_CONCURRENT_ACTIVE_AGGREGATES {
            let srv = Arc::clone(server);
            if let Ok(h) = thread::Builder::new()
                .name(format!("ff-ui-agg-{idx}"))
                .spawn(move || srv.aggregate_worker_loop())
            {
                handles.push(h);
            }
        }
    }

    fn stop(&self) {
        {
            let mut guard = self.state.lock();
            guard.stopping = true;
            guard.queue.clear();
            let dropped_queued: Vec<CoalescedAggregateJob> =
                guard.queued_jobs.drain().map(|(_, j)| j).collect();
            for job in dropped_queued {
                for w in job.waiters {
                    guard.record_waiters_removed(job.key, w.client_id, 1);
                }
            }
            let active_seqs: Vec<u64> = guard.active_jobs.keys().copied().collect();
            for seq in active_seqs {
                guard.close_job_admission(seq);
            }
            self.cv.notify_all();
        }
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.workers.lock());
        for h in handles {
            let _ = h.join();
        }
        let mut guard = self.state.lock();
        while guard.active_count > 0 {
            self.drained_cv.wait(&mut guard);
        }
    }

    fn enqueue(
        &self,
        client_id: u64,
        request_id: u64,
        volume_row_id: VolumeRowId,
        parent_frn: FileId,
        caller_revision: (u64, u64),
    ) -> Result<(), FolderAggregateStatus> {
        let key = AggregateKey {
            volume_row_id,
            parent_frn,
        };
        let waiter = AggregateWaiter {
            client_id,
            request_id,
        };
        let mut guard = self.state.lock();
        if guard.stopping {
            guard.rejected_waiters = guard.rejected_waiters.saturating_add(1);
            return Err(FolderAggregateStatus::Incomplete);
        }

        if !guard.can_admit_waiter(client_id, key) {
            guard.rejected_waiters = guard.rejected_waiters.saturating_add(1);
            return Err(FolderAggregateStatus::Incomplete);
        }

        // Coalesce onto an already in-flight traversal ONLY when admission is still open (Y1)
        // AND its proven read revision covers at least the caller's admission revision (Y2).
        if let Some(&active_seq) = guard.active_key_to_seq.get(&key)
            && let Some(job) = guard.active_jobs.get_mut(&active_seq)
            && job.accepting_waiters
            && job.proven_revision.0 == caller_revision.0
            && job.proven_revision.1 >= caller_revision.1
        {
            job.waiters.push(waiter);
            guard.record_waiter_added(client_id, key);
            guard.coalesced_requests = guard.coalesced_requests.saturating_add(1);
            return Ok(());
        }

        // Coalesce onto an already queued (not-yet-started) successor traversal for the same key.
        // Because the queued job opens its read session AFTER all queued admissions, advancing
        // `proven_revision` to the latest caller revision remains a strict lower bound on what
        // its future WAL read session will observe.
        if let Some(job) = guard.queued_jobs.get_mut(&key) {
            if caller_revision.0 > job.proven_revision.0
                || (caller_revision.0 == job.proven_revision.0
                    && caller_revision.1 > job.proven_revision.1)
            {
                job.proven_revision = caller_revision;
            }
            job.waiters.push(waiter);
            guard.record_waiter_added(client_id, key);
            guard.coalesced_requests = guard.coalesced_requests.saturating_add(1);
            return Ok(());
        }

        if guard.queued_jobs.len() >= K_MAX_QUEUED_AGGREGATES {
            guard.rejected_waiters = guard.rejected_waiters.saturating_add(1);
            return Err(FolderAggregateStatus::Incomplete);
        }

        let job_seq = guard.next_job_seq;
        guard.next_job_seq = guard.next_job_seq.wrapping_add(1).max(1);
        guard.queued_jobs.insert(
            key,
            CoalescedAggregateJob {
                job_seq,
                key,
                accepting_waiters: true,
                proven_revision: caller_revision,
                waiters: vec![waiter],
            },
        );
        guard.queue.push_back(key);
        guard.record_waiter_added(client_id, key);
        self.cv.notify_one();
        Ok(())
    }

    fn remove_client(&self, client_id: u64) {
        let mut guard = self.state.lock();
        let mut empty_keys = Vec::new();
        let mut queued_removed: Vec<(AggregateKey, usize)> = Vec::new();
        for (key, job) in &mut guard.queued_jobs {
            let before = job.waiters.len();
            job.waiters.retain(|w| w.client_id != client_id);
            let delta = before.saturating_sub(job.waiters.len());
            if delta > 0 {
                queued_removed.push((*key, delta));
            }
            if job.waiters.is_empty() {
                empty_keys.push(*key);
            }
        }
        for (key, delta) in queued_removed {
            guard.record_waiters_removed(key, client_id, delta);
        }
        for key in empty_keys {
            guard.queued_jobs.remove(&key);
            guard.queue.retain(|k| *k != key);
        }

        let mut active_removed: Vec<(AggregateKey, usize)> = Vec::new();
        let mut empty_active_seqs: Vec<u64> = Vec::new();
        for (&seq, job) in &mut guard.active_jobs {
            let before = job.waiters.len();
            job.waiters.retain(|w| w.client_id != client_id);
            let delta = before.saturating_sub(job.waiters.len());
            if delta > 0 {
                active_removed.push((job.key, delta));
            }
            if job.waiters.is_empty() {
                // Y1: Atomically close admission on the active job as soon as its last waiter leaves!
                job.accepting_waiters = false;
                empty_active_seqs.push(seq);
            }
        }
        for (key, delta) in active_removed {
            guard.record_waiters_removed(key, client_id, delta);
        }
        for seq in empty_active_seqs {
            guard.close_job_admission(seq);
        }
    }

    fn is_job_cancelled(&self, job_seq: u64) -> bool {
        let mut guard = self.state.lock();
        let cancelled = guard.stopping
            || guard
                .active_jobs
                .get(&job_seq)
                .is_none_or(|job| job.waiters.is_empty());
        if cancelled {
            // Y1: Close admission atomically BEFORE returning the cancellation decision!
            guard.close_job_admission(job_seq);
        }
        cancelled
    }

    fn finish_job(&self, job_seq: u64) -> Vec<AggregateWaiter> {
        let mut guard = self.state.lock();
        let waiters = if let Some(job) = guard.active_jobs.remove(&job_seq) {
            if guard.active_key_to_seq.get(&job.key) == Some(&job_seq) {
                guard.active_key_to_seq.remove(&job.key);
            }
            for w in &job.waiters {
                guard.record_waiters_removed(job.key, w.client_id, 1);
            }
            guard.completed_traversals = guard.completed_traversals.saturating_add(1);
            job.waiters
        } else {
            Vec::new()
        };
        guard.active_count = guard.active_count.saturating_sub(1);
        if guard.active_count == 0 {
            self.drained_cv.notify_all();
        }
        waiters
    }

    fn stats(&self) -> (u64, u64) {
        let guard = self.state.lock();
        (guard.completed_traversals, guard.coalesced_requests)
    }

    fn waiter_diagnostics(&self) -> AggregateWaiterDiagnostics {
        let guard = self.state.lock();
        AggregateWaiterDiagnostics {
            total_waiters: guard.total_waiters,
            peak_total_waiters: guard.peak_total_waiters,
            peak_client_waiters: guard.peak_client_waiters,
            rejected_waiters: guard.rejected_waiters,
        }
    }
}

const K_MAX_TRACKED_RELEASE_EVENTS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DegradedWatchState {
    Registering,
    Active,
    Uncovered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchSource {
    Indexed {
        volume_row_id: VolumeRowId,
        source_epoch: (u64, u64),
    },
    Degraded {
        watch_state: DegradedWatchState,
    },
}

impl WatchSource {
    const fn is_indexed(self) -> bool {
        matches!(self, Self::Indexed { .. })
    }

    const fn same_backing(self, other: Self) -> bool {
        match (self, other) {
            (
                Self::Indexed {
                    volume_row_id: v1,
                    source_epoch: e1,
                },
                Self::Indexed {
                    volume_row_id: v2,
                    source_epoch: e2,
                },
            ) => v1.0 == v2.0 && e1.0 == e2.0 && e1.1 == e2.1,
            (Self::Degraded { .. }, Self::Degraded { .. }) => true,
            _ => false,
        }
    }
}

struct WatchedEntry {
    canonical_path: Vec<u16>,
    directory: SnapshotDirectory,
    source: WatchSource,
    owner_token: u64,
    last_touch: u64,
    /// When the disk was read for `directory`, as given by `begin_listing`.
    listed_at: u64,
    /// Working-set revision that last replaced `directory`. Never reused for other content.
    content_rev: u64,
    /// The `content_rev` that the current generation holds, if clients can read this entry there.
    visible_rev: Option<u64>,
    /// Index state whose identities a listing read from disk already carries.
    identity_epoch: Option<(u64, u64)>,
}

impl WatchedEntry {
    fn is_visible(&self) -> bool {
        self.visible_rev == Some(self.content_rev)
    }
}

/// Clients that asked for a directory and have not been given a generation or an error yet.
#[derive(Clone)]
struct DirectoryDemand {
    canonical_path: Vec<u16>,
    clients: Vec<u64>,
}

struct WorkingSetState {
    stopping: bool,
    touch_seq: u64,
    listing_seq: u64,
    revision: u64,
    next_owner_token: u64,
    indexed_count: usize,
    degraded_count: usize,
    directories: HashMap<Vec<u16>, WatchedEntry>,
    /// Unanswered requests by folded path. An entry can leave `directories` before it is answered.
    demand: HashMap<Vec<u16>, DirectoryDemand>,
    release_seq: u64,
    min_tracked_release_seq: u64,
    recent_releases: VecDeque<(u64, Vec<Vec<u16>>)>,
}

impl Default for WorkingSetState {
    fn default() -> Self {
        Self {
            stopping: false,
            touch_seq: 0,
            listing_seq: 0,
            revision: 0,
            next_owner_token: 1,
            indexed_count: 0,
            degraded_count: 0,
            directories: HashMap::new(),
            demand: HashMap::new(),
            release_seq: 0,
            min_tracked_release_seq: 0,
            recent_releases: VecDeque::new(),
        }
    }
}

impl WorkingSetState {
    fn allocate_owner_token(&mut self) -> u64 {
        let tok = self.next_owner_token.max(1);
        self.next_owner_token = tok.wrapping_add(1).max(1);
        tok
    }

    /// Orders listings by when their reading began. Of two, the later one is the one to keep,
    /// whichever finishes first.
    fn begin_listing(&mut self) -> u64 {
        self.listing_seq += 1;
        self.listing_seq
    }

    /// The listing of `key` if it is from disk, succeeded and was begun after `listed_at`.
    fn newer_listing(&self, key: &[u16], listed_at: u64) -> Option<&SnapshotDirectory> {
        let entry = self.directories.get(key)?;
        (entry.listed_at > listed_at
            && !entry.source.is_indexed()
            && entry.directory.status == DirectoryEnumerationStatus::Success)
            .then_some(&entry.directory)
    }

    fn record_release(&mut self, normalized_roots: Vec<Vec<u16>>) {
        self.release_seq = self.release_seq.wrapping_add(1);
        let seq = self.release_seq;
        self.recent_releases.push_back((seq, normalized_roots));
        while self.recent_releases.len() > K_MAX_TRACKED_RELEASE_EVENTS {
            if let Some((dropped_seq, _)) = self.recent_releases.pop_front() {
                self.min_tracked_release_seq = dropped_seq;
            }
        }
    }

    fn was_path_released_since(&self, canonical_path: &[u16], enqueue_release_seq: u64) -> bool {
        if enqueue_release_seq < self.min_tracked_release_seq {
            return true;
        }
        self.recent_releases.iter().any(|(seq, roots)| {
            *seq > enqueue_release_seq
                && roots
                    .iter()
                    .any(|root| is_same_or_descendant_windows_path_u16(canonical_path, root))
        })
    }

    /// Inserts or updates `canonical_path` in the working set and returns
    /// `(owner_token, watches_to_retire, content_changed, already_watched)` so
    /// recency touches on unchanged listings do not bump `revision` or force a
    /// redundant full snapshot serialization, and watch handle teardown happens
    /// strictly outside the working-set lock.
    fn touch_or_insert(
        &mut self,
        canonical_path: Vec<u16>,
        directory: SnapshotDirectory,
        source: WatchSource,
    ) -> (u64, Vec<(Vec<u16>, u64)>, bool, bool) {
        let key: Vec<u16> = normalize_path_u16(&canonical_path)
            .into_iter()
            .map(fold_ascii_char)
            .collect();
        self.touch_seq += 1;
        let seq = self.touch_seq;

        // Fast path (P1): identical listing + same backing source -> update recency
        // (`last_touch`) ONLY without bumping content `revision` or churning watch ownership.
        if let Some(existing) = self.directories.get_mut(&key)
            && existing.directory == directory
            && existing.source.same_backing(source)
        {
            existing.last_touch = seq;
            let already_watched = matches!(
                existing.source,
                WatchSource::Degraded {
                    watch_state: DegradedWatchState::Active
                }
            );
            return (existing.owner_token, Vec::new(), false, already_watched);
        }

        self.revision = self.revision.wrapping_add(1);
        let owner_token = self.allocate_owner_token();
        let indexed_backed = source.is_indexed();
        let is_error_dir = directory.status != DirectoryEnumerationStatus::Success;
        let mut watches_to_retire: Vec<(Vec<u16>, u64)> = Vec::new();

        if let Some(prev) = self.directories.insert(
            key,
            WatchedEntry {
                canonical_path,
                directory,
                source,
                owner_token,
                last_touch: seq,
                listed_at: 0,
                content_rev: self.revision,
                visible_rev: None,
                identity_epoch: None,
            },
        ) {
            let prev_indexed = prev.source.is_indexed();
            if !prev_indexed && (indexed_backed || is_error_dir) {
                watches_to_retire.push((prev.canonical_path, prev.owner_token));
            }
            if prev_indexed != indexed_backed {
                if prev_indexed {
                    self.indexed_count = self.indexed_count.saturating_sub(1);
                    self.degraded_count += 1;
                } else {
                    self.degraded_count = self.degraded_count.saturating_sub(1);
                    self.indexed_count += 1;
                }
            }
        } else if indexed_backed {
            self.indexed_count += 1;
        } else {
            self.degraded_count += 1;
        }
        self.evict_if_needed(indexed_backed, &mut watches_to_retire);
        (owner_token, watches_to_retire, true, false)
    }

    /// Records that `clients` wait for `canonical_path`, unless they can already read it.
    fn register_demand(&mut self, canonical_path: &[u16], clients: &[u64]) {
        let key: Vec<u16> = canonical_path.iter().map(|&c| fold_ascii_char(c)).collect();
        if self
            .directories
            .get(&key)
            .is_some_and(WatchedEntry::is_visible)
        {
            return;
        }
        let demand = self.demand.entry(key).or_insert_with(|| DirectoryDemand {
            canonical_path: canonical_path.to_vec(),
            clients: Vec::new(),
        });
        for &client in clients {
            if !demand.clients.contains(&client) {
                demand.clients.push(client);
            }
        }
    }

    /// Ends the captured requests that the finished pass decided and returns those that failed.
    ///
    /// `captured` holds each request with the content revision that the pass saw. A request whose
    /// content changed since stays, because whoever changed it also publishes.
    fn settle_demand(
        &mut self,
        captured: Vec<(Vec<u16>, DirectoryDemand, Option<u64>)>,
    ) -> Vec<DirectoryDemand> {
        let mut failed = Vec::new();
        for (key, mut request, seen_rev) in captured {
            let entry = self.directories.get(&key);
            if entry.is_some_and(WatchedEntry::is_visible) {
                self.demand.remove(&key);
                continue;
            }
            if entry.map(|e| e.content_rev) != seen_rev {
                continue;
            }
            let Some(open) = self.demand.get_mut(&key) else {
                continue;
            };
            request.clients.retain(|c| open.clients.contains(c));
            open.clients.retain(|c| !request.clients.contains(c));
            if open.clients.is_empty() {
                self.demand.remove(&key);
            }
            failed.push(request);
        }
        failed
    }

    fn clear_all(&mut self) {
        self.demand.clear();
        if !self.directories.is_empty() {
            self.directories.clear();
            self.indexed_count = 0;
            self.degraded_count = 0;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn evict_if_needed(
        &mut self,
        indexed_backed: bool,
        watches_to_retire: &mut Vec<(Vec<u16>, u64)>,
    ) {
        let limit = if indexed_backed {
            K_MAX_INDEXED_WATCHED_DIRECTORIES
        } else {
            K_MAX_DEGRADED_WATCHED_DIRECTORIES
        };
        while (if indexed_backed {
            self.indexed_count
        } else {
            self.degraded_count
        }) > limit
        {
            let oldest_key = self
                .directories
                .iter()
                .filter(|(_, d)| d.source.is_indexed() == indexed_backed)
                .min_by_key(|(_, d)| d.last_touch)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest_key {
                if let Some(removed) = self.directories.remove(&key) {
                    if removed.source.is_indexed() {
                        self.indexed_count = self.indexed_count.saturating_sub(1);
                    } else {
                        self.degraded_count = self.degraded_count.saturating_sub(1);
                        watches_to_retire.push((removed.canonical_path, removed.owner_token));
                    }
                    self.revision = self.revision.wrapping_add(1);
                }
            } else {
                break;
            }
        }
    }
}

/// Hosts the Engine <-> UI pipe control plane, snapshot broadcast, working set,
/// directory enumeration workers, and bounded `SearchCoordinator`.
pub struct UiServer {
    pipeline: Arc<IndexPipeline>,
    snapshot_publisher: Arc<SnapshotPublisher>,
    storage_snapshot_publisher: StorageSnapshotPublisher,
    watcher: Arc<DirectoryWatcher>,
    volume_manager: Arc<VolumeSessionManager>,
    background_crawler: Arc<BackgroundVolumeCrawler>,
    listener: PipeListener,
    instance_id: String,
    session_id: AtomicU64,
    next_client_id: AtomicU64,
    storage_snapshot_seq: AtomicU64,
    clients: Mutex<HashMap<u64, Arc<ClientSession>>>,
    client_reader_threads: Mutex<Vec<JoinHandle<()>>>,
    dir_queue_state: Mutex<DirectoryQueueState>,
    dir_queue_cv: Condvar,
    dir_workers: Mutex<Vec<JoinHandle<()>>>,
    search_coordinator: SearchCoordinator,
    aggregate_coordinator: AggregateCoordinator,
    working_set: Mutex<WorkingSetState>,
    publish_gate: Mutex<PublishCoordinatorState>,
    publish_cv: Condvar,
    publish_budgets: Mutex<PublishBudgets>,
    volume_drive_cache: Mutex<HashMap<VolumeKey, u16>>,
    /// Drive letters in use when `volume_drive_cache` was filled.
    volume_drive_cache_mask: AtomicU32,
    last_privileged_status: Mutex<PrivilegedPathStatus>,
    last_volume_status_payload: Mutex<Vec<u8>>,
    activity_callback: Mutex<Option<ActivityCallback>>,
    active_client_count_callback: Mutex<Option<ActiveClientCountCallback>>,
    outbound_limits: Mutex<(usize, usize, Duration)>,
    spawn_fault_injector: Mutex<Option<UiServerSpawnFaultInjector>>,
    directory_hook: Mutex<Option<UiServerDirectoryHook>>,
    publish_hook: Mutex<Option<UiServerPublishHook>>,
    publish_failure_injected: AtomicBool,
    index_assumed_current: AtomicBool,
    aggregate_hook: Mutex<Option<UiServerAggregateHook>>,
    dir_enum_fault_injector: Mutex<Option<DirectoryEnumeratorFaultInjector>>,
    peer_session_verification_enabled: AtomicBool,
    running: AtomicBool,
    publishes_since_rebalance: AtomicUsize,
}

impl UiServer {
    #[must_use]
    pub fn new(
        pipeline: Arc<IndexPipeline>,
        snapshot_publisher: Arc<SnapshotPublisher>,
        watcher: Arc<DirectoryWatcher>,
        volume_manager: Arc<VolumeSessionManager>,
        background_crawler: Arc<BackgroundVolumeCrawler>,
    ) -> Self {
        let instance_id =
            create_guid_braced_string().unwrap_or_else(|| format!("pid{}", std::process::id()));
        Self {
            pipeline,
            snapshot_publisher,
            storage_snapshot_publisher: StorageSnapshotPublisher::new(),
            watcher,
            volume_manager,
            background_crawler,
            listener: PipeListener::new(),
            instance_id,
            session_id: AtomicU64::new(0),
            next_client_id: AtomicU64::new(1),
            storage_snapshot_seq: AtomicU64::new(1),
            clients: Mutex::new(HashMap::new()),
            client_reader_threads: Mutex::new(Vec::new()),
            dir_queue_state: Mutex::new(DirectoryQueueState {
                stopping: false,
                workers_available: false,
                queue: VecDeque::new(),
                in_queue_keys: HashSet::new(),
            }),
            dir_queue_cv: Condvar::new(),
            dir_workers: Mutex::new(Vec::new()),
            search_coordinator: SearchCoordinator::new(),
            aggregate_coordinator: AggregateCoordinator::new(),
            working_set: Mutex::new(WorkingSetState::default()),
            publish_gate: Mutex::new(PublishCoordinatorState::default()),
            publish_cv: Condvar::new(),
            publish_budgets: Mutex::new(PublishBudgets::default()),
            volume_drive_cache: Mutex::new(HashMap::new()),
            volume_drive_cache_mask: AtomicU32::new(0),
            last_privileged_status: Mutex::new(PrivilegedPathStatus::Unavailable),
            last_volume_status_payload: Mutex::new(Vec::new()),
            activity_callback: Mutex::new(None),
            active_client_count_callback: Mutex::new(None),
            outbound_limits: Mutex::new((
                K_DEFAULT_MAX_OUTBOUND_DISCRETE_FRAMES,
                K_DEFAULT_MAX_OUTBOUND_BYTES,
                K_PIPE_WRITE_TIMEOUT,
            )),
            spawn_fault_injector: Mutex::new(None),
            directory_hook: Mutex::new(None),
            publish_hook: Mutex::new(None),
            publish_failure_injected: AtomicBool::new(false),
            index_assumed_current: AtomicBool::new(false),
            aggregate_hook: Mutex::new(None),
            dir_enum_fault_injector: Mutex::new(None),
            peer_session_verification_enabled: AtomicBool::new(true),
            running: AtomicBool::new(false),
            publishes_since_rebalance: AtomicUsize::new(0),
        }
    }

    pub fn set_activity_callback(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.activity_callback.lock() = cb;
    }

    pub fn set_active_client_count_callback(&self, cb: Option<Arc<dyn Fn(usize) + Send + Sync>>) {
        *self.active_client_count_callback.lock() = cb;
    }

    /// Wires volume-manager and background-crawler callbacks using weak references to
    /// `UiServer` so the engine graph never forms a retaining strong reference cycle (Z2).
    pub fn wire_producer_callbacks(self: &Arc<Self>) {
        let srv_weak = Arc::downgrade(self);
        self.volume_manager
            .set_snapshot_publish_callback(Some(Arc::new(move || {
                if let Some(srv) = srv_weak.upgrade() {
                    srv.publish_snapshot();
                }
            })));
        let srv_weak = Arc::downgrade(self);
        self.volume_manager
            .set_volume_status_change_callback(Some(Arc::new(move |statuses| {
                if let Some(srv) = srv_weak.upgrade() {
                    srv.relist_folders_without_current_index();
                    srv.broadcast_volume_status(statuses);
                }
            })));
        let srv_weak = Arc::downgrade(self);
        self.background_crawler
            .set_snapshot_publish_callback(Some(Arc::new(move || {
                if let Some(srv) = srv_weak.upgrade() {
                    srv.publish_snapshot();
                }
            })));
    }

    pub fn set_peer_session_verification_for_testing(&self, enabled: bool) {
        self.peer_session_verification_enabled
            .store(enabled, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn set_outbound_limits_for_testing(
        &self,
        max_discrete_frames: usize,
        max_total_bytes: usize,
        write_timeout: Duration,
    ) {
        *self.outbound_limits.lock() = (max_discrete_frames, max_total_bytes, write_timeout);
    }

    #[doc(hidden)]
    pub fn set_spawn_fault_injector_for_testing(
        &self,
        injector: Option<UiServerSpawnFaultInjector>,
    ) {
        *self.spawn_fault_injector.lock() = injector;
    }

    #[doc(hidden)]
    pub fn set_directory_hook_for_testing(&self, hook: Option<UiServerDirectoryHook>) {
        *self.directory_hook.lock() = hook;
    }

    #[doc(hidden)]
    pub fn set_publish_hook_for_testing(&self, hook: Option<UiServerPublishHook>) {
        *self.publish_hook.lock() = hook;
    }

    /// Serves folder contents from the index as if a change journal kept it current.
    #[doc(hidden)]
    pub fn assume_index_current_for_testing(&self) {
        self.index_assumed_current.store(true, Ordering::Release);
    }

    fn is_index_current(&self, volume_row_id: VolumeRowId) -> bool {
        self.index_assumed_current.load(Ordering::Acquire)
            || self.volume_manager.is_index_current(volume_row_id)
    }

    /// Makes every attempt to create a snapshot mapping fail while set.
    #[doc(hidden)]
    pub fn set_publish_failure_for_testing(&self, fail: bool) {
        self.publish_failure_injected.store(fail, Ordering::Release);
    }

    fn invoke_publish_hook(&self, point: UiServerPublishHookPoint, pipeline_epoch: u64) {
        let hook = self.publish_hook.lock().clone();
        if let Some(hook) = hook {
            hook(point, pipeline_epoch);
        }
    }

    fn publish_mapping(
        &self,
        directories: &BTreeMap<Vec<u16>, PooledSnapshotDirectory>,
        timings: &mut crate::snapshot_publisher::PublishTimings,
    ) -> u64 {
        if self.publish_failure_injected.load(Ordering::Acquire) {
            return 0;
        }
        let refs: Vec<(&[u16], &PooledSnapshotDirectory)> =
            directories.iter().map(|(p, d)| (p.as_slice(), d)).collect();
        self.snapshot_publisher
            .publish_pooled_slice(&refs, Some(timings))
    }

    #[doc(hidden)]
    pub fn set_aggregate_hook_for_testing(&self, hook: Option<UiServerAggregateHook>) {
        *self.aggregate_hook.lock() = hook;
    }

    #[doc(hidden)]
    #[must_use]
    pub fn aggregate_waiter_diagnostics_for_testing(&self) -> AggregateWaiterDiagnostics {
        self.aggregate_coordinator.waiter_diagnostics()
    }

    #[doc(hidden)]
    pub fn set_publish_budgets_for_testing(
        &self,
        global_warmup_dir_budget: usize,
        max_payload_bytes: usize,
    ) {
        let mut b = self.publish_budgets.lock();
        b.global_warmup_dir_budget = global_warmup_dir_budget;
        b.max_payload_bytes = max_payload_bytes.min(K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES);
    }

    #[doc(hidden)]
    #[must_use]
    pub fn publish_stats_for_testing(&self) -> PublishStats {
        self.publish_gate.lock().stats
    }

    #[doc(hidden)]
    pub fn set_directory_enumerator_fault_injector_for_testing(
        &self,
        injector: Option<DirectoryEnumeratorFaultInjector>,
    ) {
        *self.dir_enum_fault_injector.lock() = injector;
    }

    #[doc(hidden)]
    #[must_use]
    pub fn current_watch_owner_token_for_testing(&self, path_u16: &[u16]) -> Option<u64> {
        let key: Vec<u16> = normalize_path_u16(path_u16)
            .into_iter()
            .map(fold_ascii_char)
            .collect();
        self.working_set
            .lock()
            .directories
            .get(&key)
            .map(|e| e.owner_token)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn active_watch_count_for_testing(&self) -> usize {
        self.watcher.active_watch_count()
    }

    #[doc(hidden)]
    #[must_use]
    pub fn is_path_watched_for_testing(&self, path_u16: &[u16]) -> bool {
        let canonical = normalize_path_u16(path_u16);
        self.watcher.is_watching(&canonical)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn aggregate_coordinator_stats_for_testing(&self) -> (u64, u64) {
        self.aggregate_coordinator.stats()
    }

    #[doc(hidden)]
    pub fn simulate_watch_callback_for_testing(
        &self,
        path_u16: &[u16],
        owner_token: u64,
        overflow: bool,
    ) {
        let canonical = normalize_path_u16(path_u16);
        self.on_watched_directory_changed(&canonical, owner_token, overflow);
    }

    #[doc(hidden)]
    #[must_use]
    pub fn retained_reader_thread_count_for_testing(&self) -> usize {
        self.reap_finished_reader_threads();
        self.client_reader_threads.lock().len()
    }

    fn reap_finished_reader_threads(&self) {
        let finished: Vec<JoinHandle<()>> = {
            let mut handles = self.client_reader_threads.lock();
            let mut done = Vec::new();
            let mut i = 0usize;
            while i < handles.len() {
                if handles[i].is_finished() {
                    done.push(handles.remove(i));
                } else {
                    i += 1;
                }
            }
            done
        };
        for h in finished {
            let _ = h.join();
        }
    }

    #[must_use]
    pub fn active_client_count(&self) -> usize {
        self.clients.lock().len()
    }

    pub fn start(self: &Arc<Self>, session_id: u32, pipe_name_override: Option<&str>) -> bool {
        if self.running.swap(true, Ordering::AcqRel) {
            return true;
        }
        self.session_id
            .store(u64::from(session_id), Ordering::Release);

        {
            let mut ws = self.working_set.lock();
            ws.stopping = false;
        }
        {
            let mut dq = self.dir_queue_state.lock();
            dq.stopping = false;
            dq.workers_available = false;
            dq.queue.clear();
            dq.in_queue_keys.clear();
        }
        let spawned_dir_workers = {
            let mut workers = self.dir_workers.lock();
            workers.clear();
            for idx in 0..K_DIRECTORY_WORKER_COUNT {
                let dir_fault = self
                    .spawn_fault_injector
                    .lock()
                    .clone()
                    .is_some_and(|f| f(UiServerWorkerKind::DirectoryWorker));
                if dir_fault {
                    continue;
                }
                let srv = Arc::clone(self);
                if let Ok(h) = thread::Builder::new()
                    .name(format!("ff-ui-dir-{idx}"))
                    .spawn(move || srv.directory_worker_loop())
                {
                    workers.push(h);
                }
            }
            workers.len()
        };
        if spawned_dir_workers == 0 {
            // Z4: Never tolerate zero directory workers silently; roll back cleanly.
            self.stop();
            return false;
        }
        self.dir_queue_state.lock().workers_available = true;

        self.search_coordinator.start(self);
        self.aggregate_coordinator.start(self);

        let srv_for_evict = Arc::downgrade(self);
        self.watcher
            .set_eviction_callback(Some(Arc::new(move |evicted_path, evicted_token| {
                if let Some(srv) = srv_for_evict.upgrade() {
                    srv.on_watch_evicted(evicted_path, evicted_token);
                }
            })));

        let pipe_name = match pipe_name_override {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => ui_ctrl_pipe_name(session_id),
        };
        let sd = build_current_user_pipe_security_descriptor();
        let sa_ptr = sd.as_ref().map(|d| d.as_security_attributes());

        let srv_for_conn = Arc::clone(self);
        let started = self.listener.start_with_shutdown(
            &pipe_name,
            sa_ptr.as_ref(),
            DEFAULT_MAX_CONCURRENT_CONNECTIONS,
            move |pipe, shutdown_event| {
                srv_for_conn.on_client_connected(pipe, shutdown_event);
            },
        );
        if started.is_err() {
            self.stop();
            return false;
        }
        true
    }

    pub fn stop(&self) {
        if !self.running.swap(false, Ordering::AcqRel) {
            return;
        }

        // 1. Stop admission and invalidate pending registrations BEFORE joining workers (Z1).
        self.listener.stop();
        {
            let mut dq = self.dir_queue_state.lock();
            dq.stopping = true;
            dq.workers_available = false;
            dq.queue.clear();
            dq.in_queue_keys.clear();
            self.dir_queue_cv.notify_all();
        }
        {
            let mut ws = self.working_set.lock();
            ws.stopping = true;
            ws.clear_all();
        }

        // Cancel all connected clients immediately so reader threads stop admitting work.
        let clients: Vec<Arc<ClientSession>> = {
            let mut guard = self.clients.lock();
            guard.drain().map(|(_, c)| c).collect()
        };
        for c in &clients {
            c.request_close();
            // SAFETY: Cancels blocking pipe I/O for this disconnected client handle.
            unsafe {
                let _ = CancelIoEx(c.pipe.as_raw(), ptr::null());
            }
        }

        // 2. Quiesce and join ALL workers, coordinators, and client threads BEFORE final watch sweep (Z1).
        let dir_handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.dir_workers.lock());
        for h in dir_handles {
            let _ = h.join();
        }

        self.search_coordinator.stop();
        self.aggregate_coordinator.stop();

        for c in clients {
            if let Some(h) = c.writer_thread.lock().take() {
                let _ = h.join();
            }
        }
        let reader_handles: Vec<JoinHandle<()>> =
            std::mem::take(&mut *self.client_reader_threads.lock());
        for h in reader_handles {
            let _ = h.join();
        }

        // 3. Final watch retirement after all workers have exited + break all callback cycles (Z1, Z2).
        self.watcher.set_eviction_callback(None);
        self.watcher.unwatch_all();
        self.volume_manager.set_snapshot_publish_callback(None);
        self.volume_manager.set_volume_status_change_callback(None);
        self.background_crawler.set_snapshot_publish_callback(None);
        self.set_activity_callback(None);
        self.set_active_client_count_callback(None);

        self.storage_snapshot_publisher.clear();
        self.working_set.lock().clear_all();
        {
            let mut gate = self.publish_gate.lock();
            gate.last_published_sig = None;
        }
        self.volume_drive_cache.lock().clear();
    }

    fn resolve_drive_letter_cached(&self, key: &VolumeKey) -> Option<u16> {
        // SAFETY: `GetLogicalDrives` takes no pointers and returns a 26-bit drive mask.
        let mask = unsafe { GetLogicalDrives() };
        {
            let mut cache = self.volume_drive_cache.lock();
            // A drive that came, went or got another letter may have changed any of them.
            if self.volume_drive_cache_mask.swap(mask, Ordering::AcqRel) != mask {
                cache.clear();
            }
            if let Some(&drive) = cache.get(key) {
                return Some(drive);
            }
        }
        let drive = resolve_drive_letter_for_volume_key(key)?;
        let mut cache = self.volume_drive_cache.lock();
        if self.volume_drive_cache_mask.load(Ordering::Acquire) == mask {
            cache.insert(*key, drive);
        }
        Some(drive)
    }

    fn resolve_drive_letter_for_volume(
        &self,
        vol: &ff_indexstore::store::VolumeMetadata,
    ) -> Option<u16> {
        self.resolve_drive_letter_cached(&vol.key)
            .or_else(|| self.pipeline.volume_rule_drive_letter(vol.row_id))
    }

    /// Exports bounded top-of-tree snapshot merged with active working-set
    /// directories using a single coalesced publisher, enforces global warmup
    /// count and exact encoded-byte budgets, publishes a new kernel section in
    /// source order, and broadcasts `NewGeneration`.
    pub fn publish_snapshot(&self) {
        /// Exclusive right to publish. Dropping it while unwinding wakes the waiters, and one of them
        /// takes over the requests that this publisher left.
        struct PublisherOwnership<'a>(&'a Mutex<PublishCoordinatorState>, &'a Condvar);
        impl PublisherOwnership<'_> {
            fn retire(self, mut gate: MutexGuard<'_, PublishCoordinatorState>) {
                gate.in_flight = false;
                self.1.notify_all();
                drop(gate);
                std::mem::forget(self);
            }
        }
        impl Drop for PublisherOwnership<'_> {
            fn drop(&mut self) {
                self.0.lock().in_flight = false;
                self.1.notify_all();
            }
        }

        let owner = {
            let mut gate = self.publish_gate.lock();
            gate.stats.publish_calls = gate.stats.publish_calls.saturating_add(1);
            gate.requested += 1;
            let ticket = gate.requested;
            while gate.in_flight && gate.completed < ticket {
                self.publish_cv.wait(&mut gate);
            }
            if gate.completed >= ticket {
                return;
            }
            if self.is_publication_current(&gate) {
                gate.completed = gate.requested;
                gate.stats.skipped_unchanged = gate.stats.skipped_unchanged.saturating_add(1);
                return;
            }
            gate.in_flight = true;
            PublisherOwnership(&self.publish_gate, &self.publish_cv)
        };

        const K_MAX_SUPERSEDED_RETRIES: usize = 4;
        let mut superseded_retries = 0usize;
        let mut should_run_maintenance = false;
        loop {
            // Callers change their inputs before they take a ticket, so the next pass covers these.
            let claimed = self.publish_gate.lock().requested;
            let (should_rerun, committed_or_noop) =
                self.publish_snapshot_once(&mut superseded_retries, K_MAX_SUPERSEDED_RETRIES);
            should_run_maintenance |= committed_or_noop;
            if should_rerun {
                continue;
            }
            self.invoke_publish_hook(UiServerPublishHookPoint::BeforePublisherRetire, 0);
            // One critical section decides that no ticket is open and gives up ownership.
            let mut gate = self.publish_gate.lock();
            gate.completed = claimed;
            if gate.requested == claimed {
                owner.retire(gate);
                break;
            }
            self.publish_cv.notify_all();
        }

        if should_run_maintenance {
            let count = self
                .publishes_since_rebalance
                .fetch_add(1, Ordering::Relaxed);
            if count.is_multiple_of(K_REBALANCE_BATCH_THRESHOLD) {
                self.pipeline.run_store_maintenance(false, 0, 0, None);
            }
        }
    }

    /// Whether clients already have the newest content and no request waits for an answer.
    fn is_publication_current(&self, gate: &PublishCoordinatorState) -> bool {
        let pipeline_epoch = self.pipeline.query_visible_epoch();
        let ws = self.working_set.lock();
        gate.last_published_sig == Some((pipeline_epoch, ws.revision)) && ws.demand.is_empty()
    }

    fn publish_snapshot_once(
        &self,
        superseded_retries: &mut usize,
        max_superseded_retries: usize,
    ) -> (bool, bool) {
        let pipeline_epoch = self.pipeline.query_visible_epoch();
        {
            let mut gate = self.publish_gate.lock();
            if self.is_publication_current(&gate) {
                gate.stats.skipped_unchanged += 1;
                return (false, true);
            }
        }

        let (global_warmup_budget, max_payload_bytes) = {
            let b = self.publish_budgets.lock();
            (b.global_warmup_dir_budget, b.max_payload_bytes)
        };

        struct PendingIdentityRefresh {
            key: Vec<u16>,
            canonical_path: Vec<u16>,
            owner_token: u64,
            directory: SnapshotDirectory,
            index_epoch: (u64, u64),
        }
        struct ActiveVolumeInfo {
            is_current: bool,
            volume_id: VolumeRowId,
            prefix: Vec<u16>,
            epoch: (u64, u64),
        }
        struct PendingIndexedRefresh {
            key: Vec<u16>,
            canonical_path: Vec<u16>,
            volume_id: VolumeRowId,
            prefix: Vec<u16>,
            owner_token: u64,
        }
        struct RefreshedIndexedEntry {
            key: Vec<u16>,
            owner_token: u64,
            volume_id: VolumeRowId,
            pre_epoch: (u64, u64),
            fresh: Option<SnapshotDirectory>,
        }
        struct PromotedDegradedEntry {
            key: Vec<u16>,
            old_token: u64,
            volume_id: VolumeRowId,
            pre_epoch: (u64, u64),
            fresh: SnapshotDirectory,
        }

        let mut warmup_map: BTreeMap<Vec<u16>, PooledSnapshotDirectory> = BTreeMap::new();
        let mut active_vols_info: HashMap<VolumeRowId, ActiveVolumeInfo> = HashMap::new();
        let mut active_drive_map: HashMap<u16, ActiveVolumeInfo> = HashMap::new();
        let mut volume_exports_this_pass = 0u64;

        if self.pipeline.has_indexed_entries() {
            // P1: Use metadata-only volume lookup (zero per-volume `COUNT(*)` queries).
            let vols = self.pipeline.get_all_volumes_metadata();
            let active_vols: Vec<_> = vols
                .into_iter()
                .filter(|v| v.available && self.pipeline.is_volume_indexing_enabled(v.row_id))
                .collect();

            // P3: Distribute the global warmup allowance (<= 512) fairly across active
            // volumes with NO per-volume 128 floor that would exceed the global budget.
            let mut resolved_active = Vec::with_capacity(active_vols.len());
            for v in active_vols {
                if let Some(drive) = self.resolve_drive_letter_for_volume(&v) {
                    resolved_active.push((v.row_id, drive));
                }
            }
            let vol_count = resolved_active.len();
            let base_share = global_warmup_budget.checked_div(vol_count).unwrap_or(0);
            let remainder = global_warmup_budget.checked_rem(vol_count).unwrap_or(0);
            let mut remaining_global_warmup = global_warmup_budget;

            for (idx, (vol_id, drive)) in resolved_active.into_iter().enumerate() {
                let prefix = vec![drive, b':' as u16];
                let vol_epoch = self.pipeline.volume_snapshot_epoch(vol_id);
                let is_current = self.is_index_current(vol_id);
                active_vols_info.insert(
                    vol_id,
                    ActiveVolumeInfo {
                        is_current,
                        volume_id: vol_id,
                        prefix: prefix.clone(),
                        epoch: vol_epoch,
                    },
                );
                active_drive_map.insert(
                    fold_ascii_char(drive),
                    ActiveVolumeInfo {
                        is_current,
                        volume_id: vol_id,
                        prefix: prefix.clone(),
                        epoch: vol_epoch,
                    },
                );
                let mut vol_budget =
                    (base_share + usize::from(idx < remainder)).min(remaining_global_warmup);
                if !is_current {
                    // Crawled folders may be out of date or not filled in yet, so they are not
                    // offered unasked. The root alone still tells clients the drive is indexed.
                    vol_budget = vol_budget.min(1);
                }
                if vol_budget == 0 {
                    continue;
                }
                volume_exports_this_pass += 1;
                let vol_dirs = self
                    .pipeline
                    .export_directory_snapshot_bounded_pooled(vol_id, &prefix, vol_budget);
                for (path, dir) in vol_dirs {
                    if remaining_global_warmup == 0 {
                        break;
                    }
                    let norm = normalize_path_u16(&path);
                    let mut dir = dir;
                    if self.pipeline.index_may_omit_entries(vol_id, &norm) {
                        // Only the root is needed, to tell clients the drive is indexed.
                        if path != prefix {
                            continue;
                        }
                        dir = snapshot_dir_to_pooled(&self.enumerate_degraded_to_snapshot(&norm).0);
                    }
                    if let std::collections::btree_map::Entry::Vacant(e) = warmup_map.entry(norm) {
                        e.insert(dir);
                        remaining_global_warmup = remaining_global_warmup.saturating_sub(1);
                    }
                }
            }
        }

        // Reconcile cached working-set entries against current source coverage and epochs
        // before merging them into the budgeted snapshot, running all I/O outside `working_set` lock.
        let mut stale_indexed: Vec<PendingIndexedRefresh> = Vec::new();
        let mut lost_coverage_indexed: Vec<(Vec<u16>, u64)> = Vec::new();
        let mut promotable_degraded: Vec<PendingIndexedRefresh> = Vec::new();
        let mut identity_refreshes: Vec<PendingIdentityRefresh> = Vec::new();
        let mut uncovered_degraded: Vec<(Vec<u16>, Vec<u16>, u64)> = Vec::new();

        {
            let ws = self.working_set.lock();
            for (key, entry) in &ws.directories {
                match entry.source {
                    WatchSource::Indexed {
                        volume_row_id,
                        source_epoch,
                    } => {
                        if let Some(info) = active_vols_info.get(&volume_row_id) {
                            // `relist_folders_without_current_index` replaces the others.
                            if info.is_current
                                && source_epoch != info.epoch
                                && !self
                                    .pipeline
                                    .index_may_omit_entries(volume_row_id, &entry.canonical_path)
                            {
                                stale_indexed.push(PendingIndexedRefresh {
                                    key: key.clone(),
                                    canonical_path: entry.canonical_path.clone(),
                                    volume_id: volume_row_id,
                                    prefix: info.prefix.clone(),
                                    owner_token: entry.owner_token,
                                });
                            }
                        } else {
                            lost_coverage_indexed.push((key.clone(), entry.owner_token));
                        }
                    }
                    WatchSource::Degraded { watch_state } => {
                        let covering_volume = if entry.canonical_path.len() >= 2
                            && entry.canonical_path[1] == b':' as u16
                        {
                            active_drive_map.get(&fold_ascii_char(entry.canonical_path[0]))
                        } else {
                            None
                        };
                        if let Some(info) = covering_volume
                            && !info.is_current
                            && watch_state != DegradedWatchState::Uncovered
                            && entry.identity_epoch != Some(info.epoch)
                        {
                            identity_refreshes.push(PendingIdentityRefresh {
                                key: key.clone(),
                                canonical_path: entry.canonical_path.clone(),
                                owner_token: entry.owner_token,
                                directory: entry.directory.clone(),
                                index_epoch: info.epoch,
                            });
                        }
                        if let Some(info) = covering_volume.filter(|info| {
                            info.is_current
                                && !self
                                    .pipeline
                                    .index_may_omit_entries(info.volume_id, &entry.canonical_path)
                        }) {
                            promotable_degraded.push(PendingIndexedRefresh {
                                key: key.clone(),
                                canonical_path: entry.canonical_path.clone(),
                                volume_id: info.volume_id,
                                prefix: info.prefix.clone(),
                                owner_token: entry.owner_token,
                            });
                        } else if watch_state == DegradedWatchState::Uncovered {
                            uncovered_degraded.push((
                                key.clone(),
                                entry.canonical_path.clone(),
                                entry.owner_token,
                            ));
                        }
                    }
                }
            }
        }

        let mut refreshed_indexed: Vec<RefreshedIndexedEntry> =
            Vec::with_capacity(stale_indexed.len());
        for item in stale_indexed {
            let pre_epoch = self.pipeline.volume_snapshot_epoch(item.volume_id);
            let fresh = if self.pipeline.is_volume_indexing_enabled(item.volume_id) {
                self.pipeline.export_single_directory_snapshot(
                    item.volume_id,
                    &item.prefix,
                    &item.canonical_path,
                )
            } else {
                None
            };
            refreshed_indexed.push(RefreshedIndexedEntry {
                key: item.key,
                owner_token: item.owner_token,
                volume_id: item.volume_id,
                pre_epoch,
                fresh,
            });
        }

        let mut promoted_results: Vec<PromotedDegradedEntry> = Vec::new();
        for item in promotable_degraded {
            let pre_epoch = self.pipeline.volume_snapshot_epoch(item.volume_id);
            if self.pipeline.is_volume_indexing_enabled(item.volume_id)
                && let Some(fresh) = self.pipeline.export_single_directory_snapshot(
                    item.volume_id,
                    &item.prefix,
                    &item.canonical_path,
                )
            {
                promoted_results.push(PromotedDegradedEntry {
                    key: item.key,
                    old_token: item.owner_token,
                    volume_id: item.volume_id,
                    pre_epoch,
                    fresh,
                });
            }
        }

        let identified: Vec<(PendingIdentityRefresh, SnapshotDirectory)> = identity_refreshes
            .into_iter()
            .map(|item| {
                let mut directory = item.directory.clone();
                self.attach_index_identity(&mut directory, &item.canonical_path);
                (item, directory)
            })
            .collect();

        let mut revalidated_degraded: Vec<(Vec<u16>, u64, SnapshotDirectory)> = Vec::new();
        for (key, canonical_path, owner_token) in uncovered_degraded {
            let (dir, _err) = self.enumerate_degraded_to_snapshot(&canonical_path);
            revalidated_degraded.push((key, owner_token, dir));
        }

        struct DemandCandidate {
            key: Vec<u16>,
            canonical_path: Vec<u16>,
            content_rev: u64,
            last_touch: u64,
            requested: bool,
            pooled: PooledSnapshotDirectory,
            prefer_warmup_if_present: bool,
        }

        let mut watches_to_retire: Vec<(Vec<u16>, u64)> = Vec::new();
        let mut demand_candidates: Vec<DemandCandidate> = Vec::new();
        let mut captured_demand: Vec<(Vec<u16>, DirectoryDemand, Option<u64>)> = Vec::new();
        let mut final_ws_rev = {
            let mut ws = self.working_set.lock();

            for (key, expected_token) in lost_coverage_indexed {
                if ws
                    .directories
                    .get(&key)
                    .is_some_and(|e| e.owner_token == expected_token && e.source.is_indexed())
                    && ws.directories.remove(&key).is_some()
                {
                    ws.indexed_count = ws.indexed_count.saturating_sub(1);
                    ws.revision = ws.revision.wrapping_add(1);
                }
            }

            for item in refreshed_indexed {
                let next_rev = ws.revision.wrapping_add(1);
                if let Some(entry) = ws.directories.get_mut(&item.key)
                    && entry.owner_token == item.owner_token
                    && matches!(
                        entry.source,
                        WatchSource::Indexed { volume_row_id, .. } if volume_row_id == item.volume_id
                    )
                {
                    entry.content_rev = next_rev;
                    if let Some(fresh_dir) = item.fresh {
                        entry.directory = fresh_dir;
                        entry.source = WatchSource::Indexed {
                            volume_row_id: item.volume_id,
                            source_epoch: item.pre_epoch,
                        };
                    } else if active_vols_info.contains_key(&item.volume_id) {
                        entry.directory = SnapshotDirectory {
                            status: DirectoryEnumerationStatus::NotFound,
                            entries: Vec::new(),
                            ..Default::default()
                        };
                        entry.source = WatchSource::Indexed {
                            volume_row_id: item.volume_id,
                            source_epoch: item.pre_epoch,
                        };
                    } else {
                        ws.directories.remove(&item.key);
                        ws.indexed_count = ws.indexed_count.saturating_sub(1);
                    }
                    ws.revision = next_rev;
                }
            }

            for item in promoted_results {
                let can_promote = ws.directories.get(&item.key).is_some_and(|e| {
                    e.owner_token == item.old_token
                        && matches!(e.source, WatchSource::Degraded { .. })
                });
                if can_promote {
                    let new_token = ws.allocate_owner_token();
                    let next_rev = ws.revision.wrapping_add(1);
                    if let Some(entry) = ws.directories.get_mut(&item.key) {
                        watches_to_retire.push((entry.canonical_path.clone(), item.old_token));
                        entry.directory = item.fresh;
                        entry.source = WatchSource::Indexed {
                            volume_row_id: item.volume_id,
                            source_epoch: item.pre_epoch,
                        };
                        entry.owner_token = new_token;
                        entry.content_rev = next_rev;
                        ws.degraded_count = ws.degraded_count.saturating_sub(1);
                        ws.indexed_count += 1;
                        ws.revision = next_rev;
                    }
                }
            }

            for (item, directory) in identified {
                let next_rev = ws.revision.wrapping_add(1);
                if let Some(entry) = ws.directories.get_mut(&item.key)
                    && entry.owner_token == item.owner_token
                    && entry.directory == item.directory
                {
                    entry.identity_epoch = Some(item.index_epoch);
                    if entry.directory != directory {
                        entry.directory = directory;
                        entry.content_rev = next_rev;
                        ws.revision = next_rev;
                    }
                }
            }

            for (key, expected_token, fresh_dir) in revalidated_degraded {
                let next_rev = ws.revision.wrapping_add(1);
                if let Some(entry) = ws.directories.get_mut(&key)
                    && entry.owner_token == expected_token
                    && matches!(entry.source, WatchSource::Degraded { .. })
                {
                    entry.directory = fresh_dir;
                    entry.content_rev = next_rev;
                    ws.revision = next_rev;
                }
            }

            for (key, entry) in &ws.directories {
                match entry.source {
                    WatchSource::Indexed {
                        volume_row_id,
                        source_epoch,
                    } => {
                        let Some(info) = active_vols_info.get(&volume_row_id) else {
                            continue;
                        };
                        let prefer_warmup = warmup_map.contains_key(&entry.canonical_path)
                            && source_epoch <= info.epoch
                            && entry.directory.status == DirectoryEnumerationStatus::Success;
                        demand_candidates.push(DemandCandidate {
                            key: key.clone(),
                            canonical_path: entry.canonical_path.clone(),
                            content_rev: entry.content_rev,
                            last_touch: entry.last_touch,
                            requested: ws.demand.contains_key(key),
                            pooled: snapshot_dir_to_pooled(&entry.directory),
                            prefer_warmup_if_present: prefer_warmup,
                        });
                    }
                    WatchSource::Degraded { .. } => {
                        demand_candidates.push(DemandCandidate {
                            key: key.clone(),
                            canonical_path: entry.canonical_path.clone(),
                            content_rev: entry.content_rev,
                            last_touch: entry.last_touch,
                            requested: ws.demand.contains_key(key),
                            pooled: snapshot_dir_to_pooled(&entry.directory),
                            prefer_warmup_if_present: false,
                        });
                    }
                }
            }
            captured_demand.extend(ws.demand.iter().map(|(key, demand)| {
                let seen_rev = ws.directories.get(key).map(|e| e.content_rev);
                (key.clone(), demand.clone(), seen_rev)
            }));
            ws.revision
        };

        // The callback of such a watch may be waiting for this very publisher.
        for (path, old_token) in watches_to_retire {
            let _ = self.watcher.retire_if_token(&path, old_token);
        }

        // P3: Exact encoded-byte budgeting. Reserve requested demand directories first
        // (unanswered requests, then most recently touched), surface single oversized demands
        // explicitly without truncating them, then fill spare budget with optional warmup.
        demand_candidates.sort_by_key(|a| std::cmp::Reverse((a.requested, a.last_touch)));

        let mut selected_demand: BTreeMap<Vec<u16>, PooledSnapshotDirectory> = BTreeMap::new();
        // Content revision of every working-set entry that this generation will hold.
        let mut included: HashMap<Vec<u16>, u64> = HashMap::new();
        let mut oversized_demands: Vec<(Vec<u16>, Vec<u16>, u64)> = Vec::new();
        let mut budget_remaining = max_payload_bytes.saturating_sub(4);

        for cand in demand_candidates {
            let pooled = if cand.prefer_warmup_if_present {
                warmup_map
                    .remove(&cand.canonical_path)
                    .unwrap_or(cand.pooled)
            } else {
                warmup_map.remove(&cand.canonical_path);
                cand.pooled
            };
            let entry_bytes = serialized_pooled_directory_bytes(&cand.canonical_path, &pooled);
            let fits_alone = entry_bytes
                .and_then(|b| b.checked_add(4))
                .is_some_and(|total| total <= max_payload_bytes);
            if !fits_alone {
                oversized_demands.push((cand.key, cand.canonical_path, cand.content_rev));
                continue;
            }
            let bytes = entry_bytes.expect("checked above");
            if bytes <= budget_remaining {
                budget_remaining = budget_remaining.saturating_sub(bytes);
                included.insert(cand.key, cand.content_rev);
                selected_demand.insert(cand.canonical_path, pooled);
            }
        }

        // Surface unrecoverable oversized demand explicitly and replace its working-set entry with an
        // empty IoError listing so subsequent smaller requests still succeed. Only the content that
        // was measured may be replaced or reported.
        if !oversized_demands.is_empty() {
            self.invoke_publish_hook(
                UiServerPublishHookPoint::BeforeOversizeAccounting,
                pipeline_epoch,
            );
            let mut rejected: Vec<Vec<u16>> = Vec::new();
            {
                let mut ws = self.working_set.lock();
                let inputs_current = ws.revision == final_ws_rev;
                if !inputs_current && *superseded_retries < max_superseded_retries {
                    *superseded_retries += 1;
                    return (true, false);
                }
                for (key, canonical_path, measured_rev) in oversized_demands {
                    let next_rev = ws.revision.wrapping_add(1);
                    let Some(entry) = ws
                        .directories
                        .get_mut(&key)
                        .filter(|entry| entry.content_rev == measured_rev)
                    else {
                        continue;
                    };
                    entry.directory = SnapshotDirectory {
                        status: DirectoryEnumerationStatus::IoError,
                        entries: Vec::new(),
                        ..Default::default()
                    };
                    entry.content_rev = next_rev;
                    let err_pooled = snapshot_dir_to_pooled(&entry.directory);
                    ws.revision = next_rev;
                    ws.demand.remove(&key);
                    if let Some(err_bytes) =
                        serialized_pooled_directory_bytes(&canonical_path, &err_pooled)
                        && err_bytes <= budget_remaining
                    {
                        budget_remaining = budget_remaining.saturating_sub(err_bytes);
                        included.insert(key, next_rev);
                        selected_demand.insert(canonical_path.clone(), err_pooled);
                    }
                    rejected.push(canonical_path);
                }
                // Our own replacements are covered. Anything else keeps the older revision, so this
                // generation is not credited with it and another pass follows.
                if inputs_current {
                    final_ws_rev = ws.revision;
                }
            }
            self.publish_gate.lock().stats.oversized_demand_rejections += rejected.len() as u64;
            for canonical_path in &rejected {
                self.broadcast_directory_error(DirectoryErrorReason::PublishFailed, canonical_path);
            }
        }

        let demand_dir_count = selected_demand.len();
        let mut combined_map = selected_demand.clone();
        let mut warmup_dir_count = 0usize;
        for (path, pooled) in warmup_map {
            if combined_map.contains_key(&path) {
                continue;
            }
            if let Some(entry_bytes) = serialized_pooled_directory_bytes(&path, &pooled)
                && entry_bytes <= budget_remaining
            {
                budget_remaining = budget_remaining.saturating_sub(entry_bytes);
                combined_map.insert(path, pooled);
                warmup_dir_count += 1;
            }
        }

        // Optional deterministic test hook right before source-revision validation & commit (P2).
        self.invoke_publish_hook(
            UiServerPublishHookPoint::AfterExportBeforeCommit,
            pipeline_epoch,
        );

        // P2: Validate source revisions before publication so an older build cannot
        // commit stale data when newer revisions have already arrived.
        let cur_pipeline_epoch = self.pipeline.query_visible_epoch();
        {
            let mut ws = self.working_set.lock();
            if (cur_pipeline_epoch != pipeline_epoch || ws.revision != final_ws_rev)
                && *superseded_retries < max_superseded_retries
            {
                *superseded_retries += 1;
                return (true, false);
            }
            // Entries that this generation leaves out stop being visible before it replaces the
            // current one, so a request that arrives in between is recorded as unanswered.
            for (key, entry) in &mut ws.directories {
                if !included.contains_key(key) {
                    entry.visible_rev = None;
                }
            }
        }

        let mut timings = crate::snapshot_publisher::PublishTimings::default();
        let mut gen_id = self.publish_mapping(&combined_map, &mut timings);

        // P3: If full combined publication returned 0 (e.g. tight section limit), drop
        // optional warmup directories and retry with demand-only before failing!
        if gen_id == 0 && warmup_dir_count > 0 {
            gen_id = self.publish_mapping(&selected_demand, &mut timings);
            if gen_id > 0 {
                warmup_dir_count = 0;
            }
        }

        let unanswered = {
            let mut ws = self.working_set.lock();
            if gen_id > 0 {
                for (key, included_rev) in &included {
                    if let Some(entry) = ws.directories.get_mut(key)
                        && entry.content_rev == *included_rev
                    {
                        entry.visible_rev = Some(*included_rev);
                    }
                }
            }
            ws.settle_demand(captured_demand)
        };
        {
            let mut gate = self.publish_gate.lock();
            gate.stats.volume_export_calls += volume_exports_this_pass;
            if gen_id > 0 {
                gate.last_published_sig = Some((pipeline_epoch, final_ws_rev));
                gate.stats.committed_generations += 1;
                gate.stats.last_warmup_dirs = warmup_dir_count;
                gate.stats.last_demand_dirs = demand_dir_count;
                gate.stats.last_encoded_bytes = timings.serialized_bytes;
            }
        }
        if gen_id > 0 {
            self.broadcast_new_generation(gen_id);
        }
        // Requests that did not fit next to newer ones, or whose publication failed, end here. Only
        // the clients that asked are told, because others may still show an earlier listing.
        for request in unanswered {
            for client in request.clients {
                self.send_directory_error(
                    client,
                    DirectoryErrorReason::PublishFailed,
                    &request.canonical_path,
                );
            }
        }

        // If inputs advanced after our snapshot was captured, retain a pending refresh!
        let post_changed = self.pipeline.query_visible_epoch() != pipeline_epoch
            || self.working_set.lock().revision != final_ws_rev;
        (post_changed && gen_id > 0, gen_id > 0)
    }

    pub fn broadcast_new_generation(&self, generation_id: u64) {
        let clients: Vec<Arc<ClientSession>> = self.clients.lock().values().cloned().collect();
        for c in clients {
            c.enqueue_new_generation(generation_id);
        }
    }

    pub fn broadcast_engine_status(&self, status: PrivilegedPathStatus) {
        {
            let mut guard = self.last_privileged_status.lock();
            if *guard == status {
                return;
            }
            *guard = status;
        }
        let clients: Vec<Arc<ClientSession>> = self.clients.lock().values().cloned().collect();
        for c in clients {
            c.enqueue_engine_status(status);
        }
    }

    pub fn broadcast_volume_status(&self, statuses: &[VolumeStatusRecord]) {
        let Some(payload) = encode_volume_status(statuses) else {
            return;
        };
        {
            let mut guard = self.last_volume_status_payload.lock();
            if *guard == payload {
                return;
            }
            *guard = payload.clone();
        }
        let clients: Vec<Arc<ClientSession>> = self.clients.lock().values().cloned().collect();
        for c in clients {
            c.enqueue_volume_status(payload.clone());
        }
    }

    fn on_client_connected(self: &Arc<Self>, pipe: OwnedHandle, shutdown_event: Arc<EventGuard>) {
        // Reap completed reader threads during normal operation so reconnect loops keep
        // retained thread handles bounded before shutdown.
        self.reap_finished_reader_threads();

        if !self.running.load(Ordering::Acquire) {
            return;
        }

        if self
            .peer_session_verification_enabled
            .load(Ordering::Acquire)
            && !verify_peer_session(
                pipe.as_raw(),
                self.session_id.load(Ordering::Acquire) as u32,
            )
        {
            let _ = append_diagnostic(
                &DiagnosticEvent {
                    category: DiagnosticCategory::UiInteraction,
                    code: DiagnosticCode::EngineSignatureRejected,
                    state: "peer_session_mismatch".to_owned(),
                    ..Default::default()
                },
                DiagnosticFormat::Text,
            );
            return;
        }

        let (max_frames, max_bytes, write_timeout) = *self.outbound_limits.lock();
        let client_id = self.next_client_id.fetch_add(1, Ordering::AcqRel);
        let pipe_arc = Arc::new(pipe);
        let client = Arc::new(ClientSession {
            id: client_id,
            pipe: Arc::clone(&pipe_arc),
            outbound_mutex: Mutex::new(ClientOutboundQueue::with_limits(max_frames, max_bytes)),
            outbound_cv: Condvar::new(),
            disconnect_requested: AtomicBool::new(false),
            write_timeout,
            writer_thread: Mutex::new(None),
        });

        let writer_fault = self
            .spawn_fault_injector
            .lock()
            .clone()
            .is_some_and(|f| f(UiServerWorkerKind::Writer));
        let c_write = Arc::clone(&client);
        let shutdown_write = Arc::clone(&shutdown_event);
        let writer = if writer_fault {
            None
        } else {
            thread::Builder::new()
                .name(format!("ff-ui-write-{client_id}"))
                .spawn(move || client_writer_loop(c_write, shutdown_write))
                .ok()
        };
        let Some(writer_handle) = writer else {
            // Writer failed to start: never register half-created session; pipe drops cleanly.
            client.request_close_and_cancel();
            return;
        };
        *client.writer_thread.lock() = Some(writer_handle);

        let active_count = {
            let mut guard = self.clients.lock();
            if !self.running.load(Ordering::Acquire) {
                drop(guard);
                client.request_close_and_cancel();
                if let Some(h) = client.writer_thread.lock().take() {
                    let _ = h.join();
                }
                return;
            }
            guard.insert(client_id, Arc::clone(&client));
            guard.len()
        };
        if let Some(cb) = self.active_client_count_callback.lock().clone() {
            cb(active_count);
        }

        let reader_fault = self
            .spawn_fault_injector
            .lock()
            .clone()
            .is_some_and(|f| f(UiServerWorkerKind::Reader));
        let srv = Arc::clone(self);
        let reader_client = Arc::clone(&client);
        let reader_handle = if reader_fault {
            None
        } else {
            thread::Builder::new()
                .name(format!("ff-ui-read-{client_id}"))
                .spawn(move || srv.client_reader_loop(reader_client, shutdown_event))
                .ok()
        };
        if let Some(h) = reader_handle {
            self.client_reader_threads.lock().push(h);
        } else {
            // Reader failed to start: roll back registration, stop writer, cancel pipe, and join
            // outside shared locks so zero handles/registrations leak.
            self.retire_client_session(&client);
        }
    }

    fn retire_client_session(&self, client: &Arc<ClientSession>) {
        client.request_close_and_cancel();
        self.search_coordinator.remove_client(client.id);
        self.aggregate_coordinator.remove_client(client.id);
        {
            let mut dq = self.dir_queue_state.lock();
            let mut i = 0usize;
            while i < dq.queue.len() {
                dq.queue[i].requesters.retain(|&cid| cid != client.id);
                if dq.queue[i].requesters.is_empty() {
                    if let Some(removed) = dq.queue.remove(i) {
                        let key: Vec<u16> = removed
                            .path_u16
                            .iter()
                            .map(|&c| fold_ascii_char(c))
                            .collect();
                        dq.in_queue_keys.remove(&key);
                    }
                } else {
                    i += 1;
                }
            }
        }
        let removed_remaining = {
            let mut guard = self.clients.lock();
            guard.remove(&client.id).map(|_| guard.len())
        };
        if let Some(remaining) = removed_remaining
            && let Some(cb) = self.active_client_count_callback.lock().clone()
        {
            cb(remaining);
        }
        if let Some(h) = client.writer_thread.lock().take() {
            let _ = h.join();
        }
    }

    fn client_reader_loop(
        self: &Arc<Self>,
        client: Arc<ClientSession>,
        shutdown_event: Arc<EventGuard>,
    ) {
        while !client.disconnect_requested.load(Ordering::Acquire)
            && self.running.load(Ordering::Acquire)
        {
            let (status, maybe_frame) = read_frame_overlapped_detailed_with_validator(
                client.pipe.as_ref(),
                Some(shutdown_event.as_ref()),
                None,
                validate_ui_frame,
            );
            match status {
                FrameReadStatus::Ok => {
                    let Some(frame) = maybe_frame else {
                        break;
                    };
                    self.notify_activity();
                    if let Some(msg_type) = UiMessageType::from_u16(frame.header.message_type) {
                        self.dispatch_client_message(&client, msg_type, &frame.payload);
                    }
                }
                FrameReadStatus::Timeout => continue,
                FrameReadStatus::Disconnected
                | FrameReadStatus::Cancelled
                | FrameReadStatus::ResourceFailure
                | FrameReadStatus::IoError(_)
                | FrameReadStatus::InvalidFrame(_) => break,
            }
        }

        self.retire_client_session(&client);
    }

    fn dispatch_client_message(
        self: &Arc<Self>,
        client: &Arc<ClientSession>,
        msg_type: UiMessageType,
        payload: &[u8],
    ) {
        match msg_type {
            UiMessageType::Subscribe => {
                let (generation_id, section_prefix) = self
                    .snapshot_publisher
                    .current_generation_and_section_prefix();
                if section_prefix.is_empty() || generation_id == 0 {
                    return;
                }
                {
                    let mut guard = client.outbound_mutex.lock();
                    guard.subscribed = true;
                }
                let ack = SubscribeAckPayload {
                    generation_id,
                    section_name: section_prefix.encode_utf16().collect(),
                };
                if let Some(encoded) = ack.encode() {
                    client.enqueue_discrete(UiMessageType::SubscribeAck, encoded);
                }

                let status = *self.last_privileged_status.lock();
                client.enqueue_engine_status(status);
                let statuses = self.volume_manager.get_volume_statuses();
                if !statuses.is_empty()
                    && let Some(encoded) = encode_volume_status(&statuses)
                {
                    client.enqueue_volume_status(encoded);
                }
            }
            UiMessageType::RequestDirectory => {
                let Some(req) = RequestDirectoryPayload::decode(payload) else {
                    return;
                };
                self.enqueue_directory_request(client.id, req.path);
            }
            UiMessageType::ReloadIndexingConfig => {
                self.volume_drive_cache.lock().clear();
                self.volume_manager.reload_settings();
                self.background_crawler.notify_settings_changed();
                self.relist_folders_without_current_index();
            }
            UiMessageType::RequestUnavailableVolumes => {
                let vols = self.volume_manager.get_unavailable_volumes();
                if let Some(encoded) = encode_unavailable_volumes(&vols) {
                    client.enqueue_discrete(UiMessageType::UnavailableVolumes, encoded);
                }
            }
            UiMessageType::ForgetUnavailableVolume => {
                let Some(req) = ForgetUnavailableVolumePayload::decode(payload) else {
                    return;
                };
                let status = self
                    .volume_manager
                    .forget_unavailable_volume(req.volume_row_id);
                let resp = ForgetUnavailableVolumeResultPayload {
                    volume_row_id: req.volume_row_id,
                    status,
                };
                client.enqueue_discrete(
                    UiMessageType::ForgetUnavailableVolumeResult,
                    resp.to_le_bytes().to_vec(),
                );
            }
            UiMessageType::RequestFolderAggregate => {
                let Some(req) = RequestFolderAggregatePayload::decode(payload) else {
                    return;
                };
                if req.volume_row_id <= 0 {
                    let result = FolderAggregateResultV2Payload {
                        request_id: req.request_id,
                        status: FolderAggregateStatus::NotFound,
                        item_count: 0,
                        total_size_bytes: 0,
                        total_allocated_size_bytes: 0,
                        allocated_bytes_known_count: 0,
                        allocated_bytes_total_count: 0,
                    };
                    client.enqueue_discrete(
                        UiMessageType::FolderAggregateResultV2,
                        result.to_le_bytes().to_vec(),
                    );
                    return;
                }
                let vol_id = VolumeRowId(req.volume_row_id);
                let parent_frn = FileId::new(req.parent_frn_low, req.parent_frn_high);
                let caller_revision = self.pipeline.volume_snapshot_epoch(vol_id);
                if let Err(status) = self.aggregate_coordinator.enqueue(
                    client.id,
                    req.request_id,
                    vol_id,
                    parent_frn,
                    caller_revision,
                ) {
                    let result = FolderAggregateResultV2Payload {
                        request_id: req.request_id,
                        status,
                        item_count: 0,
                        total_size_bytes: 0,
                        total_allocated_size_bytes: 0,
                        allocated_bytes_known_count: 0,
                        allocated_bytes_total_count: 0,
                    };
                    client.enqueue_discrete(
                        UiMessageType::FolderAggregateResultV2,
                        result.to_le_bytes().to_vec(),
                    );
                }
            }
            UiMessageType::RequestVolumeStatus => {
                let statuses = self.volume_manager.get_volume_statuses();
                if let Some(encoded) = encode_volume_status(&statuses) {
                    client.enqueue_discrete(UiMessageType::VolumeStatus, encoded);
                }
            }
            UiMessageType::SetIndexingPaused => {
                let Some(req) = SetIndexingPausedPayload::decode(payload) else {
                    return;
                };
                if req.scope == 0 {
                    self.volume_manager.set_paused(req.paused);
                } else {
                    self.volume_manager
                        .set_volume_paused(u16::from(req.scope), req.paused);
                    self.background_crawler
                        .set_volume_paused(u16::from(req.scope), req.paused);
                }
            }
            UiMessageType::RequestIndexedSearch => {
                let Some(req) = parse_indexed_search_request(payload) else {
                    return;
                };
                match self.search_coordinator.enqueue(client.id, req) {
                    Ok((_, Some(superseded_req_id))) => {
                        self.send_search_error_response(
                            client,
                            superseded_req_id,
                            IndexedSearchStatus::Cancelled,
                        );
                    }
                    Ok((_, None)) => {}
                    Err((request_id, status)) => {
                        self.send_search_error_response(client, request_id, status);
                    }
                }
            }
            UiMessageType::CancelIndexedSearch => {
                let Some(req) = CancelIndexedSearchPayload::decode(payload) else {
                    return;
                };
                self.search_coordinator.cancel(client.id, req.request_id);
            }
            UiMessageType::ReleaseDirectoryWatches => {
                let Some(req) = parse_release_directory_watches_request(payload) else {
                    return;
                };
                let released_count = self.release_directory_watches(&req.paths);
                let ack = ReleaseDirectoryWatchesAckPayload {
                    request_id: req.request_id,
                    released_count,
                };
                client.enqueue_discrete(
                    UiMessageType::ReleaseDirectoryWatchesAck,
                    ack.to_le_bytes().to_vec(),
                );
            }
            UiMessageType::RequestStorageSnapshot => {
                let Some(req) = parse_request_storage_snapshot(payload) else {
                    return;
                };
                self.handle_storage_snapshot_request(client, req.request_id, &req.scope_path);
            }
            _ => {}
        }
    }

    fn enqueue_directory_request(&self, client_id: u64, path_u16: Vec<u16>) {
        let canonical = normalize_path_u16(&path_u16);
        let key: Vec<u16> = canonical.iter().map(|&c| fold_ascii_char(c)).collect();
        let release_seq = self.working_set.lock().release_seq;

        let mut immediate_error: Option<(Vec<u64>, Vec<u16>)> = None;
        {
            let mut guard = self.dir_queue_state.lock();
            if guard.stopping || !guard.workers_available {
                immediate_error = Some((vec![client_id], canonical));
            } else if guard.in_queue_keys.contains(&key) {
                // Advance queued item's release sequence and track all requesting clients
                // within a bounded per-path cap so shared failures notify every requester (Z4).
                for item in &mut guard.queue {
                    let item_key: Vec<u16> =
                        item.path_u16.iter().map(|&c| fold_ascii_char(c)).collect();
                    if item_key == key {
                        item.release_seq_at_enqueue = release_seq;
                        if !item.requesters.contains(&client_id) {
                            if item.requesters.len() < K_MAX_DIRECTORY_REQUESTERS_PER_PATH {
                                item.requesters.push(client_id);
                            } else {
                                immediate_error = Some((vec![client_id], canonical));
                            }
                        }
                        break;
                    }
                }
            } else {
                if guard.queue.len() >= K_MAX_QUEUED_DIRECTORY_REQUESTS
                    && let Some(evicted) = guard.queue.pop_front()
                {
                    let evicted_key: Vec<u16> = evicted
                        .path_u16
                        .iter()
                        .map(|&c| fold_ascii_char(c))
                        .collect();
                    guard.in_queue_keys.remove(&evicted_key);
                    immediate_error = Some((evicted.requesters, evicted.path_u16));
                }
                guard.in_queue_keys.insert(key);
                guard.queue.push_back(QueuedDirectoryWork {
                    requesters: vec![client_id],
                    path_u16: canonical,
                    release_seq_at_enqueue: release_seq,
                });
                self.dir_queue_cv.notify_one();
            }
        }

        if let Some((affected_clients, err_path)) = immediate_error {
            for cid in affected_clients {
                self.send_directory_error(cid, DirectoryErrorReason::EnumerationFailed, &err_path);
            }
        }
    }

    fn directory_worker_loop(self: &Arc<Self>) {
        loop {
            let work = {
                let mut guard = self.dir_queue_state.lock();
                while guard.queue.is_empty() && !guard.stopping {
                    self.dir_queue_cv.wait(&mut guard);
                }
                if guard.stopping {
                    return;
                }
                let item = guard.queue.pop_front();
                if let Some(ref w) = item {
                    let key: Vec<u16> = w.path_u16.iter().map(|&c| fold_ascii_char(c)).collect();
                    guard.in_queue_keys.remove(&key);
                }
                item
            };

            let Some(work) = work else {
                continue;
            };
            self.process_directory_request(work);
        }
    }

    fn enumerate_degraded_to_snapshot(
        &self,
        path_u16: &[u16],
    ) -> (SnapshotDirectory, Option<DirectoryErrorReason>) {
        let injector = self.dir_enum_fault_injector.lock().clone();
        let injected = injector.and_then(|f| f(path_u16));
        if let Some(status) = injected {
            let reason = match status {
                DirectoryEnumerationStatus::AccessDenied => {
                    Some(DirectoryErrorReason::AccessDenied)
                }
                DirectoryEnumerationStatus::NotFound => {
                    Some(DirectoryErrorReason::NoLongerAvailable)
                }
                DirectoryEnumerationStatus::IoError => {
                    Some(DirectoryErrorReason::EnumerationFailed)
                }
                DirectoryEnumerationStatus::Success => None,
            };
            if reason.is_some() {
                return (
                    SnapshotDirectory {
                        status,
                        entries: Vec::new(),
                        ..Default::default()
                    },
                    reason,
                );
            }
        }

        let degraded = enumerate_directory_degraded(path_u16);
        match degraded.status {
            EnumerationStatus::Success => {
                let mut entries: Vec<SnapshotDirectoryEntry> = degraded
                    .entries
                    .into_iter()
                    .map(|e| SnapshotDirectoryEntry {
                        name: e.name,
                        is_directory: e.is_directory,
                        size_bytes: e.size_bytes,
                        allocated_size_bytes: e.allocated_size_bytes,
                        allocated_size_known: e.allocated_size_known,
                        attributes: e.attributes,
                        creation_time: e.creation_time,
                        last_modified_time: e.last_modified_time,
                        ..Default::default()
                    })
                    .collect();
                entries.sort_by(|a, b| {
                    b.is_directory
                        .cmp(&a.is_directory)
                        .then_with(|| compare_windows_path_u16(&a.name, &b.name))
                });
                let mut directory = SnapshotDirectory {
                    status: DirectoryEnumerationStatus::Success,
                    entries,
                    ..Default::default()
                };
                self.attach_index_identity(&mut directory, path_u16);
                (directory, None)
            }
            EnumerationStatus::AccessDenied => (
                SnapshotDirectory {
                    status: DirectoryEnumerationStatus::AccessDenied,
                    entries: Vec::new(),
                    ..Default::default()
                },
                Some(DirectoryErrorReason::AccessDenied),
            ),
            EnumerationStatus::NotFound => (
                SnapshotDirectory {
                    status: DirectoryEnumerationStatus::NotFound,
                    entries: Vec::new(),
                    ..Default::default()
                },
                Some(DirectoryErrorReason::NoLongerAvailable),
            ),
            EnumerationStatus::IoError => (
                SnapshotDirectory {
                    status: DirectoryEnumerationStatus::IoError,
                    entries: Vec::new(),
                    ..Default::default()
                },
                Some(DirectoryErrorReason::EnumerationFailed),
            ),
        }
    }

    /// Adds the index identities that folder sizes need to a listing that was read from disk.
    /// Everything else in the listing stays as the disk reported it.
    fn attach_index_identity(&self, directory: &mut SnapshotDirectory, path_u16: &[u16]) {
        if directory.status != DirectoryEnumerationStatus::Success
            || !self.pipeline.has_indexed_entries()
        {
            return;
        }
        let Some((volume_row_id, prefix)) = self.resolve_volume_and_prefix_for_path(path_u16)
        else {
            return;
        };
        let Some(indexed) =
            self.pipeline
                .export_single_directory_snapshot(volume_row_id, &prefix, path_u16)
        else {
            return;
        };
        if indexed.status != DirectoryEnumerationStatus::Success {
            return;
        }
        directory.volume_row_id = indexed.volume_row_id;
        directory.directory_id_low = indexed.directory_id_low;
        directory.directory_id_high = indexed.directory_id_high;
        directory.parent_id_low = indexed.parent_id_low;
        directory.parent_id_high = indexed.parent_id_high;
        let by_name: HashMap<&[u16], &SnapshotDirectoryEntry> = indexed
            .entries
            .iter()
            .map(|entry| (entry.name.as_slice(), entry))
            .collect();
        for entry in &mut directory.entries {
            if let Some(known) = by_name
                .get(entry.name.as_slice())
                .filter(|known| known.is_directory == entry.is_directory)
            {
                entry.volume_row_id = known.volume_row_id;
                entry.file_id_low = known.file_id_low;
                entry.file_id_high = known.file_id_high;
                entry.parent_id_low = known.parent_id_low;
                entry.parent_id_high = known.parent_id_high;
            }
        }
    }

    /// Lists folders from disk that were served from an index that is no longer kept current, or
    /// that new rules keep partly out of the index.
    fn relist_folders_without_current_index(&self) {
        /// Enough for every folder on screen without crowding out what clients ask for.
        const K_MAX_RELISTED_FOLDERS: usize = 16;

        let indexed: Vec<(VolumeRowId, Vec<u16>)> = self
            .working_set
            .lock()
            .directories
            .values()
            .filter_map(|entry| match entry.source {
                WatchSource::Indexed { volume_row_id, .. } => {
                    Some((volume_row_id, entry.canonical_path.clone()))
                }
                WatchSource::Degraded { .. } => None,
            })
            .collect();
        let outdated: HashSet<Vec<u16>> = indexed
            .into_iter()
            .filter(|(volume_row_id, path)| {
                !self.is_index_current(*volume_row_id)
                    || self.pipeline.index_may_omit_entries(*volume_row_id, path)
            })
            .map(|(_, path)| path)
            .collect();
        if outdated.is_empty() {
            return;
        }
        let mut relisted: Vec<(u64, Vec<u16>)> = Vec::new();
        {
            let mut ws = self.working_set.lock();
            for entry in ws.directories.values() {
                if matches!(entry.source, WatchSource::Indexed { .. })
                    && outdated.contains(&entry.canonical_path)
                {
                    relisted.push((entry.last_touch, entry.canonical_path.clone()));
                }
            }
            relisted.sort_by_key(|(last_touch, _)| std::cmp::Reverse(*last_touch));
            // The rest is listed again when it is next opened.
            for (_, path) in relisted.drain(relisted.len().min(K_MAX_RELISTED_FOLDERS)..) {
                let key: Vec<u16> = path.iter().map(|&c| fold_ascii_char(c)).collect();
                if ws.directories.remove(&key).is_some() {
                    ws.indexed_count = ws.indexed_count.saturating_sub(1);
                    ws.revision = ws.revision.wrapping_add(1);
                }
            }
        }
        for (_, path) in relisted {
            self.enqueue_directory_request(K_NO_CLIENT, path);
        }
    }

    fn invoke_directory_hook(&self, point: UiServerDirectoryHookPoint, path_u16: &[u16]) {
        let hook = self.directory_hook.lock().clone();
        if let Some(h) = hook {
            h(point, path_u16);
        }
    }

    fn process_directory_request(self: &Arc<Self>, work: QueuedDirectoryWork) {
        let mut dir = SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries: Vec::new(),
            ..Default::default()
        };
        let mut indexed_source: Option<(VolumeRowId, (u64, u64))> = None;

        if self.pipeline.has_indexed_entries()
            && let Some((vol_row_id, drive_prefix)) =
                self.resolve_volume_and_prefix_for_path(&work.path_u16)
            && self.is_index_current(vol_row_id)
            && !self
                .pipeline
                .index_may_omit_entries(vol_row_id, &work.path_u16)
        {
            let pre_epoch = self.pipeline.volume_snapshot_epoch(vol_row_id);
            if let Some(matched_dir) = self.pipeline.export_single_directory_snapshot(
                vol_row_id,
                &drive_prefix,
                &work.path_u16,
            ) {
                dir = matched_dir;
                indexed_source = Some((vol_row_id, pre_epoch));
            }
        }

        let mut error_reason: Option<DirectoryErrorReason> = None;
        let listed_at = self.working_set.lock().begin_listing();
        if indexed_source.is_none() {
            let (degraded_dir, reason) = self.enumerate_degraded_to_snapshot(&work.path_u16);
            dir = degraded_dir;
            error_reason = reason;
        }

        // Per-path release check before inserting into working set so releasing an
        // unrelated path never cancels this request, while releasing this path or stopping does.
        let (owner_token, watches_to_retire, _, already_watched) = {
            let mut ws = self.working_set.lock();
            if ws.stopping || !self.running.load(Ordering::Acquire) {
                return;
            }
            if ws.was_path_released_since(&work.path_u16, work.release_seq_at_enqueue) {
                return;
            }
            let key: Vec<u16> = work.path_u16.iter().map(|&c| fold_ascii_char(c)).collect();
            if indexed_source.is_none()
                && let Some(newer) = ws.newer_listing(&key, listed_at)
            {
                // The watch has read the folder again in the meantime.
                dir = newer.clone();
                error_reason = None;
            }
            let source = match indexed_source {
                Some((volume_row_id, source_epoch)) => WatchSource::Indexed {
                    volume_row_id,
                    source_epoch,
                },
                None => WatchSource::Degraded {
                    watch_state: if error_reason.is_some() {
                        DegradedWatchState::Uncovered
                    } else {
                        DegradedWatchState::Registering
                    },
                },
            };
            let touched = ws.touch_or_insert(work.path_u16.clone(), dir, source);
            if let Some(entry) = ws.directories.get_mut(&key) {
                entry.listed_at = entry.listed_at.max(listed_at);
            }
            // Enumeration failures are answered below.
            if error_reason.is_none() {
                ws.register_demand(&work.path_u16, &work.requesters);
            }
            touched
        };

        for (retire_path, retire_token) in watches_to_retire {
            let _ = self.watcher.unwatch_if_token(&retire_path, retire_token);
        }

        if let Some(reason) = error_reason {
            self.publish_snapshot();
            for cid in &work.requesters {
                self.send_directory_error(*cid, reason, &work.path_u16);
            }
            return;
        }

        // A watch can have ended, or have followed a folder that was renamed away.
        if indexed_source.is_none()
            && !(already_watched && self.watcher.is_watching_current_directory(&work.path_u16))
        {
            self.invoke_directory_hook(
                UiServerDirectoryHookPoint::AfterInsertBeforeWatchRegister,
                &work.path_u16,
            );

            if !self.running.load(Ordering::Acquire) {
                return;
            }

            let srv_weak = Arc::downgrade(self);
            let watched_path = work.path_u16.clone();
            let installed = self.watcher.watch_with_token(
                &work.path_u16,
                owner_token,
                Arc::new(move |evt| {
                    if let Some(srv) = srv_weak.upgrade() {
                        srv.on_watched_directory_changed(
                            &watched_path,
                            owner_token,
                            evt.overflow_or_rescan,
                        );
                    }
                }),
                true,
            );

            // Recheck ownership after registration: if server is stopping, or this path was
            // released, evicted, replaced, or promoted to indexed while registering, unwind
            // ONLY our own watch token outside the working-set lock without touching newer owners.
            let key: Vec<u16> = work.path_u16.iter().map(|&c| fold_ascii_char(c)).collect();
            let still_current_owner = {
                let mut ws = self.working_set.lock();
                if !ws.stopping
                    && self.running.load(Ordering::Acquire)
                    && let Some(entry) = ws.directories.get_mut(&key)
                    && entry.owner_token == owner_token
                    && matches!(entry.source, WatchSource::Degraded { .. })
                {
                    entry.source = WatchSource::Degraded {
                        watch_state: if installed {
                            DegradedWatchState::Active
                        } else {
                            DegradedWatchState::Uncovered
                        },
                    };
                    true
                } else {
                    false
                }
            };
            if !still_current_owner {
                let _ = self.watcher.unwatch_if_token(&work.path_u16, owner_token);
                return;
            }
            // The folder was listed before its watch was running, so a change in between was
            // never reported. Read it again now that later changes are.
            if installed && self.refresh_if_changed_since_listing(&work.path_u16, owner_token) {
                return;
            }
        }

        // The index can have stopped being current since it was asked, before the relisting that
        // follows from that could see this folder.
        if indexed_source.is_some_and(|(volume, _)| !self.is_index_current(volume)) {
            self.relist_folders_without_current_index();
        }

        // Free if clients can already read this listing.
        self.publish_snapshot();
    }

    fn resolve_volume_and_prefix_for_path(&self, path: &[u16]) -> Option<(VolumeRowId, Vec<u16>)> {
        if path.len() < 2 || path[1] != b':' as u16 {
            return None;
        }
        let target_drive = fold_ascii_char(path[0]);
        for vol in self.pipeline.get_all_volumes_metadata() {
            if !vol.available || !self.pipeline.is_volume_indexing_enabled(vol.row_id) {
                continue;
            }
            if let Some(drive) = self.resolve_drive_letter_for_volume(&vol)
                && fold_ascii_char(drive) == target_drive
            {
                return Some((vol.row_id, vec![drive, b':' as u16]));
            }
        }
        None
    }

    fn on_watch_evicted(&self, path_u16: &[u16], evicted_token: u64) {
        let key: Vec<u16> = normalize_path_u16(path_u16)
            .into_iter()
            .map(fold_ascii_char)
            .collect();
        let evicted = {
            let mut ws = self.working_set.lock();
            let should_evict = ws.directories.get(&key).is_some_and(|e| {
                e.owner_token == evicted_token && matches!(e.source, WatchSource::Degraded { .. })
            });
            if should_evict && ws.directories.remove(&key).is_some() {
                ws.degraded_count = ws.degraded_count.saturating_sub(1);
                ws.revision = ws.revision.wrapping_add(1);
                true
            } else {
                false
            }
        };
        if evicted && self.running.load(Ordering::Acquire) {
            self.publish_snapshot();
        }
    }

    /// Lists `path_u16` again and publishes it if it no longer matches what `owner_token` holds.
    fn refresh_if_changed_since_listing(&self, path_u16: &[u16], owner_token: u64) -> bool {
        let key: Vec<u16> = path_u16.iter().map(|&c| fold_ascii_char(c)).collect();
        let (fresh, _) = self.enumerate_degraded_to_snapshot(path_u16);
        let changed = self
            .working_set
            .lock()
            .directories
            .get(&key)
            .is_some_and(|e| e.owner_token == owner_token && e.directory != fresh);
        if changed {
            // Lists once more under the ordinary change path, which also reports failures.
            self.on_watched_directory_changed(path_u16, owner_token, true);
        }
        changed
    }

    fn on_watched_directory_changed(
        &self,
        path_u16: &[u16],
        expected_owner_token: u64,
        _overflow: bool,
    ) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }
        let canonical = normalize_path_u16(path_u16);
        let key: Vec<u16> = canonical.iter().map(|&c| fold_ascii_char(c)).collect();

        // Discard callbacks from evicted, released, replaced, or indexed-promoted owners
        // before doing any disk enumeration.
        {
            let ws = self.working_set.lock();
            let valid_owner = !ws.stopping
                && ws.directories.get(&key).is_some_and(|e| {
                    e.owner_token == expected_owner_token
                        && matches!(e.source, WatchSource::Degraded { .. })
                });
            if !valid_owner {
                return;
            }
        }
        // Without the index service nothing else tells the index about this change.
        self.background_crawler.note_folder_changed(&canonical);

        let listed_at = self.working_set.lock().begin_listing();
        let (fresh_dir, error_reason) = self.enumerate_degraded_to_snapshot(&canonical);

        self.invoke_directory_hook(
            UiServerDirectoryHookPoint::BeforeWatchCallbackApply,
            &canonical,
        );

        let updated = {
            let mut ws = self.working_set.lock();
            if ws.stopping || !self.running.load(Ordering::Acquire) {
                return;
            }
            let next_rev = ws.revision.wrapping_add(1);
            let Some(entry) = ws.directories.get_mut(&key) else {
                return;
            };
            if entry.owner_token != expected_owner_token
                || !matches!(entry.source, WatchSource::Degraded { .. })
            {
                return;
            }
            // A listing begun later is already there and has everything this one has.
            if entry.listed_at > listed_at {
                return;
            }
            entry.listed_at = listed_at;
            // Both normal notifications and overflow rescans publish fresh entries on
            // success, or a terminal failure status with empty entries (no stale rows)
            // on failure.
            entry.directory = fresh_dir;
            entry.content_rev = next_rev;
            ws.revision = next_rev;
            true
        };

        if updated {
            self.publish_snapshot();
            if let Some(reason) = error_reason {
                self.broadcast_directory_error(reason, &canonical);
            }
        }
    }

    fn release_directory_watches(&self, roots: &[Vec<u16>]) -> u32 {
        let normalized_roots: Vec<Vec<u16>> = roots.iter().map(|r| normalize_path_u16(r)).collect();

        let (removed_count, release_max_token) = {
            let mut ws = self.working_set.lock();
            ws.record_release(normalized_roots.clone());
            // Capture the highest owner token allocated BEFORE this release so the out-of-lock
            // watch sweep retires only pre-release tokens and never destroys newer registrations (Z3).
            let max_token = ws.next_owner_token.saturating_sub(1);
            let before = ws.directories.len();
            let mut removed_indexed = 0usize;
            let mut removed_degraded = 0usize;
            ws.directories.retain(|_, entry| {
                let drop_entry = normalized_roots.iter().any(|root| {
                    is_same_or_descendant_windows_path_u16(&entry.canonical_path, root)
                });
                if drop_entry {
                    if entry.source.is_indexed() {
                        removed_indexed += 1;
                    } else {
                        removed_degraded += 1;
                    }
                }
                !drop_entry
            });
            ws.indexed_count = ws.indexed_count.saturating_sub(removed_indexed);
            ws.degraded_count = ws.degraded_count.saturating_sub(removed_degraded);
            ws.demand.retain(|_, demand| {
                !normalized_roots.iter().any(|root| {
                    is_same_or_descendant_windows_path_u16(&demand.canonical_path, root)
                })
            });
            let removed = before.saturating_sub(ws.directories.len());
            if removed > 0 {
                ws.revision = ws.revision.wrapping_add(1);
            }
            (removed, max_token)
        };

        if let Some(first_root) = normalized_roots.first() {
            self.invoke_directory_hook(
                UiServerDirectoryHookPoint::BeforeReleaseUnwatch,
                first_root,
            );
        }

        let mut unwatched_total = 0usize;
        for root in &normalized_roots {
            unwatched_total = unwatched_total.saturating_add(
                self.watcher
                    .unwatch_subtree_if_token_le(root, release_max_token),
            );
        }
        removed_count.max(unwatched_total).min(u32::MAX as usize) as u32
    }

    fn search_worker_loop(self: &Arc<Self>) {
        loop {
            let job = {
                let mut guard = self.search_coordinator.state.lock();
                while guard.queue.is_empty() && !guard.stopping {
                    self.search_coordinator.cv.wait(&mut guard);
                }
                if guard.stopping {
                    return;
                }
                let Some(job) = guard.queue.pop_front() else {
                    continue;
                };
                guard.active_jobs.insert(job.job_seq);
                guard.active_count += 1;
                job
            };

            if !self
                .search_coordinator
                .is_job_cancelled(job.client_id, job.request_id, job.job_seq)
            {
                let client = self.clients.lock().get(&job.client_id).cloned();
                if let Some(client) = client {
                    let coordinator = &self.search_coordinator;
                    let cancel_check =
                        || coordinator.is_job_cancelled(job.client_id, job.request_id, job.job_seq);
                    let resp =
                        self.pipeline
                            .search_indexed(&job.request, None, Some(&cancel_check));
                    if !self.search_coordinator.is_job_cancelled(
                        job.client_id,
                        job.request_id,
                        job.job_seq,
                    ) {
                        if let Some((v2_bytes, _truncated)) =
                            serialize_indexed_search_response_v2(&resp)
                        {
                            client.enqueue_discrete(UiMessageType::IndexedSearchResultV2, v2_bytes);
                        } else if let Some((v1_bytes, _)) = serialize_indexed_search_response(&resp)
                        {
                            client.enqueue_discrete(UiMessageType::IndexedSearchResult, v1_bytes);
                        }
                    }
                }
            }

            self.search_coordinator
                .finish_job(job.client_id, job.request_id, job.job_seq);
        }
    }

    fn send_search_error_response(
        &self,
        client: &Arc<ClientSession>,
        request_id: u64,
        status: IndexedSearchStatus,
    ) {
        let resp = IndexedSearchResponse {
            request_id,
            status,
            truncated: false,
            candidates: Vec::new(),
        };
        if let Some((v2_bytes, _)) = serialize_indexed_search_response_v2(&resp) {
            client.enqueue_discrete(UiMessageType::IndexedSearchResultV2, v2_bytes);
        } else if let Some((v1_bytes, _)) = serialize_indexed_search_response(&resp) {
            client.enqueue_discrete(UiMessageType::IndexedSearchResult, v1_bytes);
        }
    }

    fn send_directory_error(&self, client_id: u64, reason: DirectoryErrorReason, path_u16: &[u16]) {
        let Some(client) = self.clients.lock().get(&client_id).cloned() else {
            return;
        };
        let payload = DirectoryErrorPayload {
            reason,
            path: path_u16.to_vec(),
        };
        if let Some(encoded) = payload.encode() {
            client.enqueue_discrete(UiMessageType::DirectoryError, encoded);
        }
    }

    fn broadcast_directory_error(&self, reason: DirectoryErrorReason, path_u16: &[u16]) {
        let payload = DirectoryErrorPayload {
            reason,
            path: path_u16.to_vec(),
        };
        let Some(encoded) = payload.encode() else {
            return;
        };
        let clients: Vec<Arc<ClientSession>> = self.clients.lock().values().cloned().collect();
        for c in clients {
            c.enqueue_discrete(UiMessageType::DirectoryError, encoded.clone());
        }
    }

    fn aggregate_worker_loop(self: &Arc<Self>) {
        loop {
            let (job_seq, key) = {
                let mut guard = self.aggregate_coordinator.state.lock();
                loop {
                    if guard.stopping {
                        return;
                    }
                    if let Some(next_key) = guard.queue.pop_front() {
                        if let Some(job) = guard.queued_jobs.remove(&next_key) {
                            let seq = job.job_seq;
                            // Atomically transition from queued to active with its proven
                            // lower-bound revision so compatible same-revision arrivals never
                            // split across two workers while post-commit arrivals route to a
                            // fresh successor traversal (Y1, Y2).
                            guard.active_key_to_seq.insert(next_key, seq);
                            guard.active_jobs.insert(seq, job);
                            guard.active_count += 1;
                            break (seq, next_key);
                        }
                        continue;
                    }
                    self.aggregate_coordinator.cv.wait(&mut guard);
                }
            };

            let result_template = if !self.aggregate_coordinator.is_job_cancelled(job_seq) {
                let coord = &self.aggregate_coordinator;
                let cancel_check = || coord.is_job_cancelled(job_seq);
                let (agg_opt, stats) = self.pipeline.get_folder_aggregate_until(
                    key.volume_row_id,
                    key.parent_frn,
                    &cancel_check,
                );
                if stats.cancelled {
                    None
                } else {
                    Some(match agg_opt {
                        Some(agg) => {
                            let status = if agg.truncated_or_overflowed || !agg.complete {
                                FolderAggregateStatus::Incomplete
                            } else {
                                FolderAggregateStatus::Resolved
                            };
                            FolderAggregateResultV2Payload {
                                request_id: 0,
                                status,
                                item_count: agg.item_count,
                                total_size_bytes: agg.total_size_bytes,
                                total_allocated_size_bytes: agg.total_allocated_size_bytes,
                                allocated_bytes_known_count: agg.allocated_bytes_known_count,
                                allocated_bytes_total_count: agg.allocated_bytes_total_count,
                            }
                        }
                        None => FolderAggregateResultV2Payload {
                            request_id: 0,
                            status: FolderAggregateStatus::NotFound,
                            item_count: 0,
                            total_size_bytes: 0,
                            total_allocated_size_bytes: 0,
                            allocated_bytes_known_count: 0,
                            allocated_bytes_total_count: 0,
                        },
                    })
                }
            } else {
                None
            };

            if result_template.is_none() {
                let agg_hook = self.aggregate_hook.lock().clone();
                if let Some(hook) = agg_hook {
                    hook(
                        UiServerAggregateHookPoint::AfterCancelObservedBeforeFinish,
                        job_seq,
                    );
                }
            }

            let waiters = self.aggregate_coordinator.finish_job(job_seq);
            let template_to_send = result_template.unwrap_or(FolderAggregateResultV2Payload {
                request_id: 0,
                status: FolderAggregateStatus::Incomplete,
                item_count: 0,
                total_size_bytes: 0,
                total_allocated_size_bytes: 0,
                allocated_bytes_known_count: 0,
                allocated_bytes_total_count: 0,
            });
            for w in waiters {
                let client = self.clients.lock().get(&w.client_id).cloned();
                if let Some(client) = client {
                    let mut resp = template_to_send;
                    resp.request_id = w.request_id;
                    client.enqueue_discrete(
                        UiMessageType::FolderAggregateResultV2,
                        resp.to_le_bytes().to_vec(),
                    );
                }
            }
        }
    }

    fn handle_storage_snapshot_request(
        &self,
        client: &Arc<ClientSession>,
        request_id: u64,
        scope_path: &[u16],
    ) {
        let Some(payload): Option<StorageSnapshotPayload> =
            self.pipeline.export_storage_snapshot(scope_path)
        else {
            let ready = StorageSnapshotReady {
                request_id,
                status: StorageSnapshotStatus::NotIndexed,
                payload_bytes: 0,
                section_name: Vec::new(),
            };
            if let Some(encoded) = serialize_storage_snapshot_ready(&ready) {
                client.enqueue_discrete(UiMessageType::StorageSnapshotReady, encoded);
            }
            return;
        };

        let session_id = self.session_id.load(Ordering::Acquire) as u32;
        let seq = self.storage_snapshot_seq.fetch_add(1, Ordering::Relaxed);
        let section_name = format!(
            r"Local\FastFiles.StorageSnapshot.{session_id}.{}.{seq}",
            self.instance_id
        );
        let ready = if let Some(payload_bytes) = self
            .storage_snapshot_publisher
            .publish(&section_name, &payload)
        {
            StorageSnapshotReady {
                request_id,
                status: StorageSnapshotStatus::Ready,
                payload_bytes,
                section_name: section_name.encode_utf16().collect(),
            }
        } else {
            StorageSnapshotReady {
                request_id,
                status: StorageSnapshotStatus::Failed,
                payload_bytes: 0,
                section_name: Vec::new(),
            }
        };

        if let Some(encoded) = serialize_storage_snapshot_ready(&ready) {
            client.enqueue_discrete(UiMessageType::StorageSnapshotReady, encoded);
        }
    }

    fn notify_activity(&self) {
        self.volume_manager.on_user_activity();
        let cb = self.activity_callback.lock().clone();
        if let Some(cb) = cb {
            cb();
        }
    }
}

fn snapshot_dir_to_pooled(dir: &SnapshotDirectory) -> PooledSnapshotDirectory {
    let mut builder = PooledSnapshotDirectoryBuilder::new();
    builder.set_status(dir.status);
    builder.set_identity(
        dir.volume_row_id,
        dir.directory_id_low,
        dir.directory_id_high,
        dir.parent_id_low,
        dir.parent_id_high,
    );
    for e in &dir.entries {
        let _ = builder.add_entry(
            &e.name,
            e.is_directory,
            e.size_bytes,
            e.allocated_size_bytes,
            e.allocated_size_known,
            e.attributes,
            e.creation_time,
            e.last_modified_time,
            e.volume_row_id,
            e.file_id_low,
            e.file_id_high,
            e.parent_id_low,
            e.parent_id_high,
        );
    }
    builder.build()
}

fn client_writer_loop(client: Arc<ClientSession>, shutdown_event: Arc<EventGuard>) {
    loop {
        let frame_to_send = {
            let mut guard = client.outbound_mutex.lock();
            loop {
                if guard.closed {
                    guard.active_write_bytes = 0;
                    return;
                }
                let has_state = guard.has_pending_state();
                let prefer_state = has_state
                    && (guard.discrete_frames.is_empty()
                        || guard.discrete_sent_since_state >= K_FAIR_DISCRETE_BURST_QUOTA);

                let next = if prefer_state {
                    guard.discrete_sent_since_state = 0;
                    if let Some(status) = guard.pending_engine_status.take() {
                        Some(OutboundFrame {
                            msg_type: UiMessageType::EngineStatus,
                            payload: EngineStatusPayload { status }.to_le_bytes().to_vec(),
                        })
                    } else if let Some(payload) = guard.pending_volume_status.take() {
                        Some(OutboundFrame {
                            msg_type: UiMessageType::VolumeStatus,
                            payload,
                        })
                    } else {
                        guard
                            .pending_new_generation
                            .take()
                            .map(|gen_id| OutboundFrame {
                                msg_type: UiMessageType::NewGeneration,
                                payload: NewGenerationPayload {
                                    generation_id: gen_id,
                                }
                                .to_le_bytes()
                                .to_vec(),
                            })
                    }
                } else if let Some(f) = guard.discrete_frames.pop_front() {
                    let f_bytes =
                        ff_protocol::frame::FRAME_HEADER_SIZE.saturating_add(f.payload.len());
                    guard.queued_discrete_bytes =
                        guard.queued_discrete_bytes.saturating_sub(f_bytes);
                    if has_state {
                        guard.discrete_sent_since_state =
                            guard.discrete_sent_since_state.saturating_add(1);
                    } else {
                        guard.discrete_sent_since_state = 0;
                    }
                    Some(f)
                } else {
                    None
                };

                if let Some(f) = next {
                    guard.active_write_bytes =
                        ff_protocol::frame::FRAME_HEADER_SIZE.saturating_add(f.payload.len());
                    break Some(f);
                }
                client.outbound_cv.wait(&mut guard);
            }
        };

        let Some(frame) = frame_to_send else {
            continue;
        };
        let deadline = Some(Instant::now() + client.write_timeout);
        let ok = write_frame_overlapped(
            client.pipe.as_ref(),
            frame.msg_type.to_u16(),
            &frame.payload,
            Some(shutdown_event.as_ref()),
            deadline,
        );
        {
            let mut guard = client.outbound_mutex.lock();
            guard.active_write_bytes = 0;
        }
        if !ok {
            // Cancel the paired reader immediately so it stops admitting new requests onto a
            // failed/stalled transport and tears down the session cleanly.
            client.request_close_and_cancel();
            break;
        }
    }
}

fn verify_peer_session(pipe: HANDLE, expected_session_id: u32) -> bool {
    let mut client_pid = 0u32;
    // SAFETY: `pipe` is a valid connected named-pipe handle and `client_pid` points to stack storage.
    if unsafe { GetNamedPipeClientProcessId(pipe, &mut client_pid) } == 0 || client_pid == 0 {
        return false;
    }

    let mut client_session = 0u32;
    // SAFETY: `ProcessIdToSessionId` checks `client_pid` and writes `client_session`.
    if unsafe { ProcessIdToSessionId(client_pid, &mut client_session) } == 0 {
        return false;
    }

    if client_session != expected_session_id {
        return false;
    }

    // SAFETY: `GetCurrentProcessId` takes no parameters; `OpenProcess` checks client process existence.
    let current_pid = unsafe { GetCurrentProcessId() };
    if client_pid != current_pid {
        // SAFETY: `PROCESS_QUERY_LIMITED_INFORMATION` verifies the process handle can be opened.
        let raw_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, client_pid) };
        // SAFETY: `raw_proc` was returned by `OpenProcess` above and is wrapped once here.
        let Some(_proc_guard) = (unsafe { OwnedHandle::from_raw(raw_proc) }) else {
            // SAFETY: Reads thread-local error from `OpenProcess` failure.
            let _err = unsafe { GetLastError() };
            return false;
        };
    }

    true
}

const fn fold_ascii_char(c: u16) -> u16 {
    if c >= b'a' as u16 && c <= b'z' as u16 {
        c - 32
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_coordinator_enforces_queue_limit_and_supersedes_client_requests() {
        let coord = SearchCoordinator::new();
        let make_req = |request_id: u64| IndexedSearchRequest {
            request_id,
            query: "foo".encode_utf16().collect(),
            scope_path: Vec::new(),
            scope: 0,
            sort_field: 0,
            descending: false,
            max_results: 16,
        };

        let (job10, sup0) = coord.enqueue(1, make_req(10)).unwrap();
        assert_eq!(sup0, None);
        let (job11, sup1) = coord.enqueue(1, make_req(11)).unwrap();
        assert_eq!(sup1, Some(10));
        assert!(coord.is_job_cancelled(1, 10, job10));
        assert!(!coord.is_job_cancelled(1, 11, job11));

        // Reusing request_id = 10 after cancellation allocates a fresh active job_seq.
        coord.cancel(1, 11);
        assert!(coord.is_job_cancelled(1, 11, job11));
        let (reused10, sup2) = coord.enqueue(1, make_req(10)).unwrap();
        assert_eq!(sup2, None);
        assert!(!coord.is_job_cancelled(1, 10, reused10));

        // Pane-tagged lanes (lane 1 & lane 2) on the same client do NOT supersede each other.
        let p0_req = (1u64 << K_SEARCH_LANE_SHIFT) | 100;
        let p1_req = (2u64 << K_SEARCH_LANE_SHIFT) | 101;
        let (p0_seq, p0_sup) = coord.enqueue(1, make_req(p0_req)).unwrap();
        let (p1_seq, p1_sup) = coord.enqueue(1, make_req(p1_req)).unwrap();
        assert_eq!(p0_sup, None);
        assert_eq!(p1_sup, None);
        assert!(!coord.is_job_cancelled(1, p0_req, p0_seq));
        assert!(!coord.is_job_cancelled(1, p1_req, p1_seq));
        // Cancelling pane 0 does NOT cancel pane 1.
        coord.cancel(1, p0_req);
        assert!(coord.is_job_cancelled(1, p0_req, p0_seq));
        assert!(!coord.is_job_cancelled(1, p1_req, p1_seq));
        coord.cancel(1, p1_req);

        for cid in 2..=8u64 {
            assert!(coord.enqueue(cid, make_req(1)).is_ok());
        }
        // 9th distinct client hits K_MAX_QUEUED_SEARCHES = 8.
        let overflow = coord.enqueue(99, make_req(1));
        assert_eq!(overflow, Err((1, IndexedSearchStatus::Unavailable)));
    }

    #[test]
    fn working_set_bounds_degraded_eviction_to_1024() {
        let mut ws = WorkingSetState::default();
        let mut retired_total = 0usize;
        for i in 0..(K_MAX_DEGRADED_WATCHED_DIRECTORIES + 5) {
            let p: Vec<u16> = format!(r"C:\Temp\Dir_{i}").encode_utf16().collect();
            let (_tok, retired, _changed, _watched) = ws.touch_or_insert(
                p,
                SnapshotDirectory::default(),
                WatchSource::Degraded {
                    watch_state: DegradedWatchState::Active,
                },
            );
            retired_total += retired.len();
        }
        let degraded_count = ws
            .directories
            .values()
            .filter(|d| !d.source.is_indexed())
            .count();
        assert_eq!(degraded_count, K_MAX_DEGRADED_WATCHED_DIRECTORIES);
        assert_eq!(ws.degraded_count, K_MAX_DEGRADED_WATCHED_DIRECTORIES);
        assert_eq!(ws.indexed_count, 0);
        assert_eq!(retired_total, 5);
    }

    struct ServerFixture {
        server: Arc<UiServer>,
        crawler: Arc<BackgroundVolumeCrawler>,
    }

    impl ServerFixture {
        fn new() -> Self {
            let pipeline = Arc::new(IndexPipeline::new());
            let volume_mgr = Arc::new(VolumeSessionManager::new(
                Arc::new(crate::privileged_connection::PrivilegedConnection::new()),
                Arc::clone(&pipeline),
            ));
            let crawler = Arc::new(BackgroundVolumeCrawler::new(
                Arc::clone(&pipeline),
                Arc::clone(&volume_mgr),
            ));
            let server = Arc::new(UiServer::new(
                pipeline,
                Arc::new(SnapshotPublisher::new()),
                Arc::new(DirectoryWatcher::new()),
                volume_mgr,
                Arc::clone(&crawler),
            ));
            server.running.store(true, Ordering::Release);
            Self { server, crawler }
        }

        /// Lists `path` from the disk as an opened folder and returns its owner token.
        fn open_folder(&self, path: &[u16]) -> u64 {
            let (listing, error) = self.server.enumerate_degraded_to_snapshot(path);
            assert!(error.is_none());
            let source = WatchSource::Degraded {
                watch_state: DegradedWatchState::Active,
            };
            self.server
                .working_set
                .lock()
                .touch_or_insert(path.to_vec(), listing, source)
                .0
        }
    }

    impl Drop for ServerFixture {
        fn drop(&mut self) {
            self.server.running.store(false, Ordering::Release);
        }
    }

    fn wide_path(path: &std::path::Path) -> Vec<u16> {
        normalize_path_u16(&path.to_string_lossy().encode_utf16().collect::<Vec<u16>>())
    }

    impl ServerFixture {
        fn request(&self, path: &[u16]) {
            let release_seq_at_enqueue = self.server.working_set.lock().release_seq;
            self.server.process_directory_request(QueuedDirectoryWork {
                path_u16: path.to_vec(),
                requesters: Vec::new(),
                release_seq_at_enqueue,
            });
        }

        fn listed(&self, path: &[u16]) -> Vec<String> {
            let key: Vec<u16> = path.iter().map(|&c| fold_ascii_char(c)).collect();
            let ws = self.server.working_set.lock();
            let entries = &ws.directories[&key].directory.entries;
            let names = entries.iter().map(|e| String::from_utf16_lossy(&e.name));
            names.collect()
        }
    }

    #[test]
    fn e9_a_listing_that_took_longer_does_not_replace_a_newer_one() {
        let fixture = ServerFixture::new();
        let dir = tempfile::tempdir().unwrap();
        let path = wide_path(dir.path());
        let token = fixture.open_folder(&path);
        let nested = AtomicBool::new(false);
        let (server, file) = (Arc::downgrade(&fixture.server), dir.path().join("new.txt"));
        *fixture.server.directory_hook.lock() = Some(Arc::new(move |point, path: &[u16]| {
            // The first listing is done but not stored when a second one overtakes it.
            if point == UiServerDirectoryHookPoint::BeforeWatchCallbackApply
                && !nested.swap(true, Ordering::AcqRel)
            {
                std::fs::write(&file, b"x").unwrap();
                let server = server.upgrade().unwrap();
                server.on_watched_directory_changed(path, token, false);
            }
        }));
        fixture
            .server
            .on_watched_directory_changed(&path, token, false);
        assert_eq!(fixture.listed(&path), ["new.txt"]);

        // The same for a request: what it read before the change is not kept.
        let ws = fixture.server.working_set.lock();
        let key: Vec<u16> = path.iter().map(|&c| fold_ascii_char(c)).collect();
        assert!(ws.newer_listing(&key, 1).is_some());
        assert!(ws.newer_listing(&key, ws.listing_seq).is_none());
    }

    #[test]
    fn e7_replaced_folder_keeps_updating_after_it_is_opened_again() {
        let fixture = ServerFixture::new();
        let dir = tempfile::tempdir().unwrap();
        let shown = dir.path().join("shown");
        std::fs::create_dir(&shown).unwrap();
        let path = wide_path(&shown);
        fixture.request(&path);
        std::fs::rename(&shown, dir.path().join("moved")).unwrap();
        std::fs::create_dir(&shown).unwrap();
        // Same empty listing as before.
        fixture.request(&path);
        std::fs::write(shown.join("new.txt"), b"x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while fixture.listed(&path).is_empty() {
            assert!(Instant::now() < deadline, "the new file never appears");
            thread::sleep(Duration::from_millis(10));
        }
        fixture.server.watcher.unwatch_all();
    }

    #[test]
    fn e3_watcher_changes_are_passed_on_to_the_index() {
        let fixture = ServerFixture::new();
        fixture.crawler.accept_changed_folders_for_testing();
        let dir = tempfile::tempdir().unwrap();
        let path = wide_path(dir.path());
        let token = fixture.open_folder(&path);
        fixture
            .server
            .on_watched_directory_changed(&path, token + 1, false);
        assert_eq!(fixture.crawler.changed_folder_count(), 0);
        fixture
            .server
            .on_watched_directory_changed(&path, token, false);
        assert_eq!(fixture.crawler.changed_folder_count(), 1);
    }

    #[test]
    fn publish_snapshot_skips_noop_when_pipeline_and_working_set_unchanged() {
        let pipeline = Arc::new(IndexPipeline::new());
        let publisher = Arc::new(SnapshotPublisher::new());
        let prefix = format!(r"Local\FastFiles.DirtyGateTest.{}", std::process::id());
        assert!(publisher.start(99, Some(&prefix)));
        let watcher = Arc::new(DirectoryWatcher::new());
        let conn = Arc::new(crate::privileged_connection::PrivilegedConnection::new());
        let volume_mgr = Arc::new(VolumeSessionManager::new(conn, Arc::clone(&pipeline)));
        let crawler = Arc::new(BackgroundVolumeCrawler::new(
            Arc::clone(&pipeline),
            Arc::clone(&volume_mgr),
        ));
        let server = UiServer::new(
            pipeline,
            Arc::clone(&publisher),
            watcher,
            volume_mgr,
            crawler,
        );

        let initial_gen = publisher.current_generation();
        server.publish_snapshot();
        let after_first = publisher.current_generation();
        assert_eq!(after_first, initial_gen + 1);

        // Second publish with identical (query_visible_epoch, working_set_revision) is a no-op.
        server.publish_snapshot();
        assert_eq!(publisher.current_generation(), after_first);

        // Touching working set bumps revision and triggers a fresh generation publish.
        {
            let mut ws = server.working_set.lock();
            let _ = ws.touch_or_insert(
                r"C:\Temp".encode_utf16().collect(),
                SnapshotDirectory::default(),
                WatchSource::Degraded {
                    watch_state: DegradedWatchState::Active,
                },
            );
        }
        server.publish_snapshot();
        assert_eq!(publisher.current_generation(), after_first + 1);

        publisher.stop();
    }
}
