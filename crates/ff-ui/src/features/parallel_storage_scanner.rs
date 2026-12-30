//! Work-stealing `crossbeam-deque` directory scanner over a lazy 2-level chunked
//! directory pool using `FileFullDirectoryInfo` (64 KiB 8-byte aligned reusable
//! per-worker buffer in a persistent scanner worker pool) with `FindFirstFileExW`
//! fallback, `FILE_FLAG_OPEN_NO_RECALL`, reparse-point loop guard, and
//! cloud-placeholder-safe attributes (`ParallelStorageScanner.*`).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering,
};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_deque::{Steal, Stealer, Worker};
use ff_ui_core::storage::{
    K_STORAGE_CATEGORY_OTHER, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_CLOUD_PLACEHOLDER,
    K_STORAGE_FLAG_DIR, K_STORAGE_FLAG_IDENTITY_UNCERTAIN, K_STORAGE_FLAG_PARTIAL,
    K_STORAGE_FLAG_SPARSE_OR_COMPRESSED, ScanCoverageStatus, StorageCategoryRuleset,
    StorageFileIdentity, StorageNode, StorageTree,
};
use ff_ui_win32::extended_path::{extended_length_path, strip_extended_length_prefix};
use ff_ui_win32::guards::{
    K_SEM_FAILCRITICALERRORS, K_SEM_NOOPENFILEERRORBOX, OwnedHandle, ThreadErrorModeGuard,
};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{
    ERROR_BAD_NET_RESP, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_LEVEL, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FULL_DIR_INFO,
    FILE_ID_BOTH_DIR_INFO, FILE_ID_EXTD_DIR_INFO, FILE_ID_INFO, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_LARGE_FETCH, FileFullDirectoryInfo, FileIdBothDirectoryInfo,
    FileIdExtdDirectoryInfo, FileIdInfo, FindClose, FindExInfoBasic, FindExSearchNameMatch,
    FindFirstFileExW, FindNextFileW, GetFileInformationByHandle, GetFileInformationByHandleEx,
    GetVolumeInformationByHandleW, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows_core::PCWSTR;

const K_ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
const K_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const K_ATTR_CLOUD_PLACEHOLDER_MASK: u32 =
    FILE_ATTRIBUTE_OFFLINE.0 | K_ATTR_RECALL_ON_OPEN | K_ATTR_RECALL_ON_DATA_ACCESS;
const K_ATTR_SPARSE_OR_COMPRESSED_MASK: u32 =
    FILE_ATTRIBUTE_SPARSE_FILE.0 | FILE_ATTRIBUTE_COMPRESSED.0;
const K_FILE_SUPPORTS_HARD_LINKS: u32 = 0x0040_0000;

const K_DIR_INFO_MODE_ID_EXTD: u8 = 0;
const K_DIR_INFO_MODE_ID_BOTH: u8 = 1;
const K_DIR_INFO_MODE_FULL: u8 = 2;
const K_DIR_INFO_MODE_FALLBACK: u8 = 3;

/// 64 KiB 8-byte aligned directory enumeration buffer (`8192 * u64`), reused across scans
/// inside the persistent scanner worker pool.
const K_ENUM_BUFFER_U64_LEN: usize = (64 * 1024) / std::mem::size_of::<u64>();
const K_ENUM_BUFFER_BYTES: u32 = (K_ENUM_BUFFER_U64_LEN * std::mem::size_of::<u64>()) as u32;

/// 2-level lazy directory pool: 64 groups x 256 chunks x 256 dirs = 4,194,304 directories.
/// Small scans (< 256 dirs) allocate only 1 group (2 KiB) + 1 chunk (~16 KiB).
const K_CHUNK_SHIFT: usize = 8;
const K_CHUNK_SIZE: usize = 1 << K_CHUNK_SHIFT; // 256 dirs per chunk
const K_GROUP_SHIFT: usize = 8;
const K_GROUP_SIZE: usize = 1 << K_GROUP_SHIFT; // 256 chunks per group (65,536 dirs)
const K_MAX_GROUPS: usize = 64; // 64 * 65,536 = 4,194,304 dirs
const K_MAX_CHUNKS: usize = K_MAX_GROUPS * K_GROUP_SIZE;
const K_MAX_POOL_THREADS: usize = 16;
/// Maximum number of retired (cancelled/blocked) scans kept in flight concurrently
/// before coalescing additional replacement requests into the single pending slot (U5).
pub const K_MAX_RETIRED_SCANS: usize = 4;
const K_MAX_TERMINAL_WAKE_RETRIES: usize = 3;

/// Configuration for [`ParallelStorageScanner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// `0` = auto (`clamp(hardware_concurrency, 4, 8)`).
    pub worker_threads: u32,
    pub progress_interval_ms: u32,
    pub snapshot_interval_ms: u32,
    pub use_allocated_for_order: bool,
    pub emit_progressive_snapshots: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            worker_threads: 0,
            progress_interval_ms: 150,
            snapshot_interval_ms: 750,
            use_allocated_for_order: false,
            emit_progressive_snapshots: true,
        }
    }
}

/// Explicit terminal outcome for an asynchronous [`ParallelStorageScanner`] run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanTerminalState {
    Completed,
    Cancelled,
    Failed,
}

/// Event delivered by [`ParallelStorageScanner::start_scan_events`].
#[derive(Debug, Clone)]
pub enum ScanEvent {
    Progress {
        files: u64,
        folders: u64,
        bytes: u64,
        tree: Option<Arc<StorageTree>>,
    },
    Finished {
        state: ScanTerminalState,
        files: u64,
        folders: u64,
        bytes: u64,
        tree: Option<Arc<StorageTree>>,
    },
}

/// Diagnostic metrics from the most recent completed or cancelled scan.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LastScanMetrics {
    pub intermediate_builds: u64,
    pub intermediate_build_ms: f64,
    pub skipped_unchanged_intervals: u64,
}

/// Coalesced storage scan update awaiting delivery to the UI thread.
#[derive(Debug, Clone)]
pub struct PendingStorageScanUpdate {
    pub scan_id: u64,
    pub scope_key: String,
    pub files: u64,
    pub folders: u64,
    pub bytes: u64,
    pub tree: Option<Arc<StorageTree>>,
    pub terminal: Option<ScanTerminalState>,
    /// `true` when the final wake failed and the terminal outcome was recovered via
    /// the tree-free fallback without retaining the abandoned final `Arc<StorageTree>`.
    pub final_tree_dropped: bool,
}

#[derive(Debug, Clone)]
struct TerminalScanOutcome {
    scan_id: u64,
    scope_key: String,
    state: ScanTerminalState,
    files: u64,
    folders: u64,
    bytes: u64,
    dropped_tree: bool,
}

struct DeliveryInner {
    active_scan_id: u64,
    destroyed: bool,
    wake_posted: bool,
    pending: Option<PendingStorageScanUpdate>,
    /// Tree-free terminal outcome retained across failed final UI wakes so the UI
    /// polling fallback always settles scanning state without retaining abandoned trees.
    terminal_fallback: Option<TerminalScanOutcome>,
}

/// Per-window bounded latest-value mailbox for storage scan updates.
///
/// Guarantees:
/// - At most ONE pending `Arc<StorageTree>` and ONE outstanding UI wake message at any time.
/// - Newer progress counters merge monotonically without dropping an undelivered tree.
/// - Terminal states (`Completed`, `Cancelled`, `Failed`) have priority over progress events.
/// - Synchronized take-and-rearm prevents lost wakes under concurrent producer/UI interleaving.
/// - Heavy tree payloads are immediately released on stale scan ID, post failure, scan
///   replacement, or destroy, while a tiny tree-free terminal outcome survives failed final
///   wakes so a UI polling fallback always exits scanning and marks incomplete data truthfully.
pub struct StorageScanDeliverySlot {
    inner: Mutex<DeliveryInner>,
}

impl Default for StorageScanDeliverySlot {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageScanDeliverySlot {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(DeliveryInner {
                active_scan_id: 0,
                destroyed: false,
                wake_posted: false,
                pending: None,
                terminal_fallback: None,
            }),
        }
    }

    /// Arms the slot for `scan_id`, dropping any superseded pending tree or terminal outcome.
    pub fn begin_scan(&self, scan_id: u64) {
        let mut inner = self.inner.lock();
        inner.active_scan_id = scan_id;
        inner.wake_posted = false;
        inner.pending = None;
        inner.terminal_fallback = None;
    }

    /// Invalidates any in-flight scan updates and drops any pending tree immediately.
    pub fn invalidate(&self, new_scan_id: u64) {
        let mut inner = self.inner.lock();
        inner.active_scan_id = new_scan_id;
        inner.wake_posted = false;
        inner.pending = None;
        inner.terminal_fallback = None;
    }

    /// Permanently disables publication and releases any pending payload on window teardown.
    pub fn destroy(&self) {
        let mut inner = self.inner.lock();
        inner.destroyed = true;
        inner.pending = None;
        inner.terminal_fallback = None;
        inner.wake_posted = false;
    }

    /// Publishes `event` for `scan_id`, coalescing into the single pending slot and invoking
    /// `post_wake` at most once while a wake is already outstanding.
    ///
    /// On terminal wake failure (after bounded retries), any heavy `Arc<StorageTree>` is
    /// dropped immediately while a tiny tree-free terminal outcome is preserved for UI
    /// polling fallback recovery (U4).
    pub fn publish(
        &self,
        scan_id: u64,
        scope_key: &str,
        event: ScanEvent,
        mut post_wake: impl FnMut() -> bool,
    ) -> bool {
        let (files, folders, bytes, new_tree, new_terminal) = match event {
            ScanEvent::Progress {
                files,
                folders,
                bytes,
                tree,
            } => (files, folders, bytes, tree, None),
            ScanEvent::Finished {
                state,
                files,
                folders,
                bytes,
                tree,
            } => (files, folders, bytes, tree, Some(state)),
        };

        let (should_post, is_terminal_event) = {
            let mut inner = self.inner.lock();
            if inner.destroyed || scan_id != inner.active_scan_id {
                return false;
            }
            if let Some(existing) = inner.pending.as_mut() {
                // Terminal state wins: never let a late progress event downgrade a terminal event.
                if existing.terminal.is_some() && new_terminal.is_none() {
                    return true;
                }
                existing.files = existing.files.max(files);
                existing.folders = existing.folders.max(folders);
                existing.bytes = existing.bytes.max(bytes);
                if new_tree.is_some() {
                    existing.tree = new_tree;
                } else if matches!(
                    new_terminal,
                    Some(ScanTerminalState::Cancelled | ScanTerminalState::Failed)
                ) {
                    existing.tree = None;
                }
                if new_terminal.is_some() {
                    existing.terminal = new_terminal;
                }
            } else {
                inner.pending = Some(PendingStorageScanUpdate {
                    scan_id,
                    scope_key: scope_key.to_owned(),
                    files,
                    folders,
                    bytes,
                    tree: new_tree,
                    terminal: new_terminal,
                    final_tree_dropped: false,
                });
            }
            let term = inner.pending.as_ref().is_some_and(|p| p.terminal.is_some());
            if inner.wake_posted {
                (false, term)
            } else {
                inner.wake_posted = true;
                (true, term)
            }
        };

        if !should_post {
            return true;
        }

        let attempts = if is_terminal_event {
            K_MAX_TERMINAL_WAKE_RETRIES
        } else {
            1
        };
        for attempt in 0..attempts {
            if post_wake() {
                return true;
            }
            if attempt + 1 < attempts {
                let inner = self.inner.lock();
                if inner.destroyed || inner.active_scan_id != scan_id {
                    break;
                }
                drop(inner);
                thread::yield_now();
            }
        }

        // Release heavy tree payload immediately on failed UI wake so trees are never
        // stranded in memory, while preserving only the tiny tree-free terminal outcome
        // so the UI polling fallback can settle scanning cleanly (U4).
        let dropped_payload = {
            let mut inner = self.inner.lock();
            inner.wake_posted = false;
            if inner.pending.as_ref().is_some_and(|p| p.scan_id == scan_id) {
                let taken = inner.pending.take();
                if let Some(ref p) = taken
                    && let Some(state) = p.terminal
                    && !inner.destroyed
                    && inner.active_scan_id == scan_id
                {
                    inner.terminal_fallback = Some(TerminalScanOutcome {
                        scan_id,
                        scope_key: p.scope_key.clone(),
                        state,
                        files: p.files,
                        folders: p.folders,
                        bytes: p.bytes,
                        dropped_tree: p.tree.is_some(),
                    });
                }
                taken
            } else {
                None
            }
        };
        drop(dropped_payload);
        false
    }

    /// Synchronously takes the coalesced update (or tree-free terminal fallback) and rearms
    /// wake posting under the same lock so no concurrent producer update can be stranded.
    #[must_use]
    pub fn take_pending(&self) -> Option<PendingStorageScanUpdate> {
        let mut inner = self.inner.lock();
        inner.wake_posted = false;
        if let Some(pending) = inner.pending.take() {
            inner.terminal_fallback = None;
            return Some(pending);
        }
        if let Some(tf) = inner.terminal_fallback.take()
            && !inner.destroyed
            && tf.scan_id == inner.active_scan_id
        {
            return Some(PendingStorageScanUpdate {
                scan_id: tf.scan_id,
                scope_key: tf.scope_key,
                files: tf.files,
                folders: tf.folders,
                bytes: tf.bytes,
                tree: None,
                terminal: Some(tf.state),
                final_tree_dropped: tf.dropped_tree,
            });
        }
        None
    }

    /// Returns `true` when either a pending update or a tree-free terminal fallback is ready.
    #[must_use]
    pub fn has_pending_update(&self) -> bool {
        let inner = self.inner.lock();
        inner.pending.is_some() || inner.terminal_fallback.is_some()
    }

    /// Returns `true` when a tree-free terminal fallback is waiting for UI polling recovery.
    #[must_use]
    pub fn has_terminal_fallback(&self) -> bool {
        self.inner.lock().terminal_fallback.is_some()
    }

    /// Returns `1` if a pending `Arc<StorageTree>` is currently buffered, `0` otherwise.
    #[must_use]
    pub fn pending_tree_count(&self) -> usize {
        let inner = self.inner.lock();
        usize::from(inner.pending.as_ref().is_some_and(|p| p.tree.is_some()))
    }

    /// Returns `true` if a UI wake notification is currently in flight.
    #[must_use]
    pub fn has_wake_posted(&self) -> bool {
        self.inner.lock().wake_posted
    }
}

pub type ScanProgressCallback = Box<dyn Fn(u64, u64, u64, Option<Arc<StorageTree>>) + Send + Sync>;
pub type ScanEventCallback = Box<dyn Fn(ScanEvent) + Send + Sync>;

#[derive(Debug, Clone, Default)]
struct ScannedEntry {
    name_offset: u32,
    name_len: u16,
    flags: u8,
    logical_bytes: u64,
    allocated_bytes: u64,
    modified_time: u64,
    file_id_low: u64,
    file_id_high: u64,
    child_dir_id: u32,
}

struct ScannedDirData {
    name_pool: Vec<u16>,
    entries: Vec<ScannedEntry>,
    volume_id: u64,
    partial: bool,
}

#[derive(Default)]
struct ScannedDirectory {
    data: OnceLock<ScannedDirData>,
}

struct DirChunk {
    items: Box<[ScannedDirectory]>,
}

impl DirChunk {
    fn new() -> Self {
        let mut items = Vec::with_capacity(K_CHUNK_SIZE);
        items.resize_with(K_CHUNK_SIZE, ScannedDirectory::default);
        Self {
            items: items.into_boxed_slice(),
        }
    }
}

struct ChunkGroup {
    chunks: [AtomicPtr<ScannedDirectory>; K_GROUP_SIZE],
}

impl ChunkGroup {
    fn new() -> Box<Self> {
        Box::new(Self {
            chunks: std::array::from_fn(|_| AtomicPtr::new(std::ptr::null_mut())),
        })
    }
}

struct WorkItem {
    dir_id: u32,
    /// Extended-length UTF-16 path without trailing NUL.
    ext_path_w: Vec<u16>,
}

struct PoolOwnedStorage {
    // Stable heap addresses required because `DirPool::groups` holds raw pointers into each group.
    #[allow(clippy::vec_box)]
    groups: Vec<Box<ChunkGroup>>,
    chunks: Vec<DirChunk>,
}

struct DirPool {
    groups: [AtomicPtr<ChunkGroup>; K_MAX_GROUPS],
    owned: Mutex<PoolOwnedStorage>,
    allocated_dirs: AtomicU32,
    any_partial: AtomicBool,
}

impl DirPool {
    fn new() -> Self {
        Self {
            groups: std::array::from_fn(|_| AtomicPtr::new(std::ptr::null_mut())),
            owned: Mutex::new(PoolOwnedStorage {
                groups: Vec::new(),
                chunks: Vec::new(),
            }),
            allocated_dirs: AtomicU32::new(0),
            any_partial: AtomicBool::new(false),
        }
    }

    fn allocate_range(&self, count: u32) -> Option<u32> {
        if count == 0 {
            return None;
        }
        let mut owned = self.owned.lock();
        let current = self.allocated_dirs.load(Ordering::Relaxed);
        let max_dirs = (K_MAX_CHUNKS * K_CHUNK_SIZE) as u32;
        if current >= max_dirs || count > max_dirs - current {
            self.any_partial.store(true, Ordering::Relaxed);
            return None;
        }
        let first_id = current;
        let last_id = current + count - 1;
        let first_chunk = (first_id as usize) >> K_CHUNK_SHIFT;
        let last_chunk = (last_id as usize) >> K_CHUNK_SHIFT;

        for c in first_chunk..=last_chunk {
            let group_idx = c >> K_GROUP_SHIFT;
            let in_group = c & (K_GROUP_SIZE - 1);
            let mut group_ptr = self.groups[group_idx].load(Ordering::Relaxed);
            if group_ptr.is_null() {
                let mut group = ChunkGroup::new();
                group_ptr = &raw mut *group;
                owned.groups.push(group);
                self.groups[group_idx].store(group_ptr, Ordering::Release);
            }
            // SAFETY: `group_ptr` points to a heap-allocated `Box<ChunkGroup>` owned by
            // `owned.groups` for the lifetime of `DirPool`.
            let group_ref = unsafe { &*group_ptr };
            if group_ref.chunks[in_group].load(Ordering::Relaxed).is_null() {
                let mut chunk = DirChunk::new();
                let raw = chunk.items.as_mut_ptr();
                owned.chunks.push(chunk);
                group_ref.chunks[in_group].store(raw, Ordering::Release);
            }
        }
        self.allocated_dirs
            .store(current + count, Ordering::Release);
        Some(first_id)
    }

    fn get_dir(&self, dir_id: u32) -> Option<&ScannedDirectory> {
        let chunk_idx = (dir_id as usize) >> K_CHUNK_SHIFT;
        let group_idx = chunk_idx >> K_GROUP_SHIFT;
        if group_idx >= K_MAX_GROUPS {
            return None;
        }
        let group_ptr = self.groups[group_idx].load(Ordering::Acquire);
        if group_ptr.is_null() {
            return None;
        }
        // SAFETY: `group_ptr` points to a heap-allocated `Box<ChunkGroup>` owned by `self.owned`
        // for the lifetime of `DirPool`.
        let group_ref = unsafe { &*group_ptr };
        let in_group = chunk_idx & (K_GROUP_SIZE - 1);
        let chunk_ptr = group_ref.chunks[in_group].load(Ordering::Acquire);
        if chunk_ptr.is_null() {
            return None;
        }
        let offset = (dir_id as usize) & (K_CHUNK_SIZE - 1);
        // SAFETY: `chunk_ptr` points to the heap-allocated `Box<[ScannedDirectory]>` of length
        // `K_CHUNK_SIZE` owned by `self.owned` for the lifetime of `DirPool`, and `offset < K_CHUNK_SIZE`.
        Some(unsafe { &*chunk_ptr.add(offset) })
    }
}

struct JobCompletion {
    remaining: AtomicU32,
    lock: Mutex<()>,
    cv: Condvar,
}

impl JobCompletion {
    fn new(count: u32) -> Arc<Self> {
        Arc::new(Self {
            remaining: AtomicU32::new(count),
            lock: Mutex::new(()),
            cv: Condvar::new(),
        })
    }

    fn signal_one(&self) {
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _g = self.lock.lock();
            self.cv.notify_all();
        }
    }

    fn wait(&self) {
        if self.remaining.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut g = self.lock.lock();
        while self.remaining.load(Ordering::Acquire) > 0 {
            self.cv.wait(&mut g);
        }
    }
}

struct PoolJob {
    session: Arc<Session>,
    worker_idx: usize,
    local_worker: Worker<WorkItem>,
    stealers: Arc<[Stealer<WorkItem>]>,
    completion: Arc<JobCompletion>,
}

/// Ensures every admitted `PoolJob` settles its `JobCompletion` obligation exactly once
/// and marks the session failed (waking all peers and the coordinator) if unwinding occurs.
struct JobSettlementGuard {
    session: Arc<Session>,
    completion: Arc<JobCompletion>,
    completed_ok: bool,
}

impl Drop for JobSettlementGuard {
    fn drop(&mut self) {
        if !self.completed_ok {
            self.session.mark_failed();
        }
        self.completion.signal_one();
    }
}

type ThreadSpawnFn = Arc<
    dyn Fn(&str, Box<dyn FnOnce() + Send + 'static>) -> io::Result<JoinHandle<()>> + Send + Sync,
>;

fn default_thread_spawner() -> ThreadSpawnFn {
    Arc::new(|name, body| thread::Builder::new().name(name.to_owned()).spawn(body))
}

struct PoolState {
    queue: VecDeque<PoolJob>,
    live_threads: usize,
    spawning_threads: usize,
    idle_threads: usize,
    shutdown: bool,
}

/// Persistent lightweight scanner worker pool keeping pre-warmed OS threads and
/// reusable 64 KiB `FileFullDirectoryInfo` buffers across scans.
struct ScannerWorkerPool {
    max_threads: usize,
    state: Mutex<PoolState>,
    cv: Condvar,
    spawner: ThreadSpawnFn,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

struct PoolThreadExitGuard {
    pool: Arc<ScannerWorkerPool>,
}

impl Drop for PoolThreadExitGuard {
    fn drop(&mut self) {
        let mut st = self.pool.state.lock();
        st.live_threads = st.live_threads.saturating_sub(1);
        if st.live_threads == 0 {
            // Settle any stranded jobs if the last worker thread unexpectedly died.
            while let Some(job) = st.queue.pop_front() {
                job.session.mark_failed();
                job.completion.signal_one();
            }
        }
    }
}

impl ScannerWorkerPool {
    fn global() -> &'static Arc<Self> {
        static POOL: OnceLock<Arc<ScannerWorkerPool>> = OnceLock::new();
        POOL.get_or_init(|| Self::with_spawner(K_MAX_POOL_THREADS, default_thread_spawner()))
    }

    fn with_spawner(max_threads: usize, spawner: ThreadSpawnFn) -> Arc<Self> {
        Arc::new(Self {
            max_threads: max_threads.max(1),
            state: Mutex::new(PoolState {
                queue: VecDeque::new(),
                live_threads: 0,
                spawning_threads: 0,
                idle_threads: 0,
                shutdown: false,
            }),
            cv: Condvar::new(),
            spawner,
            handles: Mutex::new(Vec::new()),
        })
    }

    #[cfg(test)]
    fn live_thread_count(&self) -> usize {
        self.state.lock().live_threads
    }

    #[cfg(test)]
    fn shutdown_and_join(&self) {
        {
            let mut st = self.state.lock();
            st.shutdown = true;
            while let Some(job) = st.queue.pop_front() {
                job.session.mark_failed();
                job.completion.signal_one();
            }
            self.cv.notify_all();
        }
        let handles: Vec<JoinHandle<()>> = self.handles.lock().drain(..).collect();
        for h in handles {
            let _ = h.join();
        }
    }

    /// Dispatches `jobs` to live workers in the pool, spawning up to capacity if needed.
    ///
    /// Repairs capacity reservations on spawn failure. If zero live workers exist after
    /// attempting to spawn, returns `jobs` unadmitted so the caller can execute serially
    /// without waiting on absent workers.
    fn dispatch(self: &Arc<Self>, jobs: Vec<PoolJob>) -> Vec<PoolJob> {
        if jobs.is_empty() {
            return Vec::new();
        }
        let needed = jobs.len();
        let to_spawn = {
            let mut st = self.state.lock();
            if st.shutdown {
                return jobs;
            }
            let reserved = st.live_threads + st.spawning_threads;
            let available_slots = self.max_threads.saturating_sub(reserved);
            let deficit = needed.saturating_sub(st.idle_threads);
            let count = deficit.min(available_slots);
            st.spawning_threads += count;
            count
        };

        let mut spawned_handles = Vec::with_capacity(to_spawn);
        for _ in 0..to_spawn {
            let pool_ref = Arc::clone(self);
            if let Ok(handle) =
                (self.spawner)("ff-storage-scan", Box::new(move || pool_ref.worker_main()))
            {
                spawned_handles.push(handle);
            }
        }
        let spawned_ok = spawned_handles.len();
        if !spawned_handles.is_empty() {
            self.handles.lock().extend(spawned_handles);
        }

        let mut st = self.state.lock();
        st.spawning_threads = st.spawning_threads.saturating_sub(to_spawn);
        st.live_threads += spawned_ok;
        if st.shutdown || st.live_threads == 0 {
            return jobs;
        }
        st.queue.extend(jobs);
        self.cv.notify_all();
        Vec::new()
    }

    fn worker_main(self: Arc<Self>) {
        let _exit_guard = PoolThreadExitGuard {
            pool: Arc::clone(&self),
        };
        let _err_guard =
            ThreadErrorModeGuard::new(K_SEM_FAILCRITICALERRORS | K_SEM_NOOPENFILEERRORBOX);
        let mut aligned_buf = vec![0u64; K_ENUM_BUFFER_U64_LEN];

        loop {
            let job = {
                let mut st = self.state.lock();
                st.idle_threads += 1;
                while st.queue.is_empty() && !st.shutdown {
                    self.cv.wait(&mut st);
                }
                st.idle_threads -= 1;
                if st.shutdown && st.queue.is_empty() {
                    return;
                }
                let Some(job) = st.queue.pop_front() else {
                    continue;
                };
                job
            };

            let mut settlement = JobSettlementGuard {
                session: Arc::clone(&job.session),
                completion: Arc::clone(&job.completion),
                completed_ok: false,
            };
            let run_res = std::panic::catch_unwind(AssertUnwindSafe(|| {
                worker_loop(
                    job.session,
                    job.worker_idx,
                    job.local_worker,
                    job.stealers,
                    &mut aligned_buf,
                );
            }));
            if run_res.is_ok() {
                settlement.completed_ok = true;
            }
            // `settlement` drops here: marks session failed on panic and signals completion once.
        }
    }
}

thread_local! {
    static CALLER_ENUM_BUF: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

struct CoordState {
    done: bool,
}

#[cfg(test)]
type ScanDirFaultHook = Arc<dyn Fn(&str) + Send + Sync>;

#[cfg(test)]
type FinalRollupHook = Arc<dyn Fn() + Send + Sync>;

struct Session {
    root_path: String,
    options: ScanOptions,
    category_ruleset: Option<Arc<StorageCategoryRuleset>>,
    callback: Option<ScanEventCallback>,
    cancelled: AtomicBool,
    failed: AtomicBool,
    scanning: AtomicBool,
    files_scanned: AtomicU64,
    folders_scanned: AtomicU64,
    bytes_scanned: AtomicU64,
    total_name_u16: AtomicU64,
    published_dir_revision: AtomicU64,
    intermediate_builds: AtomicU64,
    intermediate_build_us: AtomicU64,
    skipped_unchanged_intervals: AtomicU64,
    outstanding_tasks: AtomicI64,
    work_generation: AtomicU64,
    idle_waiters: AtomicU32,
    root_volume_queried: AtomicBool,
    root_volume_id: AtomicU64,
    /// `0` = unknown, `1` = volume does not support hard links, `2` = supports hard links.
    root_supports_hard_links: AtomicU8,
    /// Highest supported `GetFileInformationByHandleEx` directory enumeration class.
    dir_info_mode: AtomicU8,
    coord_mutex: Mutex<CoordState>,
    work_cv: Condvar,
    progress_cv: Condvar,
    pool: DirPool,
    start_time: Instant,
    #[cfg(test)]
    dir_fault_hook: Option<ScanDirFaultHook>,
    #[cfg(test)]
    final_rollup_hook: Option<FinalRollupHook>,
}

impl Session {
    fn wake_all(&self) {
        self.work_cv.notify_all();
        self.progress_cv.notify_all();
    }

    fn mark_done(&self) {
        let mut cs = self.coord_mutex.lock();
        cs.done = true;
        self.wake_all();
    }

    fn mark_failed(&self) {
        self.failed.store(true, Ordering::Release);
        self.cancelled.store(true, Ordering::Release);
        self.mark_done();
    }

    fn build_tree_snapshot(&self, is_final: bool) -> Option<Arc<StorageTree>> {
        let root_dir = self.pool.get_dir(0)?;
        let root_data = root_dir.data.get()?;

        let mut tree = StorageTree::new();
        tree.root_path = self.root_path.clone();

        let est_nodes = (self.files_scanned.load(Ordering::Relaxed)
            + self.folders_scanned.load(Ordering::Relaxed)
            + 1) as usize;
        let est_names = (self.total_name_u16.load(Ordering::Relaxed) + 32) as usize;
        tree.nodes.reserve(est_nodes);
        tree.name_pool.reserve(est_names);

        let root_name = root_display_name(&self.root_path);
        let (r_off, r_len) = tree.append_name(&root_name);
        let mut root_flags = K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN;
        if root_data.partial {
            root_flags |= K_STORAGE_FLAG_PARTIAL;
        }
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            name_offset: r_off,
            name_len: r_len,
            category_index: K_STORAGE_CATEGORY_OTHER,
            flags: root_flags,
            ..Default::default()
        });

        let est_dirs = (self.folders_scanned.load(Ordering::Relaxed) as usize).saturating_add(1);
        let mut bfs: Vec<(u32, u32)> = Vec::with_capacity(est_dirs);
        bfs.push((0, 0));
        let mut bfs_cursor = 0usize;

        while bfs_cursor < bfs.len() {
            let (node_idx, dir_id) = bfs[bfs_cursor];
            bfs_cursor += 1;
            if self.cancelled.load(Ordering::Relaxed) || self.failed.load(Ordering::Relaxed) {
                return None;
            }
            if !is_final && self.outstanding_tasks.load(Ordering::Relaxed) == 0 {
                return None;
            }
            let Some(dir) = self.pool.get_dir(dir_id) else {
                continue;
            };
            let Some(dir_data) = dir.data.get() else {
                tree.nodes[node_idx as usize].flags |= K_STORAGE_FLAG_PARTIAL;
                tree.is_partial = true;
                continue;
            };
            if dir_data.partial {
                tree.nodes[node_idx as usize].flags |= K_STORAGE_FLAG_PARTIAL;
                tree.is_partial = true;
            }

            if dir_data.entries.is_empty() {
                continue;
            }

            let names = dir_data.name_pool.as_slice();
            let first_child_idx = tree.nodes.len() as u32;
            let mut added = 0u32;

            for entry in &dir_data.entries {
                if (added & 255) == 0 {
                    if self.cancelled.load(Ordering::Relaxed) || self.failed.load(Ordering::Relaxed)
                    {
                        return None;
                    }
                    if !is_final && self.outstanding_tasks.load(Ordering::Relaxed) == 0 {
                        return None;
                    }
                }
                let start = entry.name_offset as usize;
                let end = start
                    .saturating_add(entry.name_len as usize)
                    .min(names.len());
                let entry_name_u16 = &names[start..end];
                let (n_off, n_len) = tree.append_name_u16(entry_name_u16);

                let is_dir = (entry.flags & K_STORAGE_FLAG_DIR) != 0;
                let (ext_id, cat_idx) = if is_dir {
                    (0u16, K_STORAGE_CATEGORY_OTHER)
                } else {
                    tree.intern_extension_for_name_u16(entry_name_u16)
                };

                let child_node_idx = tree.nodes.len() as u32;
                let est_alloc = if (entry.flags & K_STORAGE_FLAG_ALLOCATED_KNOWN) != 0 {
                    entry.allocated_bytes
                } else {
                    entry.logical_bytes
                };
                tree.nodes.push(StorageNode {
                    parent_idx: node_idx,
                    first_child_idx: 0,
                    child_count: 0,
                    name_offset: n_off,
                    name_len: n_len,
                    ext_id,
                    category_index: cat_idx,
                    flags: entry.flags,
                    logical_bytes: entry.logical_bytes,
                    allocated_bytes: if (entry.flags & K_STORAGE_FLAG_ALLOCATED_KNOWN) != 0 {
                        entry.allocated_bytes
                    } else {
                        0
                    },
                    estimated_allocated_bytes: est_alloc,
                    file_count: 0,
                    folder_count: 0,
                    modified_time: entry.modified_time,
                });
                added += 1;

                if !is_dir {
                    let id = StorageFileIdentity {
                        volume_id: dir_data.volume_id,
                        file_id_low: entry.file_id_low,
                        file_id_high: entry.file_id_high,
                    };
                    if id.is_valid() {
                        tree.register_file_identity(child_node_idx, id);
                    } else if (entry.flags & K_STORAGE_FLAG_IDENTITY_UNCERTAIN) != 0 {
                        tree.identity_uncertain = true;
                    }
                } else if entry.child_dir_id != u32::MAX {
                    bfs.push((child_node_idx, entry.child_dir_id));
                }
            }

            tree.nodes[node_idx as usize].first_child_idx = first_child_idx;
            tree.nodes[node_idx as usize].child_count = added;
        }

        if self.pool.any_partial.load(Ordering::Relaxed) {
            tree.is_partial = true;
        }
        #[cfg(test)]
        if is_final && let Some(ref hook) = self.final_rollup_hook {
            hook();
        }
        if self.cancelled.load(Ordering::Acquire) || self.failed.load(Ordering::Acquire) {
            return None;
        }
        tree.scan_elapsed_ms = self.start_time.elapsed().as_millis() as u64;
        if !is_final {
            tree.scan_complete = false;
            tree.is_partial = true;
            tree.coverage_status = ScanCoverageStatus::InProgress;
        } else {
            tree.scan_complete = true;
        }
        if !tree.finalize_rollups_with_ruleset_cancellable(
            self.options.use_allocated_for_order,
            current_filetime(),
            self.category_ruleset.as_deref(),
            || self.cancelled.load(Ordering::Relaxed) || self.failed.load(Ordering::Relaxed),
        ) {
            return None;
        }
        if self.cancelled.load(Ordering::Acquire) || self.failed.load(Ordering::Acquire) {
            return None;
        }

        Some(Arc::new(tree))
    }
}

fn current_filetime() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    // 11644473600 seconds between 1601-01-01 and 1970-01-01.
    (dur.as_secs() + 11_644_473_600)
        .saturating_mul(10_000_000)
        .saturating_add(u64::from(dur.subsec_nanos()) / 100)
}

fn normalize_scan_root(raw_path: &str) -> String {
    let mut path = strip_extended_length_prefix(raw_path);
    while path.ends_with([' ', '\t']) {
        path.pop();
    }
    if path.is_empty() {
        return String::new();
    }
    path = path.replace('/', "\\");

    let bytes = path.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        path.push('\\');
        return path;
    }
    if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        return path;
    }
    while path.len() > 3 && path.ends_with('\\') {
        path.pop();
    }
    path
}

fn root_display_name(normalized_root: &str) -> String {
    let bytes = normalized_root.as_bytes();
    if bytes.len() <= 3 && bytes.len() >= 2 && bytes[1] == b':' {
        return normalized_root.to_owned();
    }
    match normalized_root.rfind('\\') {
        Some(pos) if pos + 1 < normalized_root.len() => normalized_root[pos + 1..].to_owned(),
        _ => normalized_root.to_owned(),
    }
}

#[inline]
fn is_dot_or_dotdot_u16(units: &[u16]) -> bool {
    (units.len() == 1 && units[0] == u16::from(b'.'))
        || (units.len() == 2 && units[0] == u16::from(b'.') && units[1] == u16::from(b'.'))
}

fn join_child_path_u16(parent_ext_w: &[u16], child_name_w: &[u16]) -> Vec<u16> {
    let needs_sep = parent_ext_w.last() != Some(&u16::from(b'\\'));
    let mut out =
        Vec::with_capacity(parent_ext_w.len() + usize::from(needs_sep) + child_name_w.len() + 1);
    out.extend_from_slice(parent_ext_w);
    if needs_sep {
        out.push(u16::from(b'\\'));
    }
    out.extend_from_slice(child_name_w);
    out
}

fn should_fallback_to_find_first(err: u32) -> bool {
    err == ERROR_INVALID_PARAMETER.0
        || err == ERROR_INVALID_FUNCTION.0
        || err == ERROR_NOT_SUPPORTED.0
        || err == ERROR_CALL_NOT_IMPLEMENTED.0
        || err == ERROR_BAD_NET_RESP.0
        || err == ERROR_INVALID_LEVEL.0
}

fn compute_entry_flags(
    attrs: u32,
    is_dir: bool,
    allocated_known: bool,
    identity_uncertain: bool,
) -> u8 {
    let mut flags = 0u8;
    if is_dir {
        flags |= K_STORAGE_FLAG_DIR;
    }
    if (attrs & K_ATTR_CLOUD_PLACEHOLDER_MASK) != 0 {
        flags |= K_STORAGE_FLAG_CLOUD_PLACEHOLDER;
    }
    if allocated_known {
        flags |= K_STORAGE_FLAG_ALLOCATED_KNOWN;
    }
    if (attrs & K_ATTR_SPARSE_OR_COMPRESSED_MASK) != 0 {
        flags |= K_STORAGE_FLAG_SPARSE_OR_COMPRESSED;
    }
    if !is_dir && identity_uncertain {
        flags |= K_STORAGE_FLAG_IDENTITY_UNCERTAIN;
    }
    flags
}

/// Classifies `FindNextFileW` termination error: only `ERROR_NO_MORE_FILES` is a clean end.
#[inline]
const fn is_clean_find_next_end(err: u32) -> bool {
    err == ERROR_NO_MORE_FILES.0
}

/// Queries volume serial number and hard-link capability once per scan from the first
/// opened directory handle (zero per-file syscalls).
fn ensure_volume_identity(session: &Session, h_dir: HANDLE) -> (u64, bool) {
    if session.root_volume_queried.load(Ordering::Acquire) {
        return (
            session.root_volume_id.load(Ordering::Relaxed),
            session.root_supports_hard_links.load(Ordering::Relaxed) != 1,
        );
    }

    let mut vol_id = 0u64;
    let mut file_id_info = FILE_ID_INFO::default();
    // SAFETY: `h_dir` is a valid open directory handle and `file_id_info` matches `FileIdInfo`.
    if unsafe {
        GetFileInformationByHandleEx(
            h_dir,
            FileIdInfo,
            (&raw mut file_id_info).cast::<c_void>(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .is_ok()
    {
        vol_id = file_id_info.VolumeSerialNumber;
    } else {
        let mut bhfi = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `h_dir` is a valid open directory handle and `bhfi` is valid stack storage.
        if unsafe { GetFileInformationByHandle(h_dir, &raw mut bhfi) }.is_ok() {
            vol_id = u64::from(bhfi.dwVolumeSerialNumber);
        }
    }

    let mut fs_flags = 0u32;
    // SAFETY: Querying volume capability flags on an already-open directory handle.
    let hl_support = if unsafe {
        GetVolumeInformationByHandleW(h_dir, None, None, None, Some(&raw mut fs_flags), None)
    }
    .is_ok()
    {
        if (fs_flags & K_FILE_SUPPORTS_HARD_LINKS) != 0 {
            2u8
        } else {
            1u8
        }
    } else {
        0u8
    };

    session.root_volume_id.store(vol_id, Ordering::Relaxed);
    session
        .root_supports_hard_links
        .store(hl_support, Ordering::Relaxed);
    session.root_volume_queried.store(true, Ordering::Release);
    (vol_id, hl_support != 1)
}

/// Junctions and symbolic links to folders are not scanned: their contents are somewhere else.
/// Folders of a cloud sync engine are reparse points too, but their contents are right there.
fn is_link_to_folder(attrs: u32, reparse_tag: u32) -> bool {
    const FOLDER_REPARSE_POINT: u32 = FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0;
    attrs & FOLDER_REPARSE_POINT == FOLDER_REPARSE_POINT
        && !ff_ui_core::preview_model::is_cloud_folder_tag(reparse_tag)
}

#[derive(Debug, Clone)]
struct FallbackRawEntry {
    name_w: Vec<u16>,
    attrs: u32,
    /// Only meaningful for a reparse point.
    reparse_tag: u32,
    logical_bytes: u64,
    modified_time: u64,
}

fn process_fallback_stream<F>(
    cancelled: &AtomicBool,
    local_names: &mut Vec<u16>,
    local_entries: &mut Vec<ScannedEntry>,
    out_partial: &mut bool,
    mut next_entry: F,
) where
    F: FnMut() -> Result<Option<FallbackRawEntry>, u32>,
{
    loop {
        if cancelled.load(Ordering::Relaxed) {
            *out_partial = true;
            break;
        }
        match next_entry() {
            Ok(Some(raw)) => {
                if raw.name_w.is_empty() || is_dot_or_dotdot_u16(&raw.name_w) {
                    continue;
                }
                let is_dir = (raw.attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                if is_link_to_folder(raw.attrs, raw.reparse_tag) {
                    continue;
                }
                if local_entries.is_empty() {
                    local_entries.reserve(16);
                    local_names.reserve(256);
                }
                let name_offset = local_names.len() as u32;
                let copy_len = raw.name_w.len().min(usize::from(u16::MAX));
                local_names.extend_from_slice(&raw.name_w[..copy_len]);
                let name_len = copy_len as u16;
                local_entries.push(ScannedEntry {
                    name_offset,
                    name_len,
                    flags: compute_entry_flags(raw.attrs, is_dir, false, !is_dir),
                    logical_bytes: if is_dir { 0 } else { raw.logical_bytes },
                    allocated_bytes: 0,
                    modified_time: raw.modified_time,
                    file_id_low: 0,
                    file_id_high: 0,
                    child_dir_id: u32::MAX,
                });
            }
            Ok(None) => break,
            Err(err) => {
                if !is_clean_find_next_end(err) {
                    *out_partial = true;
                }
                break;
            }
        }
    }
}

fn scan_directory_fallback(
    dir_ext_w: &[u16],
    cancelled: &AtomicBool,
    local_names: &mut Vec<u16>,
    local_entries: &mut Vec<ScannedEntry>,
    out_partial: &mut bool,
) {
    let needs_sep = dir_ext_w.last() != Some(&u16::from(b'\\'));
    let mut pattern_w = Vec::with_capacity(dir_ext_w.len() + usize::from(needs_sep) + 2);
    pattern_w.extend_from_slice(dir_ext_w);
    if needs_sep {
        pattern_w.push(u16::from(b'\\'));
    }
    pattern_w.push(u16::from(b'*'));
    pattern_w.push(0);
    let mut ffd = WIN32_FIND_DATAW::default();

    // SAFETY: `pattern_w` is NUL-terminated UTF-16 and `ffd` is valid stack storage.
    let find_res = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern_w.as_ptr()),
            FindExInfoBasic,
            (&raw mut ffd).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let handle = match find_res {
        Ok(h) if h != INVALID_HANDLE_VALUE => h,
        _ => {
            // SAFETY: Capturing immediate Win32 error.
            let err = unsafe { GetLastError().0 };
            if err != ERROR_FILE_NOT_FOUND.0 && err != ERROR_NO_MORE_FILES.0 {
                *out_partial = true;
            }
            return;
        }
    };

    let mut have_current = true;
    process_fallback_stream(cancelled, local_names, local_entries, out_partial, || {
        if !have_current {
            // SAFETY: Advancing `FindNextFileW` with valid handle and stack buffer.
            if unsafe { FindNextFileW(handle, &raw mut ffd).is_err() } {
                // SAFETY: Capturing immediate Win32 error to distinguish `ERROR_NO_MORE_FILES`
                // from a real mid-enumeration I/O or permission error (A4).
                let err = unsafe { GetLastError().0 };
                return if is_clean_find_next_end(err) {
                    Ok(None)
                } else {
                    Err(err)
                };
            }
        }
        have_current = false;
        let nul_pos = ffd
            .cFileName
            .iter()
            .position(|&u| u == 0)
            .unwrap_or(ffd.cFileName.len());
        let mod_time = (u64::from(ffd.ftLastWriteTime.dwHighDateTime) << 32)
            | u64::from(ffd.ftLastWriteTime.dwLowDateTime);
        let logical = (u64::from(ffd.nFileSizeHigh) << 32) | u64::from(ffd.nFileSizeLow);
        Ok(Some(FallbackRawEntry {
            name_w: ffd.cFileName[..nul_pos].to_vec(),
            attrs: ffd.dwFileAttributes,
            reparse_tag: ffd.dwReserved0,
            logical_bytes: logical,
            modified_time: mod_time,
        }))
    });

    // SAFETY: Closing `FindFirstFileExW` handle.
    unsafe {
        let _ = FindClose(handle);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_scanned_dir_entry(
    name_slice: &[u16],
    attrs: u32,
    reparse_tag: u32,
    logical: u64,
    allocated: u64,
    modified_time: u64,
    volume_id: u64,
    file_id_low: u64,
    file_id_high: u64,
    may_have_hard_links: bool,
    local_names: &mut Vec<u16>,
    local_entries: &mut Vec<ScannedEntry>,
) {
    if name_slice.is_empty() || is_dot_or_dotdot_u16(name_slice) {
        return;
    }
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
    if is_link_to_folder(attrs, reparse_tag) {
        return;
    }
    if local_entries.is_empty() {
        local_entries.reserve(16);
        local_names.reserve(256);
    }
    let name_offset = local_names.len() as u32;
    let copy_len = name_slice.len().min(usize::from(u16::MAX));
    local_names.extend_from_slice(&name_slice[..copy_len]);
    let name_len = copy_len as u16;

    let id = StorageFileIdentity {
        volume_id,
        file_id_low,
        file_id_high,
    };
    let identity_uncertain = !is_dir && may_have_hard_links && !id.is_valid();
    local_entries.push(ScannedEntry {
        name_offset,
        name_len,
        flags: compute_entry_flags(attrs, is_dir, true, identity_uncertain),
        logical_bytes: if is_dir { 0 } else { logical },
        allocated_bytes: if is_dir { 0 } else { allocated },
        modified_time,
        file_id_low: if is_dir { 0 } else { file_id_low },
        file_id_high: if is_dir { 0 } else { file_id_high },
        child_dir_id: u32::MAX,
    });
}

fn scan_single_directory(
    session: &Session,
    local_worker: &Worker<WorkItem>,
    mut item: WorkItem,
    aligned_buf: &mut [u64],
) {
    let mut local_names: Vec<u16> = Vec::new();
    let mut local_entries: Vec<ScannedEntry> = Vec::new();
    let mut dir_partial = false;
    let mut dir_volume_id = 0u64;

    let initial_mode = session.dir_info_mode.load(Ordering::Relaxed);
    if initial_mode == K_DIR_INFO_MODE_FALLBACK {
        scan_directory_fallback(
            &item.ext_path_w,
            &session.cancelled,
            &mut local_names,
            &mut local_entries,
            &mut dir_partial,
        );
        if dir_partial {
            session.pool.any_partial.store(true, Ordering::Relaxed);
        }
        publish_directory(
            session,
            local_worker,
            &item,
            local_names,
            local_entries,
            dir_volume_id,
            dir_partial,
        );
        return;
    }

    item.ext_path_w.push(0);
    // SAFETY: Opening directory handle with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL`
    // so cloud files are never hydrated during storage scans.
    let dir_handle = unsafe {
        CreateFileW(
            PCWSTR(item.ext_path_w.as_ptr()),
            FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
    }
    .ok()
    .and_then(OwnedHandle::from_raw);
    item.ext_path_w.pop();

    let Some(h_dir) = dir_handle else {
        // SAFETY: Capturing Win32 error immediately after failed `CreateFileW`.
        let err = unsafe { GetLastError().0 };
        if should_fallback_to_find_first(err) {
            scan_directory_fallback(
                &item.ext_path_w,
                &session.cancelled,
                &mut local_names,
                &mut local_entries,
                &mut dir_partial,
            );
        } else {
            dir_partial = true;
        }
        if dir_partial {
            session.pool.any_partial.store(true, Ordering::Relaxed);
        }
        publish_directory(
            session,
            local_worker,
            &item,
            local_names,
            local_entries,
            dir_volume_id,
            dir_partial,
        );
        return;
    };

    let (vol_id, may_have_hard_links) = ensure_volume_identity(session, h_dir.as_raw());
    dir_volume_id = vol_id;

    let mut mode = session.dir_info_mode.load(Ordering::Relaxed);
    let mut pages_read = 0u64;
    loop {
        if session.cancelled.load(Ordering::Relaxed) {
            dir_partial = true;
            break;
        }
        let info_class = match mode {
            K_DIR_INFO_MODE_ID_EXTD => FileIdExtdDirectoryInfo,
            K_DIR_INFO_MODE_ID_BOTH => FileIdBothDirectoryInfo,
            _ => FileFullDirectoryInfo,
        };
        // SAFETY: `aligned_buf` is 8-byte aligned (`u64`) and `K_ENUM_BUFFER_BYTES` (64 KiB) wide.
        let res = unsafe {
            GetFileInformationByHandleEx(
                h_dir.as_raw(),
                info_class,
                aligned_buf.as_mut_ptr().cast::<c_void>(),
                K_ENUM_BUFFER_BYTES,
            )
        };
        if let Err(err_obj) = res {
            let err = (err_obj.code().0 as u32) & 0xFFFF;
            if err == ERROR_NO_MORE_FILES.0 {
                break;
            }
            if err == ERROR_FILE_NOT_FOUND.0 && pages_read == 0 {
                break;
            }
            if pages_read == 0 && local_entries.is_empty() && should_fallback_to_find_first(err) {
                if mode < K_DIR_INFO_MODE_FULL {
                    mode += 1;
                    session.dir_info_mode.fetch_max(mode, Ordering::Relaxed);
                    continue;
                }
                drop(h_dir);
                scan_directory_fallback(
                    &item.ext_path_w,
                    &session.cancelled,
                    &mut local_names,
                    &mut local_entries,
                    &mut dir_partial,
                );
                break;
            }
            dir_partial = true;
            break;
        }

        pages_read += 1;
        let base_ptr = aligned_buf.as_ptr().cast::<u8>();
        let mut offset = 0usize;
        let max_bytes = K_ENUM_BUFFER_BYTES as usize;
        let mut parsed_in_chunk = 0u32;

        match mode {
            K_DIR_INFO_MODE_ID_EXTD => {
                let name_field_off = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
                loop {
                    if (parsed_in_chunk & 63) == 0 && session.cancelled.load(Ordering::Relaxed) {
                        dir_partial = true;
                        break;
                    }
                    parsed_in_chunk = parsed_in_chunk.wrapping_add(1);
                    if offset + std::mem::size_of::<FILE_ID_EXTD_DIR_INFO>() > max_bytes {
                        break;
                    }
                    // SAFETY: `offset` is bounded within `aligned_buf` and structs are 8-byte aligned by OS.
                    let info = unsafe { &*(base_ptr.add(offset).cast::<FILE_ID_EXTD_DIR_INFO>()) };
                    let name_bytes = info.FileNameLength as usize;
                    let char_count = name_bytes / 2;
                    let name_slice = if char_count > 0
                        && offset + name_field_off + name_bytes <= max_bytes
                    {
                        // SAFETY: `FileName` flexible array holds `char_count` UTF-16 code units within buffer.
                        unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), char_count) }
                    } else {
                        &[]
                    };
                    let id_bytes = info.FileId.Identifier;
                    let file_id_low = u64::from_le_bytes([
                        id_bytes[0],
                        id_bytes[1],
                        id_bytes[2],
                        id_bytes[3],
                        id_bytes[4],
                        id_bytes[5],
                        id_bytes[6],
                        id_bytes[7],
                    ]);
                    let file_id_high = u64::from_le_bytes([
                        id_bytes[8],
                        id_bytes[9],
                        id_bytes[10],
                        id_bytes[11],
                        id_bytes[12],
                        id_bytes[13],
                        id_bytes[14],
                        id_bytes[15],
                    ]);
                    push_scanned_dir_entry(
                        name_slice,
                        info.FileAttributes,
                        info.ReparsePointTag,
                        info.EndOfFile.max(0) as u64,
                        info.AllocationSize.max(0) as u64,
                        info.LastWriteTime as u64,
                        vol_id,
                        file_id_low,
                        file_id_high,
                        may_have_hard_links,
                        &mut local_names,
                        &mut local_entries,
                    );
                    if info.NextEntryOffset == 0 {
                        break;
                    }
                    offset += info.NextEntryOffset as usize;
                }
            }
            K_DIR_INFO_MODE_ID_BOTH => {
                let name_field_off = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
                loop {
                    if (parsed_in_chunk & 63) == 0 && session.cancelled.load(Ordering::Relaxed) {
                        dir_partial = true;
                        break;
                    }
                    parsed_in_chunk = parsed_in_chunk.wrapping_add(1);
                    if offset + std::mem::size_of::<FILE_ID_BOTH_DIR_INFO>() > max_bytes {
                        break;
                    }
                    // SAFETY: `offset` is bounded within `aligned_buf` and structs are 8-byte aligned by OS.
                    let info = unsafe { &*(base_ptr.add(offset).cast::<FILE_ID_BOTH_DIR_INFO>()) };
                    let name_bytes = info.FileNameLength as usize;
                    let char_count = name_bytes / 2;
                    let name_slice = if char_count > 0
                        && offset + name_field_off + name_bytes <= max_bytes
                    {
                        // SAFETY: `FileName` flexible array holds `char_count` UTF-16 code units within buffer.
                        unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), char_count) }
                    } else {
                        &[]
                    };
                    let raw_id = info.FileId as u64;
                    let valid_64 = raw_id != 0 && raw_id != u64::MAX && raw_id != i64::MAX as u64;
                    push_scanned_dir_entry(
                        name_slice,
                        info.FileAttributes,
                        info.EaSize, // Holds the tag of a reparse point.
                        info.EndOfFile.max(0) as u64,
                        info.AllocationSize.max(0) as u64,
                        info.LastWriteTime as u64,
                        vol_id,
                        if valid_64 { raw_id } else { 0 },
                        0,
                        may_have_hard_links,
                        &mut local_names,
                        &mut local_entries,
                    );
                    if info.NextEntryOffset == 0 {
                        break;
                    }
                    offset += info.NextEntryOffset as usize;
                }
            }
            _ => {
                let name_field_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
                loop {
                    if (parsed_in_chunk & 63) == 0 && session.cancelled.load(Ordering::Relaxed) {
                        dir_partial = true;
                        break;
                    }
                    parsed_in_chunk = parsed_in_chunk.wrapping_add(1);
                    if offset + std::mem::size_of::<FILE_FULL_DIR_INFO>() > max_bytes {
                        break;
                    }
                    // SAFETY: `offset` is bounded within `aligned_buf` and structs are 8-byte aligned by OS.
                    let info = unsafe { &*(base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>()) };
                    let name_bytes = info.FileNameLength as usize;
                    let char_count = name_bytes / 2;
                    let name_slice = if char_count > 0
                        && offset + name_field_off + name_bytes <= max_bytes
                    {
                        // SAFETY: `FileName` flexible array holds `char_count` UTF-16 code units within buffer.
                        unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), char_count) }
                    } else {
                        &[]
                    };
                    push_scanned_dir_entry(
                        name_slice,
                        info.FileAttributes,
                        info.EaSize, // Holds the tag of a reparse point.
                        info.EndOfFile.max(0) as u64,
                        info.AllocationSize.max(0) as u64,
                        info.LastWriteTime as u64,
                        0,
                        0,
                        0,
                        may_have_hard_links,
                        &mut local_names,
                        &mut local_entries,
                    );
                    if info.NextEntryOffset == 0 {
                        break;
                    }
                    offset += info.NextEntryOffset as usize;
                }
            }
        }
    }

    if dir_partial {
        session.pool.any_partial.store(true, Ordering::Relaxed);
    }
    publish_directory(
        session,
        local_worker,
        &item,
        local_names,
        local_entries,
        dir_volume_id,
        dir_partial,
    );
}

fn publish_directory(
    session: &Session,
    local_worker: &Worker<WorkItem>,
    item: &WorkItem,
    local_names: Vec<u16>,
    mut local_entries: Vec<ScannedEntry>,
    volume_id: u64,
    dir_partial: bool,
) {
    let mut file_count = 0u64;
    let mut folder_count = 0u32;
    let mut byte_sum = 0u64;

    for entry in &local_entries {
        if (entry.flags & K_STORAGE_FLAG_DIR) != 0 {
            folder_count += 1;
        } else {
            file_count += 1;
            byte_sum = byte_sum.saturating_add(entry.logical_bytes);
        }
    }

    let mut child_work = Vec::new();
    if folder_count > 0
        && !session.cancelled.load(Ordering::Relaxed)
        && let Some(first_dir_id) = session.pool.allocate_range(folder_count)
    {
        child_work.reserve(folder_count as usize);
        let mut next_child_id = first_dir_id;
        for (idx, entry) in local_entries.iter_mut().enumerate() {
            if (idx & 255) == 0 && session.cancelled.load(Ordering::Relaxed) {
                break;
            }
            if (entry.flags & K_STORAGE_FLAG_DIR) != 0 {
                let start = entry.name_offset as usize;
                let end = start
                    .saturating_add(entry.name_len as usize)
                    .min(local_names.len());
                let child_id = next_child_id;
                next_child_id += 1;
                entry.child_dir_id = child_id;
                child_work.push(WorkItem {
                    dir_id: child_id,
                    ext_path_w: join_child_path_u16(&item.ext_path_w, &local_names[start..end]),
                });
            }
        }
    }

    let name_u16_len = local_names.len() as u64;
    if let Some(dir_slot) = session.pool.get_dir(item.dir_id)
        && dir_slot
            .data
            .set(ScannedDirData {
                name_pool: local_names,
                entries: local_entries,
                volume_id,
                partial: dir_partial,
            })
            .is_ok()
    {
        session
            .published_dir_revision
            .fetch_add(1, Ordering::Release);
    }

    if file_count > 0 {
        session
            .files_scanned
            .fetch_add(file_count, Ordering::Relaxed);
    }
    if folder_count > 0 {
        session
            .folders_scanned
            .fetch_add(u64::from(folder_count), Ordering::Relaxed);
    }
    if byte_sum > 0 {
        session.bytes_scanned.fetch_add(byte_sum, Ordering::Relaxed);
    }
    if name_u16_len > 0 {
        session
            .total_name_u16
            .fetch_add(name_u16_len, Ordering::Relaxed);
    }

    if !child_work.is_empty() {
        // Increment outstanding_tasks BEFORE decrementing parent to eliminate termination race.
        session
            .outstanding_tasks
            .fetch_add(child_work.len() as i64, Ordering::AcqRel);
        for w in child_work {
            local_worker.push(w);
        }
        session.work_generation.fetch_add(1, Ordering::SeqCst);
        if session.idle_waiters.load(Ordering::SeqCst) > 0 {
            let _cs = session.coord_mutex.lock();
            session.work_cv.notify_all();
        }
    }
}

fn try_steal_work(worker_idx: usize, stealers: &[Stealer<WorkItem>]) -> Option<WorkItem> {
    let count = stealers.len();
    for offset in 1..count {
        let victim = &stealers[(worker_idx + offset) % count];
        loop {
            match victim.steal() {
                Steal::Success(item) => return Some(item),
                Steal::Empty => break,
                Steal::Retry => continue,
            }
        }
    }
    None
}

fn worker_loop(
    session: Arc<Session>,
    worker_idx: usize,
    local_worker: Worker<WorkItem>,
    stealers: Arc<[Stealer<WorkItem>]>,
    aligned_buf: &mut [u64],
) {
    loop {
        if session.cancelled.load(Ordering::Relaxed) || session.failed.load(Ordering::Relaxed) {
            break;
        }
        // Lock-free fast path: pop from local LIFO deque.
        if let Some(item) = local_worker.pop() {
            #[cfg(test)]
            if let Some(ref hook) = session.dir_fault_hook {
                let path = String::from_utf16_lossy(&item.ext_path_w);
                hook(&path);
            }
            scan_single_directory(&session, &local_worker, item, aligned_buf);
            if session.outstanding_tasks.fetch_sub(1, Ordering::AcqRel) == 1 {
                session.mark_done();
            }
            continue;
        }
        // Lock-free work-stealing path across immutable `Arc<[Stealer<_>]>`.
        let gen_before_steal = session.work_generation.load(Ordering::SeqCst);
        if let Some(item) = try_steal_work(worker_idx, &stealers) {
            #[cfg(test)]
            if let Some(ref hook) = session.dir_fault_hook {
                let path = String::from_utf16_lossy(&item.ext_path_w);
                hook(&path);
            }
            scan_single_directory(&session, &local_worker, item, aligned_buf);
            if session.outstanding_tasks.fetch_sub(1, Ordering::AcqRel) == 1 {
                session.mark_done();
            }
            continue;
        }

        let mut cs = session.coord_mutex.lock();
        if cs.done
            || session.cancelled.load(Ordering::Relaxed)
            || session.failed.load(Ordering::Relaxed)
        {
            break;
        }
        if session.outstanding_tasks.load(Ordering::Acquire) <= 0 {
            cs.done = true;
            session.wake_all();
            break;
        }
        session.idle_waiters.fetch_add(1, Ordering::SeqCst);
        if session.work_generation.load(Ordering::SeqCst) == gen_before_steal
            && !cs.done
            && !session.cancelled.load(Ordering::Relaxed)
            && !session.failed.load(Ordering::Relaxed)
            && session.outstanding_tasks.load(Ordering::Acquire) > 0
        {
            session.work_cv.wait(&mut cs);
        }
        session.idle_waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

fn resolve_worker_count(options: ScanOptions) -> usize {
    let hw = thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4);
    let count = if options.worker_threads > 0 {
        options.worker_threads.clamp(1, K_MAX_POOL_THREADS as u32)
    } else {
        hw.clamp(4, 8)
    };
    count as usize
}

struct SessionSetup {
    session: Arc<Session>,
    workers: Vec<Worker<WorkItem>>,
    stealers: Arc<[Stealer<WorkItem>]>,
}

#[cfg(test)]
fn build_session_and_workers(
    normalized_root: String,
    callback: Option<ScanEventCallback>,
    options: ScanOptions,
    dir_fault_hook: Option<ScanDirFaultHook>,
    final_rollup_hook: Option<FinalRollupHook>,
) -> Option<SessionSetup> {
    build_session_and_workers_with_categories(
        normalized_root,
        callback,
        options,
        None,
        dir_fault_hook,
        final_rollup_hook,
    )
}

fn build_session_and_workers_with_categories(
    normalized_root: String,
    callback: Option<ScanEventCallback>,
    options: ScanOptions,
    category_ruleset: Option<Arc<StorageCategoryRuleset>>,
    #[cfg(test)] dir_fault_hook: Option<ScanDirFaultHook>,
    #[cfg(test)] final_rollup_hook: Option<FinalRollupHook>,
) -> Option<SessionSetup> {
    let worker_count = resolve_worker_count(options);
    let session = Arc::new(Session {
        root_path: normalized_root.clone(),
        options,
        category_ruleset,
        callback,
        cancelled: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        scanning: AtomicBool::new(true),
        files_scanned: AtomicU64::new(0),
        folders_scanned: AtomicU64::new(0),
        bytes_scanned: AtomicU64::new(0),
        total_name_u16: AtomicU64::new(0),
        published_dir_revision: AtomicU64::new(0),
        intermediate_builds: AtomicU64::new(0),
        intermediate_build_us: AtomicU64::new(0),
        skipped_unchanged_intervals: AtomicU64::new(0),
        outstanding_tasks: AtomicI64::new(1),
        work_generation: AtomicU64::new(0),
        idle_waiters: AtomicU32::new(0),
        root_volume_queried: AtomicBool::new(false),
        root_volume_id: AtomicU64::new(0),
        root_supports_hard_links: AtomicU8::new(0),
        dir_info_mode: AtomicU8::new(K_DIR_INFO_MODE_ID_EXTD),
        coord_mutex: Mutex::new(CoordState { done: false }),
        work_cv: Condvar::new(),
        progress_cv: Condvar::new(),
        pool: DirPool::new(),
        start_time: Instant::now(),
        #[cfg(test)]
        dir_fault_hook,
        #[cfg(test)]
        final_rollup_hook,
    });

    session.pool.allocate_range(1)?;

    let mut workers: Vec<Worker<WorkItem>> = Vec::with_capacity(worker_count);
    let mut stealers_vec: Vec<Stealer<WorkItem>> = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let w = Worker::new_lifo();
        stealers_vec.push(w.stealer());
        workers.push(w);
    }
    let root_ext = extended_length_path(&normalized_root);
    let mut root_ext_w: Vec<u16> = Vec::with_capacity(root_ext.len() + 1);
    root_ext_w.extend(root_ext.encode_utf16());
    workers[0].push(WorkItem {
        dir_id: 0,
        ext_path_w: root_ext_w,
    });
    let stealers: Arc<[Stealer<WorkItem>]> = Arc::from(stealers_vec.into_boxed_slice());
    Some(SessionSetup {
        session,
        workers,
        stealers,
    })
}

struct PendingReplacement {
    normalized_root: String,
    callback: Option<ScanEventCallback>,
    options: ScanOptions,
    category_ruleset: Option<Arc<StorageCategoryRuleset>>,
    #[cfg(test)]
    dir_fault_hook: Option<ScanDirFaultHook>,
    #[cfg(test)]
    final_rollup_hook: Option<FinalRollupHook>,
}

struct RetiredCoordinator {
    session: Arc<Session>,
    handle: JoinHandle<()>,
}

struct RuntimeState {
    active_session: Option<Arc<Session>>,
    active_coord: Option<JoinHandle<()>>,
    retiring: Vec<RetiredCoordinator>,
    /// Number of coordinators currently executing (active + retiring).
    in_flight_coordinators: usize,
    pending_replacement: Option<PendingReplacement>,
    shutdown: bool,
}

struct ScannerRuntime {
    state: Mutex<RuntimeState>,
    cv: Condvar,
    last_metrics: Mutex<LastScanMetrics>,
    worker_pool: Arc<ScannerWorkerPool>,
    coord_spawner: ThreadSpawnFn,
}

impl ScannerRuntime {
    fn new(worker_pool: Arc<ScannerWorkerPool>, coord_spawner: ThreadSpawnFn) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(RuntimeState {
                active_session: None,
                active_coord: None,
                retiring: Vec::new(),
                in_flight_coordinators: 0,
                pending_replacement: None,
                shutdown: false,
            }),
            cv: Condvar::new(),
            last_metrics: Mutex::new(LastScanMetrics::default()),
            worker_pool,
            coord_spawner,
        })
    }

    fn take_finished_retired_locked(st: &mut RuntimeState) -> Vec<JoinHandle<()>> {
        let mut finished = Vec::new();
        let mut i = 0;
        while i < st.retiring.len() {
            if st.retiring[i].handle.is_finished() {
                let entry = st.retiring.swap_remove(i);
                finished.push(entry.handle);
            } else {
                i += 1;
            }
        }
        finished
    }

    fn spawn_session_locked(
        self: &Arc<Self>,
        st: &mut RuntimeState,
        req: PendingReplacement,
    ) -> bool {
        let Some(SessionSetup {
            session,
            workers,
            stealers,
        }) = build_session_and_workers_with_categories(
            req.normalized_root,
            req.callback,
            req.options,
            req.category_ruleset,
            #[cfg(test)]
            req.dir_fault_hook,
            #[cfg(test)]
            req.final_rollup_hook,
        )
        else {
            return false;
        };

        st.active_session = Some(Arc::clone(&session));
        st.in_flight_coordinators += 1;
        *self.last_metrics.lock() = LastScanMetrics::default();

        let runtime_ref = Arc::clone(self);
        let coord_session = Arc::clone(&session);
        let worker_pool = Arc::clone(&self.worker_pool);

        let coord_body: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
            let _cleanup_guard = ActiveSessionCleanupGuard {
                runtime: Arc::clone(&runtime_ref),
                coord_session: Arc::clone(&coord_session),
            };
            let completion = JobCompletion::new(workers.len() as u32);
            let jobs: Vec<PoolJob> = workers
                .into_iter()
                .enumerate()
                .map(|(idx, w)| PoolJob {
                    session: Arc::clone(&coord_session),
                    worker_idx: idx,
                    local_worker: w,
                    stealers: Arc::clone(&stealers),
                    completion: Arc::clone(&completion),
                })
                .collect();
            let unadmitted = worker_pool.dispatch(jobs);

            if !unadmitted.is_empty() {
                // Zero pool workers available: execute the scan serially on the coordinator
                // thread so async scans finish reliably without waiting on absent workers.
                let mut iter = unadmitted.into_iter();
                if let Some(first_job) = iter.next() {
                    for extra in iter {
                        extra.completion.signal_one();
                    }
                    let mut settlement = JobSettlementGuard {
                        session: Arc::clone(&first_job.session),
                        completion: Arc::clone(&first_job.completion),
                        completed_ok: false,
                    };
                    let _err_guard = ThreadErrorModeGuard::new(
                        K_SEM_FAILCRITICALERRORS | K_SEM_NOOPENFILEERRORBOX,
                    );
                    let mut aligned_buf = vec![0u64; K_ENUM_BUFFER_U64_LEN];
                    let res = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        worker_loop(
                            first_job.session,
                            first_job.worker_idx,
                            first_job.local_worker,
                            first_job.stealers,
                            &mut aligned_buf,
                        );
                    }));
                    if res.is_ok() {
                        settlement.completed_ok = true;
                    }
                }
            } else {
                let progress_step = Duration::from_millis(u64::from(
                    coord_session.options.progress_interval_ms.max(10),
                ));
                let snapshot_step = Duration::from_millis(u64::from(
                    coord_session.options.snapshot_interval_ms.max(10),
                ));
                let first_snapshot_delay = Duration::from_millis(u64::from(
                    coord_session.options.snapshot_interval_ms.clamp(10, 250),
                ));

                let mut last_progress = Instant::now();
                let mut last_snapshot_finished_at = coord_session.start_time;
                let mut last_snapshot_revision = 0u64;
                let mut first_snapshot_sent = false;

                loop {
                    let wait_dur = Duration::from_millis(10);
                    {
                        let mut cs = coord_session.coord_mutex.lock();
                        if !cs.done
                            && !coord_session.cancelled.load(Ordering::Relaxed)
                            && !coord_session.failed.load(Ordering::Relaxed)
                        {
                            coord_session.progress_cv.wait_for(&mut cs, wait_dur);
                        }
                        if cs.done
                            || coord_session.cancelled.load(Ordering::Relaxed)
                            || coord_session.failed.load(Ordering::Relaxed)
                        {
                            break;
                        }
                    }

                    let now = Instant::now();
                    let cur_rev = coord_session.published_dir_revision.load(Ordering::Acquire);
                    let cadence_due = coord_session.options.emit_progressive_snapshots
                        && if !first_snapshot_sent {
                            now.duration_since(coord_session.start_time) >= first_snapshot_delay
                        } else {
                            now.duration_since(last_snapshot_finished_at) >= snapshot_step
                        };

                    let need_snapshot = if cadence_due {
                        if cur_rev > last_snapshot_revision {
                            true
                        } else {
                            coord_session
                                .skipped_unchanged_intervals
                                .fetch_add(1, Ordering::Relaxed);
                            // Advance cadence timer so unchanged intervals don't spin every 10ms.
                            last_snapshot_finished_at = now;
                            false
                        }
                    } else {
                        false
                    };

                    let need_progress = now.duration_since(last_progress) >= progress_step;
                    if (need_snapshot || need_progress)
                        && let Some(cb) = coord_session.callback.as_ref()
                    {
                        let snapshot = if need_snapshot {
                            let build_start = Instant::now();
                            let built = coord_session.build_tree_snapshot(false);
                            let finished_at = Instant::now();
                            let elapsed_us =
                                finished_at.duration_since(build_start).as_micros() as u64;
                            // Time subsequent intermediate builds from completion so slow builds
                            // never become immediately due again.
                            last_snapshot_finished_at = finished_at;
                            if built.is_some() {
                                first_snapshot_sent = true;
                                last_snapshot_revision = cur_rev;
                                coord_session
                                    .intermediate_builds
                                    .fetch_add(1, Ordering::Relaxed);
                                coord_session
                                    .intermediate_build_us
                                    .fetch_add(elapsed_us, Ordering::Relaxed);
                            }
                            built
                        } else {
                            None
                        };
                        last_progress = Instant::now();
                        cb(ScanEvent::Progress {
                            files: coord_session.files_scanned.load(Ordering::Relaxed),
                            folders: coord_session.folders_scanned.load(Ordering::Relaxed),
                            bytes: coord_session.bytes_scanned.load(Ordering::Relaxed),
                            tree: snapshot,
                        });
                    }
                }
            }

            completion.wait();

            let mut failed = coord_session.failed.load(Ordering::Acquire);
            let mut cancelled = coord_session.cancelled.load(Ordering::Acquire);
            let mut final_tree = if !failed && !cancelled {
                coord_session.build_tree_snapshot(true)
            } else {
                None
            };
            // Re-check late cancellation/failure after final copy & rollup so a cancelled
            // scan can never publish `Completed` (U5).
            failed |= coord_session.failed.load(Ordering::Acquire);
            cancelled |= coord_session.cancelled.load(Ordering::Acquire);
            if failed || cancelled {
                final_tree = None;
            }
            let terminal_state = if failed {
                ScanTerminalState::Failed
            } else if cancelled {
                ScanTerminalState::Cancelled
            } else if final_tree.is_some() {
                ScanTerminalState::Completed
            } else {
                ScanTerminalState::Failed
            };

            *runtime_ref.last_metrics.lock() = LastScanMetrics {
                intermediate_builds: coord_session.intermediate_builds.load(Ordering::Relaxed),
                intermediate_build_ms: coord_session.intermediate_build_us.load(Ordering::Relaxed)
                    as f64
                    / 1000.0,
                skipped_unchanged_intervals: coord_session
                    .skipped_unchanged_intervals
                    .load(Ordering::Relaxed),
            };

            coord_session.scanning.store(false, Ordering::Release);
            let files_scanned = coord_session.files_scanned.load(Ordering::Relaxed);
            let folders_scanned = coord_session.folders_scanned.load(Ordering::Relaxed);
            let bytes_scanned = coord_session.bytes_scanned.load(Ordering::Relaxed);
            if let Some(cb) = coord_session.callback.as_ref() {
                cb(ScanEvent::Finished {
                    state: terminal_state,
                    files: files_scanned,
                    folders: folders_scanned,
                    bytes: bytes_scanned,
                    tree: final_tree,
                });
            }
            // `_cleanup_guard` updates runtime counts, launches any coalesced pending
            // replacement if capacity freed up, and notifies waiters on exit (including unwind).
        });

        match (self.coord_spawner)("ff-storage-coord", coord_body) {
            Ok(handle) => {
                st.active_coord = Some(handle);
                true
            }
            Err(_) => {
                session.scanning.store(false, Ordering::Release);
                st.active_session = None;
                st.in_flight_coordinators = st.in_flight_coordinators.saturating_sub(1);
                false
            }
        }
    }
}

struct ActiveSessionCleanupGuard {
    runtime: Arc<ScannerRuntime>,
    coord_session: Arc<Session>,
}

impl Drop for ActiveSessionCleanupGuard {
    fn drop(&mut self) {
        self.coord_session.scanning.store(false, Ordering::Release);
        let mut st = self.runtime.state.lock();
        if st
            .active_session
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, &self.coord_session))
        {
            st.active_session = None;
        }
        st.in_flight_coordinators = st.in_flight_coordinators.saturating_sub(1);

        // If a replacement scan was queued while retired jobs were at `K_MAX_RETIRED_SCANS`,
        // launch the latest pending replacement now that capacity freed up (U5).
        if !st.shutdown
            && st.active_session.is_none()
            && st.in_flight_coordinators < K_MAX_RETIRED_SCANS
            && let Some(mut next_req) = st.pending_replacement.take()
        {
            // Its caller was told that the scan starts, so a failure has to be reported as its
            // end. Outside the lock, since the callback is foreign code.
            let callback = next_req.callback.take().map(Arc::new);
            if let Some(cb) = callback.as_ref().map(Arc::clone) {
                next_req.callback = Some(Box::new(move |event| cb(event)));
            }
            let started = self.runtime.spawn_session_locked(&mut st, next_req);
            drop(st);
            if !started && let Some(cb) = callback {
                cb(ScanEvent::Finished {
                    state: ScanTerminalState::Failed,
                    files: 0,
                    folders: 0,
                    bytes: 0,
                    tree: None,
                });
            }
        }
        self.runtime.cv.notify_all();
    }
}

/// Multi-threaded work-stealing storage scanner feeding `StorageTree`.
pub struct ParallelStorageScanner {
    runtime: Arc<ScannerRuntime>,
}

impl Default for ParallelStorageScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl ParallelStorageScanner {
    #[must_use]
    pub fn new() -> Self {
        Self {
            runtime: ScannerRuntime::new(
                Arc::clone(ScannerWorkerPool::global()),
                default_thread_spawner(),
            ),
        }
    }

    #[cfg(test)]
    fn with_pool_and_coord_spawner(
        worker_pool: Arc<ScannerWorkerPool>,
        coord_spawner: ThreadSpawnFn,
    ) -> Self {
        Self {
            runtime: ScannerRuntime::new(worker_pool, coord_spawner),
        }
    }

    /// Returns diagnostic snapshot-build metrics from the most recent scan.
    #[must_use]
    pub fn last_scan_metrics(&self) -> LastScanMetrics {
        *self.runtime.last_metrics.lock()
    }

    /// Returns `true` while an active scan session arena is retained.
    #[must_use]
    pub fn has_active_session(&self) -> bool {
        self.runtime.state.lock().active_session.is_some()
    }

    /// Returns the number of retired (cancelled/winding-down) coordinators currently tracked.
    #[must_use]
    pub fn retired_scan_count(&self) -> usize {
        let mut st = self.runtime.state.lock();
        let finished = ScannerRuntime::take_finished_retired_locked(&mut st);
        let live_retired = st
            .retiring
            .iter()
            .filter(|r| r.session.scanning.load(Ordering::Acquire))
            .count();
        drop(st);
        for h in finished {
            let _ = h.join();
        }
        live_retired
    }

    /// Returns `true` when a replacement scan is coalesced waiting for a retired slot to free.
    #[must_use]
    pub fn has_pending_replacement(&self) -> bool {
        self.runtime.state.lock().pending_replacement.is_some()
    }

    pub fn start_scan(
        &self,
        root_path: &str,
        callback: Option<ScanProgressCallback>,
        options: ScanOptions,
    ) -> bool {
        let wrapped: Option<ScanEventCallback> = callback.map(|cb| {
            Box::new(move |ev: ScanEvent| match ev {
                ScanEvent::Progress {
                    files,
                    folders,
                    bytes,
                    tree,
                }
                | ScanEvent::Finished {
                    files,
                    folders,
                    bytes,
                    tree,
                    ..
                } => cb(files, folders, bytes, tree),
            }) as ScanEventCallback
        });
        self.start_scan_events(root_path, wrapped, options)
    }

    /// Starts an asynchronous storage scan delivering explicit [`ScanEvent::Progress`] and
    /// [`ScanEvent::Finished`] notifications (including explicit `Completed`, `Cancelled`, and
    /// `Failed` terminal states).
    ///
    /// Replaces any prior scan without blocking the foreground caller: the previous scan is
    /// cancelled and moved into the bounded retiring set (at most [`K_MAX_RETIRED_SCANS`]
    /// concurrent retired jobs; excess replacements coalesce to latest-only).
    pub fn start_scan_events(
        &self,
        root_path: &str,
        callback: Option<ScanEventCallback>,
        options: ScanOptions,
    ) -> bool {
        self.start_scan_events_with_categories(root_path, callback, options, None)
    }

    /// Starts an asynchronous storage scan applying a committed [`StorageCategoryRuleset`]
    /// during rollup classification (S6).
    pub fn start_scan_events_with_categories(
        &self,
        root_path: &str,
        callback: Option<ScanEventCallback>,
        options: ScanOptions,
        category_ruleset: Option<Arc<StorageCategoryRuleset>>,
    ) -> bool {
        self.start_scan_internal_with_categories(
            root_path,
            callback,
            options,
            category_ruleset,
            #[cfg(test)]
            None,
            #[cfg(test)]
            None,
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn start_scan_internal(
        &self,
        root_path: &str,
        callback: Option<ScanEventCallback>,
        options: ScanOptions,
        #[cfg(test)] dir_fault_hook: Option<ScanDirFaultHook>,
        #[cfg(test)] final_rollup_hook: Option<FinalRollupHook>,
    ) -> bool {
        self.start_scan_internal_with_categories(
            root_path,
            callback,
            options,
            None,
            #[cfg(test)]
            dir_fault_hook,
            #[cfg(test)]
            final_rollup_hook,
        )
    }

    fn start_scan_internal_with_categories(
        &self,
        root_path: &str,
        callback: Option<ScanEventCallback>,
        options: ScanOptions,
        category_ruleset: Option<Arc<StorageCategoryRuleset>>,
        #[cfg(test)] dir_fault_hook: Option<ScanDirFaultHook>,
        #[cfg(test)] final_rollup_hook: Option<FinalRollupHook>,
    ) -> bool {
        let normalized_root = normalize_scan_root(root_path);
        if normalized_root.is_empty() {
            return false;
        }

        let mut finished_to_join = Vec::new();
        let started = {
            let mut st = self.runtime.state.lock();
            if st.shutdown {
                return false;
            }
            finished_to_join.extend(ScannerRuntime::take_finished_retired_locked(&mut st));

            // Detach and cancel any currently active scan without blocking the caller (U5).
            if let Some(old_sess) = st.active_session.take() {
                old_sess.cancelled.store(true, Ordering::Release);
                old_sess.mark_done();
                if let Some(old_h) = st.active_coord.take() {
                    if old_h.is_finished() {
                        finished_to_join.push(old_h);
                    } else {
                        st.retiring.push(RetiredCoordinator {
                            session: old_sess,
                            handle: old_h,
                        });
                    }
                }
            } else if let Some(old_h) = st.active_coord.take()
                && old_h.is_finished()
            {
                finished_to_join.push(old_h);
            }

            let req = PendingReplacement {
                normalized_root,
                callback,
                options,
                category_ruleset,
                #[cfg(test)]
                dir_fault_hook,
                #[cfg(test)]
                final_rollup_hook,
            };

            if st.in_flight_coordinators >= K_MAX_RETIRED_SCANS {
                // Bounded retirement: coalesce latest replacement without spawning unbounded jobs.
                st.pending_replacement = Some(req);
                true
            } else {
                st.pending_replacement = None;
                self.runtime.spawn_session_locked(&mut st, req)
            }
        };

        for h in finished_to_join {
            let _ = h.join();
        }
        started
    }

    pub fn cancel(&self) {
        let mut st = self.runtime.state.lock();
        st.pending_replacement = None;
        if let Some(session) = st.active_session.as_ref() {
            session.cancelled.store(true, Ordering::Release);
            session.mark_done();
        }
    }

    /// Cancels the active scan and clears any pending replacement without blocking the caller
    /// on stuck directory reads or final rollups (U5).
    pub fn cancel_and_detach(&self) {
        let finished_to_join = {
            let mut st = self.runtime.state.lock();
            st.pending_replacement = None;
            let mut finished = ScannerRuntime::take_finished_retired_locked(&mut st);
            if let Some(old_sess) = st.active_session.take() {
                old_sess.cancelled.store(true, Ordering::Release);
                old_sess.mark_done();
                if let Some(old_h) = st.active_coord.take() {
                    if old_h.is_finished() {
                        finished.push(old_h);
                    } else {
                        st.retiring.push(RetiredCoordinator {
                            session: old_sess,
                            handle: old_h,
                        });
                    }
                }
            } else if let Some(old_h) = st.active_coord.take()
                && old_h.is_finished()
            {
                finished.push(old_h);
            }
            finished
        };
        for h in finished_to_join {
            let _ = h.join();
        }
    }

    pub fn cancel_and_wait(&self) {
        let handles_to_join = {
            let mut st = self.runtime.state.lock();
            st.pending_replacement = None;
            if let Some(session) = st.active_session.as_ref() {
                session.cancelled.store(true, Ordering::Release);
                session.mark_done();
            }
            let mut handles = ScannerRuntime::take_finished_retired_locked(&mut st);
            if let Some(h) = st.active_coord.take() {
                handles.push(h);
            }
            st.active_session = None;
            handles
        };
        for h in handles_to_join {
            let _ = h.join();
        }
    }

    pub fn wait(&self) {
        loop {
            let handle = {
                let mut st = self.runtime.state.lock();
                if let Some(h) = st.active_coord.take() {
                    Some(h)
                } else if st.pending_replacement.is_some() {
                    // Wait until a retired slot frees up and launches the pending replacement.
                    self.runtime.cv.wait(&mut st);
                    continue;
                } else {
                    None
                }
            };
            if let Some(h) = handle {
                let _ = h.join();
                // Check if a pending replacement was queued while waiting.
                if self.runtime.state.lock().pending_replacement.is_some() {
                    continue;
                }
            }
            break;
        }
    }

    /// Synchronous convenience scan returning the finalized [`StorageTree`].
    ///
    /// Executes worker 0 on the calling thread (with a reusable thread-local 64 KiB
    /// buffer) and dispatches workers `1..N` onto the persistent scanner worker pool,
    /// avoiding per-scan OS thread creation and buffer zero-fill overhead.
    #[must_use]
    pub fn scan_sync(root_path: &str, options: ScanOptions) -> Option<Arc<StorageTree>> {
        Self::scan_sync_with_categories(root_path, options, None)
    }

    /// Synchronous convenience scan applying a committed [`StorageCategoryRuleset`] (S6).
    #[must_use]
    pub fn scan_sync_with_categories(
        root_path: &str,
        options: ScanOptions,
        category_ruleset: Option<Arc<StorageCategoryRuleset>>,
    ) -> Option<Arc<StorageTree>> {
        Self::scan_sync_with_pool_and_categories(
            root_path,
            options,
            ScannerWorkerPool::global(),
            category_ruleset,
            #[cfg(test)]
            None,
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn scan_sync_with_pool(
        root_path: &str,
        options: ScanOptions,
        worker_pool: &Arc<ScannerWorkerPool>,
        #[cfg(test)] dir_fault_hook: Option<ScanDirFaultHook>,
    ) -> Option<Arc<StorageTree>> {
        Self::scan_sync_with_pool_and_categories(
            root_path,
            options,
            worker_pool,
            None,
            #[cfg(test)]
            dir_fault_hook,
        )
    }

    fn scan_sync_with_pool_and_categories(
        root_path: &str,
        options: ScanOptions,
        worker_pool: &Arc<ScannerWorkerPool>,
        category_ruleset: Option<Arc<StorageCategoryRuleset>>,
        #[cfg(test)] dir_fault_hook: Option<ScanDirFaultHook>,
    ) -> Option<Arc<StorageTree>> {
        let normalized_root = normalize_scan_root(root_path);
        if normalized_root.is_empty() {
            return None;
        }
        let mut sync_opts = options;
        sync_opts.emit_progressive_snapshots = false;

        let SessionSetup {
            session,
            workers,
            stealers,
        } = build_session_and_workers_with_categories(
            normalized_root,
            None,
            sync_opts,
            category_ruleset,
            #[cfg(test)]
            dir_fault_hook,
            #[cfg(test)]
            None,
        )?;

        let mut worker_iter = workers.into_iter().enumerate();
        let (first_idx, first_worker) = worker_iter.next()?;
        let peer_count = worker_iter.len() as u32;
        let completion = if peer_count > 0 {
            let comp = JobCompletion::new(peer_count);
            let jobs: Vec<PoolJob> = worker_iter
                .map(|(idx, w)| PoolJob {
                    session: Arc::clone(&session),
                    worker_idx: idx,
                    local_worker: w,
                    stealers: Arc::clone(&stealers),
                    completion: Arc::clone(&comp),
                })
                .collect();
            let unadmitted = worker_pool.dispatch(jobs);
            if !unadmitted.is_empty() {
                // Zero pool workers available: settle unadmitted peer tokens and let the
                // calling thread complete the entire scan serially.
                for job in unadmitted {
                    job.completion.signal_one();
                }
                None
            } else {
                Some(comp)
            }
        } else {
            None
        };

        struct SyncCallerGuard {
            session: Arc<Session>,
            completion: Option<Arc<JobCompletion>>,
            completed_ok: bool,
        }
        impl Drop for SyncCallerGuard {
            fn drop(&mut self) {
                if !self.completed_ok {
                    self.session.mark_failed();
                }
                if let Some(ref comp) = self.completion {
                    comp.wait();
                }
                self.session.scanning.store(false, Ordering::Release);
            }
        }

        let mut caller_guard = SyncCallerGuard {
            session: Arc::clone(&session),
            completion: completion.clone(),
            completed_ok: false,
        };

        let _err_guard =
            ThreadErrorModeGuard::new(K_SEM_FAILCRITICALERRORS | K_SEM_NOOPENFILEERRORBOX);
        let caller_res = std::panic::catch_unwind(AssertUnwindSafe(|| {
            CALLER_ENUM_BUF.with(|buf_cell| {
                let mut buf = buf_cell.borrow_mut();
                if buf.len() != K_ENUM_BUFFER_U64_LEN {
                    buf.resize(K_ENUM_BUFFER_U64_LEN, 0);
                }
                worker_loop(
                    Arc::clone(&session),
                    first_idx,
                    first_worker,
                    Arc::clone(&stealers),
                    &mut buf,
                );
            });
        }));
        if caller_res.is_ok() {
            caller_guard.completed_ok = true;
        }
        drop(caller_guard);

        if session.failed.load(Ordering::Acquire) || session.cancelled.load(Ordering::Acquire) {
            return None;
        }
        session.build_tree_snapshot(true)
    }

    #[must_use]
    pub fn is_scanning(&self) -> bool {
        let st = self.runtime.state.lock();
        st.pending_replacement.is_some()
            || st
                .active_session
                .as_ref()
                .is_some_and(|s| s.scanning.load(Ordering::Acquire))
    }

    #[must_use]
    pub fn files_scanned(&self) -> u64 {
        self.runtime
            .state
            .lock()
            .active_session
            .as_ref()
            .map_or(0, |s| s.files_scanned.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn folders_scanned(&self) -> u64 {
        self.runtime
            .state
            .lock()
            .active_session
            .as_ref()
            .map_or(0, |s| s.folders_scanned.load(Ordering::Relaxed))
    }

    #[must_use]
    pub fn bytes_scanned(&self) -> u64 {
        self.runtime
            .state
            .lock()
            .active_session
            .as_ref()
            .map_or(0, |s| s.bytes_scanned.load(Ordering::Relaxed))
    }
}

impl Drop for ParallelStorageScanner {
    fn drop(&mut self) {
        let handles_to_join = {
            let mut st = self.runtime.state.lock();
            st.shutdown = true;
            st.pending_replacement = None;
            if let Some(sess) = st.active_session.take() {
                sess.cancelled.store(true, Ordering::Release);
                sess.mark_done();
                if let Some(h) = st.active_coord.take() {
                    st.retiring.push(RetiredCoordinator {
                        session: sess,
                        handle: h,
                    });
                }
            }
            for r in &st.retiring {
                r.session.cancelled.store(true, Ordering::Release);
                r.session.mark_done();
            }
            // Bounded grace wait so cooperative scans join cleanly without ever hanging
            // shutdown on a stalled driver syscall (U5: no thread termination, handle stays owned).
            let deadline = Instant::now() + Duration::from_millis(100);
            while st.in_flight_coordinators > 0 && Instant::now() < deadline {
                let _ = self.runtime.cv.wait_until(&mut st, deadline);
            }
            ScannerRuntime::take_finished_retired_locked(&mut st)
        };
        for h in handles_to_join {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_temp_directory_and_skips_reparse_loops_and_keeps_unpinned_safe() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("alpha")).expect("mkdir alpha");
        std::fs::create_dir_all(dir.path().join("beta")).expect("mkdir beta");
        std::fs::write(dir.path().join("alpha").join("video.mp4"), vec![1u8; 4096])
            .expect("write mp4");
        std::fs::write(dir.path().join("beta").join("code.rs"), vec![2u8; 512]).expect("write rs");

        let tree = ParallelStorageScanner::scan_sync(
            &dir.path().to_string_lossy(),
            ScanOptions {
                worker_threads: 4,
                ..Default::default()
            },
        )
        .expect("scan_sync returned tree");

        assert!(tree.scan_complete);
        assert_eq!(tree.nodes[0].file_count, 2);
        assert_eq!(tree.nodes[0].folder_count, 2);
        assert_eq!(tree.nodes[0].logical_bytes, 4608);

        // Verify FILE_ATTRIBUTE_UNPINNED (0x0010_0000) alone does NOT set cloud placeholder flag!
        let flags_unpinned_only = compute_entry_flags(0x0010_0000, false, true, false);
        assert_eq!(flags_unpinned_only & K_STORAGE_FLAG_CLOUD_PLACEHOLDER, 0);
        // Whereas FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS DOES set it.
        let flags_recall = compute_entry_flags(K_ATTR_RECALL_ON_DATA_ACCESS, false, false, false);
        assert_ne!(flags_recall & K_STORAGE_FLAG_CLOUD_PLACEHOLDER, 0);
    }

    #[test]
    fn async_start_scan_and_progressive_snapshot_completion() {
        let dir = tempfile::tempdir().expect("tempdir");
        for i in 0..8 {
            let sub = dir.path().join(format!("d_{i}"));
            std::fs::create_dir_all(&sub).expect("mkdir");
            std::fs::write(sub.join("f.txt"), b"abc").expect("write");
        }
        let final_tree: Arc<Mutex<Option<Arc<StorageTree>>>> = Arc::new(Mutex::new(None));
        let holder = Arc::clone(&final_tree);
        let scanner = ParallelStorageScanner::new();
        assert!(scanner.start_scan(
            &dir.path().to_string_lossy(),
            Some(Box::new(move |_f, _d, _b, tree| {
                if let Some(t) = tree
                    && t.scan_complete
                {
                    *holder.lock() = Some(t);
                }
            })),
            ScanOptions {
                worker_threads: 4,
                emit_progressive_snapshots: true,
                ..Default::default()
            },
        ));
        scanner.wait();
        assert!(
            !scanner.has_active_session(),
            "completed scan must release its raw Session arena immediately"
        );
        let tree = final_tree.lock().take().expect("final tree");
        assert!(tree.scan_complete);
        assert_eq!(tree.nodes[0].file_count, 8);
        assert_eq!(tree.nodes[0].folder_count, 8);
    }

    #[test]
    fn scanner_pool_spawn_failures_worker_panic_and_coord_failure_recover_cleanly() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
        for i in 0..12usize {
            let sub = dir.path().join(format!("dir_{i:02}"));
            std::fs::create_dir_all(&sub).expect("mkdir");
            for f in 0..3usize {
                std::fs::write(sub.join(format!("f_{f}.txt")), vec![b'a'; 64]).expect("write");
            }
        }
        let root_str = dir.path().to_string_lossy().into_owned();
        let serial_ref = ParallelStorageScanner::scan_sync(
            &root_str,
            ScanOptions {
                worker_threads: 1,
                ..Default::default()
            },
        )
        .expect("serial ref");
        assert_eq!(serial_ref.nodes[0].file_count, 36);
        assert_eq!(serial_ref.nodes[0].folder_count, 12);

        // 1. Zero pool workers can start: BOTH sync and async scans finish cleanly matching serial ref!
        let zero_pool = ScannerWorkerPool::with_spawner(
            4,
            Arc::new(|_, _| Err(io::Error::other("simulated zero workers"))),
        );
        let sync_zero = ParallelStorageScanner::scan_sync_with_pool(
            &root_str,
            ScanOptions {
                worker_threads: 4,
                ..Default::default()
            },
            &zero_pool,
            None,
        )
        .expect("sync scan with 0 pool workers must finish serially");
        assert_eq!(
            sync_zero.nodes[0].file_count,
            serial_ref.nodes[0].file_count
        );
        assert_eq!(
            sync_zero.nodes[0].folder_count,
            serial_ref.nodes[0].folder_count
        );
        assert_eq!(zero_pool.live_thread_count(), 0);

        let async_scanner_zero = ParallelStorageScanner::with_pool_and_coord_spawner(
            Arc::clone(&zero_pool),
            default_thread_spawner(),
        );
        let got_tree = Arc::new(Mutex::new(None));
        let got_clone = Arc::clone(&got_tree);
        assert!(async_scanner_zero.start_scan(
            &root_str,
            Some(Box::new(move |_f, _d, _b, tree| {
                if let Some(t) = tree
                    && t.scan_complete
                {
                    *got_clone.lock() = Some(t);
                }
            })),
            ScanOptions {
                worker_threads: 4,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
        ));
        async_scanner_zero.wait();
        let async_zero_tree = got_tree.lock().take().expect("async zero-worker tree");
        assert_eq!(
            async_zero_tree.nodes[0].file_count,
            serial_ref.nodes[0].file_count
        );
        assert_eq!(
            async_zero_tree.nodes[0].folder_count,
            serial_ref.nodes[0].folder_count
        );

        // 2. Partial spawn failure (1st fails, 2nd succeeds, 3rd fails) repairs capacity and finishes.
        let attempts = Arc::new(AtomicUsize::new(0));
        let att_c = Arc::clone(&attempts);
        let partial_pool = ScannerWorkerPool::with_spawner(
            4,
            Arc::new(move |name, body| {
                let n = att_c.fetch_add(1, Ordering::AcqRel);
                if n == 0 || n == 2 {
                    Err(io::Error::other("simulated partial spawn failure"))
                } else {
                    thread::Builder::new().name(name.to_owned()).spawn(body)
                }
            }),
        );
        let sync_partial = ParallelStorageScanner::scan_sync_with_pool(
            &root_str,
            ScanOptions {
                worker_threads: 4,
                ..Default::default()
            },
            &partial_pool,
            None,
        )
        .expect("partial pool sync scan");
        assert_eq!(
            sync_partial.nodes[0].file_count,
            serial_ref.nodes[0].file_count
        );
        assert_eq!(partial_pool.live_thread_count(), 1);

        // 3. Worker panic with queued dirs wakes peers, emits NO final tree, and next scan succeeds!
        let panic_pool = ScannerWorkerPool::with_spawner(4, default_thread_spawner());
        let scanner_panic = ParallelStorageScanner::with_pool_and_coord_spawner(
            Arc::clone(&panic_pool),
            default_thread_spawner(),
        );
        let final_trees_on_panic = Arc::new(Mutex::new(Vec::new()));
        let ft_c = Arc::clone(&final_trees_on_panic);
        let terminal_on_panic = Arc::new(Mutex::new(None));
        let tp_c = Arc::clone(&terminal_on_panic);
        let panicked_once = Arc::new(AtomicBool::new(false));
        let po_c = Arc::clone(&panicked_once);
        let fault_hook: ScanDirFaultHook = Arc::new(move |path| {
            if path.ends_with("dir_05") && !po_c.swap(true, Ordering::AcqRel) {
                panic!("injected storage worker failure");
            }
        });
        assert!(scanner_panic.start_scan_internal(
            &root_str,
            Some(Box::new(move |ev| match ev {
                ScanEvent::Progress { tree: Some(t), .. } if t.scan_complete => {
                    ft_c.lock().push(t);
                }
                ScanEvent::Finished { state, tree, .. } => {
                    *tp_c.lock() = Some(state);
                    if let Some(t) = tree
                        && t.scan_complete
                    {
                        ft_c.lock().push(t);
                    }
                }
                _ => {}
            })),
            ScanOptions {
                worker_threads: 4,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
            Some(fault_hook),
            None,
        ));
        let (tx, rx) = std::sync::mpsc::channel();
        let wait_thread = thread::spawn(move || {
            scanner_panic.wait();
            let _ = tx.send(scanner_panic);
        });
        let scanner_panic = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("watchdog: scanner hung after worker panic");
        wait_thread.join().expect("join");
        assert_eq!(
            *terminal_on_panic.lock(),
            Some(ScanTerminalState::Failed),
            "worker panic must emit explicit ScanTerminalState::Failed"
        );
        assert!(
            final_trees_on_panic.lock().is_empty(),
            "failed scan must never emit a complete final StorageTree"
        );
        assert!(!scanner_panic.has_active_session());

        // Subsequent scan on the SAME scanner & pool must succeed with full totals.
        let recovered_tree = Arc::new(Mutex::new(None));
        let rec_c = Arc::clone(&recovered_tree);
        assert!(scanner_panic.start_scan(
            &root_str,
            Some(Box::new(move |_f, _d, _b, tree| {
                if let Some(t) = tree
                    && t.scan_complete
                {
                    *rec_c.lock() = Some(t);
                }
            })),
            ScanOptions {
                worker_threads: 4,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
        ));
        scanner_panic.wait();
        let rec_tree = recovered_tree.lock().take().expect("recovered final tree");
        assert_eq!(rec_tree.nodes[0].file_count, serial_ref.nodes[0].file_count);
        assert_eq!(
            rec_tree.nodes[0].folder_count,
            serial_ref.nodes[0].folder_count
        );

        // 4. Coordinator thread spawn failure must return false without leaking active_session.
        let bad_coord_scanner = ParallelStorageScanner::with_pool_and_coord_spawner(
            Arc::clone(&panic_pool),
            Arc::new(|_, _| Err(io::Error::other("simulated coordinator spawn failure"))),
        );
        assert!(!bad_coord_scanner.start_scan(&root_str, None, ScanOptions::default()));
        assert!(!bad_coord_scanner.has_active_session());
        assert!(!bad_coord_scanner.is_scanning());

        partial_pool.shutdown_and_join();
        panic_pool.shutdown_and_join();
    }

    #[test]
    fn u1_unchanged_revision_skips_duplicate_builds_and_wide_dir_cancellable() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
        let sub_a = dir.path().join("sub_a");
        let sub_b = dir.path().join("sub_b");
        std::fs::create_dir_all(&sub_a).expect("mkdir a");
        std::fs::create_dir_all(&sub_b).expect("mkdir b");
        for i in 0..20 {
            std::fs::write(sub_a.join(format!("a_{i:02}.txt")), b"alpha").expect("write");
            std::fs::write(sub_b.join(format!("b_{i:02}.txt")), b"beta").expect("write");
        }
        let root_str = dir.path().to_string_lossy().into_owned();

        // Pause the single worker inside `sub_b` AFTER root + `sub_a` have published, so
        // multiple 20ms snapshot intervals elapse with ZERO newly published directory data!
        let entered_b = Arc::new(Barrier::new(2));
        let release_b = Arc::new(Barrier::new(2));
        let hook_fired = Arc::new(AtomicBool::new(false));
        let entered_c = Arc::clone(&entered_b);
        let release_c = Arc::clone(&release_b);
        let fired_c = Arc::clone(&hook_fired);
        let pause_hook: ScanDirFaultHook = Arc::new(move |path| {
            if path.ends_with("sub_b") && !fired_c.swap(true, Ordering::AcqRel) {
                entered_c.wait();
                release_c.wait();
            }
        });

        let pool = ScannerWorkerPool::with_spawner(1, default_thread_spawner());
        let scanner = ParallelStorageScanner::with_pool_and_coord_spawner(
            Arc::clone(&pool),
            default_thread_spawner(),
        );
        let progress_events = Arc::new(AtomicUsize::new(0));
        let intermediate_trees = Arc::new(AtomicUsize::new(0));
        let final_state = Arc::new(Mutex::new(None));
        let pe_c = Arc::clone(&progress_events);
        let it_c = Arc::clone(&intermediate_trees);
        let fs_c = Arc::clone(&final_state);

        assert!(scanner.start_scan_internal(
            &root_str,
            Some(Box::new(move |ev| match ev {
                ScanEvent::Progress { tree, .. } => {
                    pe_c.fetch_add(1, Ordering::Relaxed);
                    if tree.is_some() {
                        it_c.fetch_add(1, Ordering::Relaxed);
                    }
                }
                ScanEvent::Finished { state, .. } => {
                    *fs_c.lock() = Some(state);
                }
            })),
            ScanOptions {
                worker_threads: 1,
                progress_interval_ms: 15,
                snapshot_interval_ms: 20,
                use_allocated_for_order: false,
                emit_progressive_snapshots: true,
            },
            Some(pause_hook),
            None,
        ));

        entered_b.wait();
        // Hold worker for ~140ms (several 20ms snapshot intervals) while no new dirs publish.
        thread::sleep(Duration::from_millis(140));
        let progress_during_stall = progress_events.load(Ordering::Relaxed);
        let trees_during_stall = intermediate_trees.load(Ordering::Relaxed);
        release_b.wait();
        scanner.wait();

        let metrics = scanner.last_scan_metrics();
        assert_eq!(*final_state.lock(), Some(ScanTerminalState::Completed));
        assert!(
            progress_during_stall >= 2,
            "progress counters must keep ticking independently during unchanged intervals"
        );
        assert!(
            trees_during_stall <= 1,
            "unchanged directory revision must not build duplicate intermediate trees (got {trees_during_stall})"
        );
        assert!(
            metrics.skipped_unchanged_intervals >= 1,
            "expected >= 1 skipped unchanged interval, got {}",
            metrics.skipped_unchanged_intervals
        );
        pool.shutdown_and_join();
    }

    #[test]
    fn u2_u3_delivery_slot_coalescing_terminal_priority_post_failure_destroy_and_both_views() {
        use crate::features::{DiskMapView, StorageAnalysisView};
        use crate::shell_bridge::{DiskMapHost, StorageAnalysisHost};
        use std::sync::atomic::AtomicUsize;

        let make_tree = |complete: bool, files: u64| -> Arc<StorageTree> {
            let mut t = StorageTree::new();
            t.root_path = r"C:\Test".to_owned();
            let (off, len) = t.append_name("Test");
            t.nodes.push(StorageNode {
                parent_idx: u32::MAX,
                name_offset: off,
                name_len: len,
                flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                file_count: files as u32,
                ..Default::default()
            });
            t.scan_complete = complete;
            Arc::new(t)
        };

        let slot = Arc::new(StorageScanDeliverySlot::new());
        let wakes = Arc::new(AtomicUsize::new(0));
        let allow_post = Arc::new(AtomicBool::new(true));

        let post_fn = || {
            let w = Arc::clone(&wakes);
            let ok = Arc::clone(&allow_post);
            move || {
                if ok.load(Ordering::Acquire) {
                    w.fetch_add(1, Ordering::AcqRel);
                    true
                } else {
                    false
                }
            }
        };

        // 1. Stalled UI pump across multiple snapshots: at most 1 pending tree & 1 wake,
        //    superseded trees dropped immediately, monotonic counters, progress preserves tree.
        slot.begin_scan(1);
        let t1 = make_tree(false, 10);
        let w1 = Arc::downgrade(&t1);
        assert!(slot.publish(
            1,
            r"c:\test",
            ScanEvent::Progress {
                files: 10,
                folders: 2,
                bytes: 1000,
                tree: Some(t1),
            },
            post_fn()
        ));
        assert_eq!(wakes.load(Ordering::Acquire), 1);
        assert_eq!(slot.pending_tree_count(), 1);

        let t2 = make_tree(false, 25);
        let w2 = Arc::downgrade(&t2);
        assert!(slot.publish(
            1,
            r"c:\test",
            ScanEvent::Progress {
                files: 25,
                folders: 4,
                bytes: 2500,
                tree: Some(t2),
            },
            post_fn()
        ));
        // Old intermediate tree `t1` MUST be released immediately upon replacement!
        assert!(w1.upgrade().is_none(), "superseded tree must be dropped");
        assert_eq!(slot.pending_tree_count(), 1);
        assert_eq!(wakes.load(Ordering::Acquire), 1);

        // Newer counter-only progress (including regressed counters test) preserves `t2` & monotonicity.
        assert!(slot.publish(
            1,
            r"c:\test",
            ScanEvent::Progress {
                files: 20, // regressed
                folders: 5,
                bytes: 3000,
                tree: None,
            },
            post_fn()
        ));
        assert!(w2.upgrade().is_some(), "undelivered tree must be preserved");
        assert_eq!(wakes.load(Ordering::Acquire), 1);

        // Terminal Completed replaces intermediate tree and wins over any late progress.
        let t_final = make_tree(true, 40);
        assert!(slot.publish(
            1,
            r"c:\test",
            ScanEvent::Finished {
                state: ScanTerminalState::Completed,
                files: 40,
                folders: 6,
                bytes: 4000,
                tree: Some(Arc::clone(&t_final)),
            },
            post_fn()
        ));
        assert!(w2.upgrade().is_none());
        assert!(slot.publish(
            1,
            r"c:\test",
            ScanEvent::Progress {
                files: 41,
                folders: 6,
                bytes: 4100,
                tree: None,
            },
            post_fn()
        ));

        let delivered = slot.take_pending().expect("pending terminal update");
        assert_eq!(delivered.terminal, Some(ScanTerminalState::Completed));
        assert_eq!(delivered.files, 40);
        assert_eq!(delivered.folders, 6);
        assert_eq!(delivered.bytes, 4000);
        assert!(delivered.tree.as_ref().is_some_and(|t| t.scan_complete));
        assert!(!slot.has_wake_posted());
        assert_eq!(slot.pending_tree_count(), 0);

        // 2. Post failure releases pending tree immediately and resets wake_posted.
        allow_post.store(false, Ordering::Release);
        let t_fail_post = make_tree(false, 5);
        let w_fail_post = Arc::downgrade(&t_fail_post);
        assert!(!slot.publish(
            1,
            r"c:\test",
            ScanEvent::Progress {
                files: 5,
                folders: 1,
                bytes: 500,
                tree: Some(t_fail_post),
            },
            post_fn()
        ));
        assert!(
            w_fail_post.upgrade().is_none(),
            "failed post must release pending tree immediately"
        );
        assert!(!slot.has_wake_posted());
        allow_post.store(true, Ordering::Release);

        // 3. No-tree termination (Failed) + rejected start clear BOTH DiskMapView & StorageAnalysisView!
        let mut disk_map = DiskMapView::new();
        let mut storage_analysis = StorageAnalysisView::new();
        disk_map.set_scan_progress(true, 10, 2, 1000);
        storage_analysis.set_scan_progress(true, 10, 2, 1000);
        assert!(disk_map.is_scanning());
        assert!(storage_analysis.is_scanning());

        slot.begin_scan(2);
        assert!(slot.publish(
            2,
            r"c:\test",
            ScanEvent::Finished {
                state: ScanTerminalState::Failed,
                files: 10,
                folders: 2,
                bytes: 1000,
                tree: None,
            },
            post_fn()
        ));
        let fail_update = slot.take_pending().expect("failed terminal update");
        assert_eq!(fail_update.terminal, Some(ScanTerminalState::Failed));
        assert!(fail_update.tree.is_none());
        let still_scanning = fail_update.terminal.is_none();
        disk_map.set_scan_progress(
            still_scanning,
            fail_update.files,
            fail_update.folders,
            fail_update.bytes,
        );
        storage_analysis.set_scan_progress(
            still_scanning,
            fail_update.files,
            fail_update.folders,
            fail_update.bytes,
        );
        assert!(!disk_map.is_scanning());
        assert!(!storage_analysis.is_scanning());

        // 4. Stale scan ID rejection & window destroy release ownership cleanly.
        slot.begin_scan(3);
        let t_stale = make_tree(false, 99);
        let w_stale = Arc::downgrade(&t_stale);
        assert!(!slot.publish(
            2, // stale scan_id
            r"c:\test",
            ScanEvent::Progress {
                files: 99,
                folders: 1,
                bytes: 99,
                tree: Some(t_stale),
            },
            post_fn()
        ));
        assert!(w_stale.upgrade().is_none());

        let t_destroy = make_tree(false, 50);
        let w_destroy = Arc::downgrade(&t_destroy);
        assert!(slot.publish(
            3,
            r"c:\test",
            ScanEvent::Progress {
                files: 50,
                folders: 2,
                bytes: 500,
                tree: Some(t_destroy),
            },
            post_fn()
        ));
        slot.destroy();
        assert!(w_destroy.upgrade().is_none());
        assert_eq!(slot.pending_tree_count(), 0);
        assert!(slot.take_pending().is_none());
    }

    #[test]
    fn u1_u2_u3_async_progressive_matches_sync_totals_and_rankings_on_wide_and_deep_trees() {
        use std::sync::atomic::AtomicUsize;

        // 1. Fixed wide tree (400 files in one dir) + 2. Fixed deep tree (depth 12 x 3 branches)
        let wide_dir = tempfile::tempdir().expect("wide");
        for i in 0..400usize {
            let ext = match i % 4 {
                0 => "rs",
                1 => "txt",
                2 => "bin",
                _ => "log",
            };
            let payload = vec![b'x'; (i % 17 + 1) * 64];
            std::fs::write(wide_dir.path().join(format!("wide_{i:04}.{ext}")), payload)
                .expect("write wide");
        }

        let deep_dir = tempfile::tempdir().expect("deep");
        let mut cur = deep_dir.path().to_path_buf();
        for depth in 0..12usize {
            cur = cur.join(format!("lvl_{depth:02}"));
            std::fs::create_dir_all(&cur).expect("mkdir deep");
            for b in 0..3usize {
                let branch = cur.join(format!("br_{b}"));
                std::fs::create_dir_all(&branch).expect("mkdir branch");
                std::fs::write(
                    branch.join(format!("deep_{depth:02}_{b}.dat")),
                    vec![b'd'; (depth + 1) * (b + 1) * 128],
                )
                .expect("write deep");
            }
        }

        for root in [wide_dir.path(), deep_dir.path()] {
            let root_str = root.to_string_lossy().into_owned();
            let sync_tree = ParallelStorageScanner::scan_sync(
                &root_str,
                ScanOptions {
                    worker_threads: 4,
                    emit_progressive_snapshots: false,
                    ..Default::default()
                },
            )
            .expect("sync tree");

            let slot = Arc::new(StorageScanDeliverySlot::new());
            slot.begin_scan(1);
            let wakes = Arc::new(AtomicUsize::new(0));
            let peak_pending = Arc::new(AtomicUsize::new(0));
            let scanner = ParallelStorageScanner::new();

            let s_cb = Arc::clone(&slot);
            let w_cb = Arc::clone(&wakes);
            let pp_cb = Arc::clone(&peak_pending);
            assert!(scanner.start_scan_events(
                &root_str,
                Some(Box::new(move |ev| {
                    let _ = s_cb.publish(1, "scope", ev, || {
                        w_cb.fetch_add(1, Ordering::AcqRel);
                        true
                    });
                    pp_cb.fetch_max(s_cb.pending_tree_count(), Ordering::Relaxed);
                })),
                ScanOptions {
                    worker_threads: 4,
                    progress_interval_ms: 10,
                    snapshot_interval_ms: 15,
                    use_allocated_for_order: false,
                    emit_progressive_snapshots: true,
                },
            ));
            // UI pump stays completely paused until scan finishes -> bounded backlog <= 1 tree!
            scanner.wait();
            assert!(peak_pending.load(Ordering::Relaxed) <= 1);
            assert_eq!(wakes.load(Ordering::Acquire), 1);

            let pending = slot.take_pending().expect("terminal delivery");
            assert_eq!(pending.terminal, Some(ScanTerminalState::Completed));
            let async_tree = pending.tree.expect("final async tree");
            assert!(async_tree.scan_complete);

            assert_eq!(async_tree.nodes.len(), sync_tree.nodes.len());
            assert_eq!(
                async_tree.nodes[0].file_count,
                sync_tree.nodes[0].file_count
            );
            assert_eq!(
                async_tree.nodes[0].folder_count,
                sync_tree.nodes[0].folder_count
            );
            assert_eq!(
                async_tree.nodes[0].logical_bytes,
                sync_tree.nodes[0].logical_bytes
            );
            assert_eq!(
                async_tree.extension_breakdown.len(),
                sync_tree.extension_breakdown.len()
            );
            assert_eq!(
                async_tree.top_largest_files.len(),
                sync_tree.top_largest_files.len()
            );
            assert_eq!(
                async_tree.top_largest_folders.len(),
                sync_tree.top_largest_folders.len()
            );
            let async_top_sizes: Vec<u64> = async_tree
                .top_largest_files
                .iter()
                .map(|&idx| async_tree.nodes[idx as usize].logical_bytes)
                .collect();
            let sync_top_sizes: Vec<u64> = sync_tree
                .top_largest_files
                .iter()
                .map(|&idx| sync_tree.nodes[idx as usize].logical_bytes)
                .collect();
            assert_eq!(async_top_sizes, sync_top_sizes);
        }
    }

    #[test]
    fn a4_fallback_second_page_error_marks_partial_while_keeping_usable_entries() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_IO_DEVICE};

        let make_raw = |name: &str, size: u64| FallbackRawEntry {
            name_w: name.encode_utf16().collect(),
            attrs: 0x80, // FILE_ATTRIBUTE_NORMAL
            reparse_tag: 0,
            logical_bytes: size,
            modified_time: 100,
        };

        // 1. Clean ERROR_NO_MORE_FILES after 3 entries -> NOT partial.
        let mut names_ok = Vec::new();
        let mut entries_ok = Vec::new();
        let mut partial_ok = false;
        let mut step_ok = 0usize;
        process_fallback_stream(
            &AtomicBool::new(false),
            &mut names_ok,
            &mut entries_ok,
            &mut partial_ok,
            || {
                step_ok += 1;
                match step_ok {
                    1 => Ok(Some(make_raw("a.txt", 100))),
                    2 => Ok(Some(make_raw("b.txt", 200))),
                    3 => Ok(Some(make_raw("c.txt", 300))),
                    _ => Err(ERROR_NO_MORE_FILES.0),
                }
            },
        );
        assert!(!partial_ok, "ERROR_NO_MORE_FILES must be a clean end");
        assert_eq!(entries_ok.len(), 3);
        // Fallback entries must have unknown allocation (measured=0) and uncertain identity.
        assert_eq!(entries_ok[0].allocated_bytes, 0);
        assert_eq!(entries_ok[0].flags & K_STORAGE_FLAG_ALLOCATED_KNOWN, 0);
        assert_ne!(entries_ok[0].flags & K_STORAGE_FLAG_IDENTITY_UNCERTAIN, 0);

        // 2. Page-2 error (ERROR_IO_DEVICE / ERROR_ACCESS_DENIED) -> keeps all 3 usable entries AND marks partial!
        for err_code in [ERROR_IO_DEVICE.0, ERROR_ACCESS_DENIED.0] {
            let mut names = Vec::new();
            let mut entries = Vec::new();
            let mut partial = false;
            let mut step = 0usize;
            process_fallback_stream(
                &AtomicBool::new(false),
                &mut names,
                &mut entries,
                &mut partial,
                || {
                    step += 1;
                    match step {
                        1 => Ok(Some(make_raw("keep1.txt", 1000))),
                        2 => Ok(Some(make_raw("keep2.txt", 2000))),
                        3 => Ok(Some(make_raw("keep3.txt", 3000))),
                        _ => Err(err_code),
                    }
                },
            );
            assert!(
                partial,
                "mid-enumeration error {err_code} must mark directory partial"
            );
            assert_eq!(
                entries.len(),
                3,
                "usable entries before error must be preserved"
            );
        }
    }

    #[test]
    fn a4_a5_a6_both_views_report_partial_estimated_known_zero_and_shared_aliases() {
        use crate::features::{DiskMapView, StorageAnalysisView};
        use crate::shell_bridge::{DiskMapHost, StorageAnalysisHost};
        use ff_ui_core::storage::{
            AllocationCoverage, K_STORAGE_CATEGORY_DOCUMENTS, ScanCoverageStatus,
        };

        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Scope".to_owned();
        tree.scan_complete = true;
        let (r0, rl0) = tree.append_name("Scope");
        let (da, dal) = tree.append_name("alpha");
        let (db, dbl) = tree.append_name("beta");
        let (dd, ddl) = tree.append_name("denied");
        let (de, del) = tree.append_name("empty");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 4,
            name_offset: r0,
            name_len: rl0,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: 5,
            child_count: 2,
            name_offset: da,
            name_len: dal,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: 7,
            child_count: 2,
            name_offset: db,
            name_len: dbl,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: dd,
            name_len: ddl,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_PARTIAL,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: de,
            name_len: del,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });

        let ext_txt = tree.intern_extension(".txt");
        let (f0, f0l) = tree.append_name("zero.txt");
        let (f1, f1l) = tree.append_name("shared.txt");
        let (f2, f2l) = tree.append_name("shared_alias.txt");
        let (f3, f3l) = tree.append_name("unknown.txt");
        // 5: zero.txt (known zero)
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: f0,
            name_len: f0l,
            ext_id: ext_txt,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 2048,
            allocated_bytes: 0,
            ..Default::default()
        });
        // 6: shared.txt (charged owner)
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: f1,
            name_len: f1l,
            ext_id: ext_txt,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 65_536,
            allocated_bytes: 65_536,
            ..Default::default()
        });
        // 7: shared_alias.txt (non-charged alias)
        tree.nodes.push(StorageNode {
            parent_idx: 2,
            name_offset: f2,
            name_len: f2l,
            ext_id: ext_txt,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 65_536,
            allocated_bytes: 65_536,
            ..Default::default()
        });
        // 8: unknown.txt (unknown allocation)
        tree.nodes.push(StorageNode {
            parent_idx: 2,
            name_offset: f3,
            name_len: f3l,
            ext_id: ext_txt,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: 0,
            logical_bytes: 16_384,
            allocated_bytes: 0,
            ..Default::default()
        });

        let shared_id = StorageFileIdentity {
            volume_id: 7,
            file_id_low: 9001,
            file_id_high: 0,
        };
        tree.register_file_identity(6, shared_id);
        tree.register_file_identity(7, shared_id);
        tree.finalize_rollups_at(false, 134_100_000_000_000_000);

        assert_eq!(tree.root_allocation_coverage(), AllocationCoverage::Partial);
        let arc_tree = Arc::new(tree);

        let mut disk_map = DiskMapView::new();
        let mut analysis = StorageAnalysisView::new();
        disk_map.set_use_allocated(true);
        analysis.set_use_allocated(true);
        disk_map.set_tree(Some(Arc::clone(&arc_tree)));
        analysis.set_tree(Some(Arc::clone(&arc_tree)));

        // Both views report partial coverage, estimated allocation, and shared link dedup.
        for summary in [disk_map.coverage_summary(), analysis.coverage_summary()] {
            assert!(summary.contains("Partial"), "summary={summary}");
            assert!(
                summary.contains("Estimated allocation"),
                "summary={summary}"
            );
            assert!(summary.contains("1 shared link"), "summary={summary}");
        }
        assert!(analysis.kpi_total_scanned_label().contains("partial"));
        assert!(analysis.kpi_on_disk_label().contains("est."));

        let zero_idx = (1..arc_tree.nodes.len() as u32)
            .find(|&i| arc_tree.name_of(i) == "zero.txt")
            .unwrap();
        let alias_idx = (1..arc_tree.nodes.len() as u32)
            .find(|&i| arc_tree.name_of(i) == "shared_alias.txt")
            .unwrap();
        let unk_idx = (1..arc_tree.nodes.len() as u32)
            .find(|&i| arc_tree.name_of(i) == "unknown.txt")
            .unwrap();
        assert_eq!(
            disk_map.format_row_on_disk_label(zero_idx).as_deref(),
            Some("0 B")
        );
        assert_eq!(
            disk_map.format_row_on_disk_label(alias_idx).as_deref(),
            Some("0 B (shared)")
        );
        assert!(
            disk_map
                .format_row_on_disk_label(unk_idx)
                .unwrap()
                .contains("est.")
        );

        // Marking failed/cancelled updates both views' coverage summary visibly.
        disk_map.mark_incomplete(ScanCoverageStatus::Failed);
        analysis.mark_incomplete(ScanCoverageStatus::Failed);
        assert!(disk_map.coverage_summary().contains("Failed (incomplete)"));
        assert!(analysis.coverage_summary().contains("Failed (incomplete)"));
    }

    #[test]
    fn a6_unsupported_identity_and_fallback_modes_scan_cleanly_and_mark_estimate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        std::fs::write(&a, vec![0x42u8; 32_768]).expect("write a");
        std::fs::hard_link(&a, &b).expect("hard_link");
        let root_str = dir.path().to_string_lossy().into_owned();

        // 1. Default FileIdExtdDirectoryInfo: exact deduplicated physical size (32 KiB, NOT 64 KiB).
        let exact = ParallelStorageScanner::scan_sync(&root_str, ScanOptions::default())
            .expect("exact scan");
        assert!(exact.is_listing_complete());
        assert!(!exact.identity_uncertain);
        assert_eq!(exact.nodes[0].file_count, 2);
        assert_eq!(exact.nodes[0].logical_bytes, 65_536);
        assert_eq!(exact.nodes[0].allocated_bytes, 32_768);
        assert_eq!(exact.shared_alias_count, 1);

        // 2. Simulate provider without FileId (`FileFullDirectoryInfo` mode): stays usable, marks estimate!
        let run_with_mode = |mode: u8| -> Arc<StorageTree> {
            let setup = build_session_and_workers(
                normalize_scan_root(&root_str),
                None,
                ScanOptions {
                    worker_threads: 1,
                    emit_progressive_snapshots: false,
                    ..Default::default()
                },
                None,
                None,
            )
            .expect("setup");
            setup.session.dir_info_mode.store(mode, Ordering::Release);
            let mut buf = vec![0u64; K_ENUM_BUFFER_U64_LEN];
            worker_loop(
                Arc::clone(&setup.session),
                0,
                setup.workers.into_iter().next().unwrap(),
                setup.stealers,
                &mut buf,
            );
            setup.session.build_tree_snapshot(true).expect("snapshot")
        };

        let no_id_tree = run_with_mode(K_DIR_INFO_MODE_FULL);
        assert!(no_id_tree.is_listing_complete());
        assert!(no_id_tree.identity_uncertain);
        assert!(!no_id_tree.nodes[0].is_physical_total_exact());
        assert_eq!(no_id_tree.nodes[0].file_count, 2);

        let fallback_tree = run_with_mode(K_DIR_INFO_MODE_FALLBACK);
        assert!(fallback_tree.is_listing_complete());
        assert!(fallback_tree.identity_uncertain);
        assert_eq!(
            fallback_tree.root_allocation_coverage(),
            ff_ui_core::storage::AllocationCoverage::Unknown
        );
        assert_eq!(fallback_tree.nodes[0].allocated_bytes, 0);
        assert_eq!(fallback_tree.nodes[0].estimated_allocated_bytes, 65_536);
    }

    #[test]
    fn u4_failed_final_wake_drops_abandoned_tree_and_settles_both_views_via_polling() {
        use crate::features::{DiskMapView, StorageAnalysisView};
        use crate::shell_bridge::{DiskMapHost, StorageAnalysisHost};
        use std::sync::atomic::AtomicUsize;

        let make_tree = |complete: bool, files: u32| -> Arc<StorageTree> {
            let mut t = StorageTree::new();
            t.root_path = r"C:\U4".to_owned();
            let (off, len) = t.append_name("U4");
            t.nodes.push(StorageNode {
                parent_idx: u32::MAX,
                name_offset: off,
                name_len: len,
                flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                file_count: files,
                ..Default::default()
            });
            t.scan_complete = complete;
            t.coverage_status = if complete {
                ScanCoverageStatus::Complete
            } else {
                ScanCoverageStatus::InProgress
            };
            t.is_partial = !complete;
            Arc::new(t)
        };

        let slot = StorageScanDeliverySlot::new();
        slot.begin_scan(1);
        let mut disk_map = DiskMapView::new();
        let mut analysis = StorageAnalysisView::new();
        disk_map.set_scan_progress(true, 10, 1, 1000);
        analysis.set_scan_progress(true, 10, 1, 1000);

        // 1. Progressive snapshot delivered normally.
        let prog = make_tree(false, 10);
        assert!(slot.publish(
            1,
            r"c:\u4",
            ScanEvent::Progress {
                files: 10,
                folders: 1,
                bytes: 1000,
                tree: Some(prog),
            },
            || true,
        ));
        let u1 = slot.take_pending().expect("progressive update");
        disk_map.set_tree(u1.tree.clone());
        analysis.set_tree(u1.tree);
        assert!(disk_map.is_scanning());
        assert!(analysis.is_scanning());

        // 2. Final wake fails (after bounded retries): heavy final tree MUST be dropped
        //    immediately, while tree-free terminal fallback remains for UI polling recovery.
        let attempts = AtomicUsize::new(0);
        let final_tree = make_tree(true, 42);
        let weak_final = Arc::downgrade(&final_tree);
        assert!(!slot.publish(
            1,
            r"c:\u4",
            ScanEvent::Finished {
                state: ScanTerminalState::Completed,
                files: 42,
                folders: 3,
                bytes: 4200,
                tree: Some(final_tree),
            },
            || {
                attempts.fetch_add(1, Ordering::Relaxed);
                false
            },
        ));
        assert_eq!(
            attempts.load(Ordering::Relaxed),
            K_MAX_TERMINAL_WAKE_RETRIES
        );
        assert!(
            weak_final.upgrade().is_none(),
            "abandoned final tree must be dropped immediately on failed wake"
        );
        assert_eq!(slot.pending_tree_count(), 0);
        assert!(slot.has_terminal_fallback());
        assert!(slot.has_pending_update());

        // 3. UI polling fallback recovers terminal outcome, exits scanning, and marks incomplete!
        let recovered = slot.take_pending().expect("recovered terminal outcome");
        assert_eq!(recovered.terminal, Some(ScanTerminalState::Completed));
        assert!(recovered.tree.is_none());
        assert!(recovered.final_tree_dropped);
        assert!(!slot.has_pending_update());

        disk_map.set_scan_progress(false, recovered.files, recovered.folders, recovered.bytes);
        analysis.set_scan_progress(false, recovered.files, recovered.folders, recovered.bytes);
        disk_map.mark_incomplete(ScanCoverageStatus::Partial);
        analysis.mark_incomplete(ScanCoverageStatus::Partial);
        assert!(!disk_map.is_scanning());
        assert!(!analysis.is_scanning());
        assert!(disk_map.coverage_summary().contains("Partial"));
        assert!(analysis.coverage_summary().contains("Partial"));

        // 4. Starting a new scan closes old fallback cleanly.
        assert!(!slot.publish(
            1,
            r"c:\u4",
            ScanEvent::Finished {
                state: ScanTerminalState::Failed,
                files: 1,
                folders: 0,
                bytes: 10,
                tree: None,
            },
            || false,
        ));
        assert!(slot.has_terminal_fallback());
        slot.begin_scan(2);
        assert!(!slot.has_terminal_fallback());
        assert!(slot.take_pending().is_none());
    }

    #[test]
    fn u5_late_cancel_during_final_rollup_and_stuck_driver_bounded_replacement() {
        use std::sync::Barrier;

        let dir_a = tempfile::tempdir().expect("dir_a");
        let dir_b = tempfile::tempdir().expect("dir_b");
        for i in 0..16 {
            std::fs::write(dir_a.path().join(format!("a_{i:02}.txt")), b"alpha").expect("write a");
            std::fs::write(dir_b.path().join(format!("b_{i:02}.txt")), b"beta").expect("write b");
        }
        let root_a = dir_a.path().to_string_lossy().into_owned();
        let root_b = dir_b.path().to_string_lossy().into_owned();

        // 1. Pause scan A inside final rollup, replace with scan B -> replacement returns
        //    immediately, scan A settles Cancelled (NEVER Completed!), scan B completes!
        let pool = ScannerWorkerPool::with_spawner(8, default_thread_spawner());
        let scanner = ParallelStorageScanner::with_pool_and_coord_spawner(
            Arc::clone(&pool),
            default_thread_spawner(),
        );
        let entered_rollup = Arc::new(Barrier::new(2));
        let release_rollup = Arc::new(Barrier::new(2));
        let er_c = Arc::clone(&entered_rollup);
        let rr_c = Arc::clone(&release_rollup);

        let a_terminal = Arc::new(Mutex::new(None));
        let a_term_c = Arc::clone(&a_terminal);
        assert!(scanner.start_scan_internal(
            &root_a,
            Some(Box::new(move |ev| {
                if let ScanEvent::Finished { state, tree, .. } = ev {
                    assert!(
                        tree.is_none(),
                        "late-cancelled scan must never emit a final tree"
                    );
                    *a_term_c.lock() = Some(state);
                }
            })),
            ScanOptions {
                worker_threads: 2,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
            None,
            Some(Arc::new(move || {
                er_c.wait();
                rr_c.wait();
            })),
        ));
        entered_rollup.wait();

        let b_done = Arc::new(Mutex::new(None));
        let b_done_c = Arc::clone(&b_done);
        let replace_t0 = Instant::now();
        assert!(scanner.start_scan_events(
            &root_b,
            Some(Box::new(move |ev| {
                if let ScanEvent::Finished { state, tree, .. } = ev {
                    *b_done_c.lock() = Some((state, tree.map(|t| t.root_path.clone())));
                }
            })),
            ScanOptions {
                worker_threads: 2,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
        ));
        let replace_elapsed = replace_t0.elapsed();
        assert!(
            replace_elapsed < Duration::from_millis(200),
            "foreground replacement must not join blocked rollup (took {replace_elapsed:?})"
        );
        release_rollup.wait();
        scanner.wait();

        let deadline = Instant::now() + Duration::from_secs(3);
        while a_terminal.lock().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            *a_terminal.lock(),
            Some(ScanTerminalState::Cancelled),
            "late cancellation during final rollup must settle Cancelled, never Completed"
        );
        assert_eq!(
            *b_done.lock(),
            Some((
                ScanTerminalState::Completed,
                Some(normalize_scan_root(&root_b))
            ))
        );

        // 2. Stuck-provider fixture ignoring cancellation: launching > K_MAX_RETIRED_SCANS
        //    replacements stays non-blocking, caps retired jobs <= K_MAX_RETIRED_SCANS,
        //    coalesces excess replacements, and runs the final scope once a slot frees!
        let unblock = Arc::new((Mutex::new(false), Condvar::new()));
        let entered_stuck = Arc::new(AtomicU32::new(0));
        let make_stuck_hook = || -> ScanDirFaultHook {
            let u = Arc::clone(&unblock);
            let c = Arc::clone(&entered_stuck);
            Arc::new(move |_path| {
                c.fetch_add(1, Ordering::AcqRel);
                let mut g = u.0.lock();
                while !*g {
                    u.1.wait(&mut g);
                }
            })
        };

        for i in 0..K_MAX_RETIRED_SCANS {
            let t0 = Instant::now();
            assert!(scanner.start_scan_internal(
                &root_a,
                None,
                ScanOptions {
                    worker_threads: 1,
                    emit_progressive_snapshots: false,
                    ..Default::default()
                },
                Some(make_stuck_hook()),
                None,
            ));
            assert!(t0.elapsed() < Duration::from_millis(200));
            // Wait for scan `i` to actually enter its blocked read before replacing it.
            let wait_i = Instant::now() + Duration::from_secs(3);
            while (entered_stuck.load(Ordering::Acquire) as usize) <= i && Instant::now() < wait_i {
                thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(
            entered_stuck.load(Ordering::Acquire) as usize,
            K_MAX_RETIRED_SCANS
        );

        // Now trigger two more rapid replacements (exceeding cap): both return immediately,
        // retired count stays bounded, and only the LAST replacement runs after unblock!
        let skipped_ran = Arc::new(AtomicBool::new(false));
        let skipped_c = Arc::clone(&skipped_ran);
        assert!(scanner.start_scan_events(
            &root_a,
            Some(Box::new(move |_| {
                skipped_c.store(true, Ordering::Release);
            })),
            ScanOptions {
                worker_threads: 1,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
        ));
        let final_winner = Arc::new(Mutex::new(None));
        let fw_c = Arc::clone(&final_winner);
        let t_pending = Instant::now();
        assert!(scanner.start_scan_events(
            &root_b,
            Some(Box::new(move |ev| {
                if let ScanEvent::Finished { state, tree, .. } = ev {
                    *fw_c.lock() = Some((state, tree.map(|t| t.nodes[0].file_count)));
                }
            })),
            ScanOptions {
                worker_threads: 1,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
        ));
        assert!(t_pending.elapsed() < Duration::from_millis(200));
        assert!(scanner.retired_scan_count() <= K_MAX_RETIRED_SCANS);
        assert!(scanner.has_pending_replacement());

        // Release stuck workers -> pending final replacement launches and completes cleanly!
        {
            let mut g = unblock.0.lock();
            *g = true;
            unblock.1.notify_all();
        }
        scanner.wait();
        assert!(
            !skipped_ran.load(Ordering::Acquire),
            "superseded pending replacement must never execute"
        );
        assert_eq!(
            *final_winner.lock(),
            Some((ScanTerminalState::Completed, Some(16)))
        );
        drop(scanner);
        pool.shutdown_and_join();
    }

    #[test]
    fn a_queued_scan_that_cannot_start_reports_its_failure() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        // Keeps every coordinator from starting its work until the test drops the sender.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let spawned = std::sync::atomic::AtomicUsize::new(0);
        let spawn = default_thread_spawner();
        let pool = ScannerWorkerPool::with_spawner(1, default_thread_spawner());
        let scanner = ParallelStorageScanner::with_pool_and_coord_spawner(
            Arc::clone(&pool),
            Arc::new(move |name, body| {
                if spawned.fetch_add(1, Ordering::AcqRel) < K_MAX_RETIRED_SCANS {
                    let gate = Arc::clone(&release_rx);
                    spawn(
                        name,
                        Box::new(move || {
                            let _ = gate.lock().recv();
                            body();
                        }),
                    )
                } else {
                    Err(io::Error::other("no more threads"))
                }
            }),
        );
        for _ in 0..K_MAX_RETIRED_SCANS {
            assert!(scanner.start_scan(&root, None, ScanOptions::default()));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        // Accepted, but only queued: too many scans are winding down.
        assert!(scanner.start_scan_events(
            &root,
            Some(Box::new(move |event| {
                let _ = tx.lock().send(event);
            })),
            ScanOptions::default(),
        ));
        assert!(scanner.has_pending_replacement());
        drop(release_tx);
        let event = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the queued scan must end");
        assert!(matches!(
            event,
            ScanEvent::Finished {
                state: ScanTerminalState::Failed,
                ..
            }
        ));
        drop(scanner);
        pool.shutdown_and_join();
    }

    #[test]
    fn cloud_folders_are_scanned_and_links_are_not() {
        let listed = |attrs: u32, tag: u32| {
            let (mut names, mut entries) = (Vec::new(), Vec::new());
            let name: Vec<u16> = "Folder".encode_utf16().collect();
            push_scanned_dir_entry(
                &name,
                attrs,
                tag,
                0,
                0,
                1,
                1,
                1,
                0,
                false,
                &mut names,
                &mut entries,
            );
            let mut raw = Some(FallbackRawEntry {
                name_w: name,
                attrs,
                reparse_tag: tag,
                logical_bytes: 0,
                modified_time: 1,
            });
            process_fallback_stream(
                &AtomicBool::new(false),
                &mut names,
                &mut entries,
                &mut false,
                || Ok(raw.take()),
            );
            entries.len()
        };
        let folder = FILE_ATTRIBUTE_DIRECTORY.0;
        let reparse = folder | FILE_ATTRIBUTE_REPARSE_POINT.0;
        assert_eq!(listed(folder, 0), 2);
        assert_eq!(listed(reparse, 0x9000_601A), 2, "OneDrive folder");
        assert_eq!(listed(reparse, 0xA000_0003), 0, "junction");
        assert_eq!(listed(reparse, 0xA000_000C), 0, "symbolic link");
    }
}
