//! Bounded per-pane local fallback search coordinator with top-K ordering,
//! pre-cap visibility filtering, mid-directory cancellation, and single-slot
//! coalesced progressive delivery bound to the active request (Q1/Q3-Q9).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hasher};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrd};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, SnapshotDirectory, SnapshotDirectoryEntry,
};
use ff_search::needle::is_ascii_u16;
use ff_search::query::{Candidate, CandidateView, FilterRegistry, Query, parse_query};
use ff_ui_core::explorer_types::{ExplorerFileItem, ExplorerSortField, SearchMatchTier};
use ff_ui_win32::util::from_wide;
use parking_lot::{Condvar, Mutex};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
};

use super::engine_client::{EngineClient, SnapshotReadResult};
use super::file_list_view::{ListSortOrder, SortRowRef};
use super::folder_worker::DirectoryEnumeratorFn;
use super::helpers::{
    describe_type_label, extract_extension_lower, is_directory_on_disk, join_path,
    normalize_folder_path, snapshot_entry_to_explorer_item,
};

const K_MAX_VISITED_ENTRIES: usize = 25_000;
const K_DEFAULT_MAX_RESULTS: usize = 500;
const K_TIME_BUDGET: Duration = Duration::from_millis(1400);
const K_PROGRESS_INTERVAL: Duration = Duration::from_millis(120);
const K_CANCEL_CHECK_STRIDE: usize = 256;
/// Upper bound on path bytes held for directories that are still waiting to be read.
const K_MAX_QUEUED_PATH_BYTES: usize = 4 * 1024 * 1024;

/// Streams one directory in batches. The consumer returns `Break` to stop early.
pub type DirectoryStreamFn = Arc<
    dyn Fn(
            &str,
            &mut dyn FnMut(&[SnapshotDirectoryEntry]) -> ControlFlow<()>,
        ) -> Option<DirectoryEnumerationStatus>
        + Send
        + Sync,
>;
pub type LocalSearchClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Work and scratch budget of one local fallback search. Cached and live candidates
/// draw from the same entry and time allowance (Q9).
#[derive(Debug, Clone, Copy)]
pub struct LocalSearchLimits {
    pub max_visited_entries: usize,
    pub time_budget: Duration,
    pub progress_interval: Duration,
    pub max_queued_path_bytes: usize,
}

impl Default for LocalSearchLimits {
    fn default() -> Self {
        Self {
            max_visited_entries: K_MAX_VISITED_ENTRIES,
            time_budget: K_TIME_BUDGET,
            progress_interval: K_PROGRESS_INTERVAL,
            max_queued_path_bytes: K_MAX_QUEUED_PATH_BYTES,
        }
    }
}

#[derive(Clone)]
pub struct LocalSearchConfig {
    pub limits: LocalSearchLimits,
    pub clock: LocalSearchClock,
}

impl Default for LocalSearchConfig {
    fn default() -> Self {
        Self {
            limits: LocalSearchLimits::default(),
            clock: Arc::new(Instant::now),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalSearchWorkStats {
    pub finished_jobs: usize,
    /// Cached and live entries examined by the largest single search.
    pub peak_visited_entries: usize,
    /// Largest deduplication and pending-directory scratch held by one search.
    pub peak_scratch_bytes: usize,
}

#[derive(Default)]
struct LocalSearchWorkCounters {
    finished_jobs: AtomicUsize,
    peak_visited_entries: AtomicUsize,
    peak_scratch_bytes: AtomicUsize,
}

#[derive(Clone)]
pub struct LocalSearchRequest {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub effective_query: String,
    pub trimmed_query: String,
    pub scope_path: String,
    pub everywhere: bool,
    /// `false` restricts a scoped search to the folder itself (Q7).
    pub recursive: bool,
    pub show_hidden: bool,
    pub sort_field: ExplorerSortField,
    pub sort_ascending: bool,
    pub folders_first: bool,
    pub natural_sort: bool,
    pub max_results: usize,
    pub snapshot: Option<Arc<SnapshotReadResult>>,
    pub drive_roots: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LocalSearchUpdate {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub generation: u64,
    pub sort_field: ExplorerSortField,
    pub sort_ascending: bool,
    pub show_hidden: bool,
    pub items: Vec<ExplorerFileItem>,
    /// More rows matched than the result cap allows.
    pub truncated: bool,
    /// Part of the requested scope was not examined, so matches may be missing.
    pub coverage_limited: bool,
    pub elapsed_ms: f64,
    pub final_batch: bool,
    pub failed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalSearchDeliveryStats {
    pub published_updates: usize,
    pub coalesced_overwrites: usize,
    pub peak_queued_batches: usize,
    pub peak_queued_bytes: usize,
}

#[derive(Default)]
struct PaneDelivery {
    /// The only `(pane_epoch, generation)` allowed to write to this pane.
    active: Option<(u64, u64)>,
    /// Set once the active request has published its terminal update.
    settled: bool,
    pending: Option<LocalSearchUpdate>,
}

/// One replaceable delivery slot per pane so a slow or paused UI message pump
/// never accumulates unbounded search result clones, while guaranteeing that
/// the latest terminal result (`final_batch` or `failed`) is always delivered (Q4).
///
/// Every write is checked against the active request inside the slot lock, so a writer
/// that was paused after its last cancellation check cannot replace its successor (Q5).
/// A failed wake leaves the update in the slot; the shell polls while a search is
/// outstanding and collects it from there (Q6).
pub struct LocalSearchDeliverySlot {
    slots: [Mutex<PaneDelivery>; 2],
    woken: [AtomicBool; 2],
    destroyed: AtomicBool,
    published_updates: AtomicUsize,
    coalesced_overwrites: AtomicUsize,
    peak_queued_batches: AtomicUsize,
    peak_queued_bytes: AtomicUsize,
    #[cfg(test)]
    before_publish: Mutex<Option<BeforePublishHook>>,
}

#[cfg(test)]
type BeforePublishHook = Arc<dyn Fn(&LocalSearchUpdate) + Send + Sync>;

impl Default for LocalSearchDeliverySlot {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalSearchDeliverySlot {
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: [
                Mutex::new(PaneDelivery::default()),
                Mutex::new(PaneDelivery::default()),
            ],
            woken: [AtomicBool::new(false), AtomicBool::new(false)],
            destroyed: AtomicBool::new(false),
            published_updates: AtomicUsize::new(0),
            coalesced_overwrites: AtomicUsize::new(0),
            peak_queued_batches: AtomicUsize::new(0),
            peak_queued_bytes: AtomicUsize::new(0),
            #[cfg(test)]
            before_publish: Mutex::new(None),
        }
    }

    /// Makes `(pane_epoch, generation)` the only writer accepted for `pane_idx` and
    /// discards whatever the previous request left behind.
    pub fn bind_pane(&self, pane_idx: usize, pane_epoch: u64, generation: u64) {
        let idx = pane_idx.min(1);
        let mut slot = self.slots[idx].lock();
        *slot = PaneDelivery {
            active: (!self.destroyed.load(AtomicOrd::Acquire)).then_some((pane_epoch, generation)),
            settled: false,
            pending: None,
        };
        self.woken[idx].store(false, AtomicOrd::Release);
    }

    /// Stores `update` if its request still owns the pane. Returns whether it was
    /// accepted; an accepted update stays collectable even when `wake_ui` fails.
    pub fn publish<F>(&self, update: LocalSearchUpdate, wake_ui: F) -> bool
    where
        F: FnOnce(usize) -> bool,
    {
        #[cfg(test)]
        {
            let hook = self.before_publish.lock().clone();
            if let Some(hook) = hook {
                hook(&update);
            }
        }
        let idx = update.pane_idx.min(1);
        let is_terminal = update.final_batch || update.failed;
        let approx_bytes = estimate_update_bytes(&update);

        let should_wake = {
            let mut slot = self.slots[idx].lock();
            if self.destroyed.load(AtomicOrd::Acquire)
                || slot.active != Some((update.pane_epoch, update.generation))
                || slot.settled
            {
                return false;
            }
            self.published_updates.fetch_add(1, AtomicOrd::Relaxed);
            slot.settled = is_terminal;
            if slot.pending.replace(update).is_some() {
                self.coalesced_overwrites.fetch_add(1, AtomicOrd::Relaxed);
            }
            let queued_batches = 1 + usize::from(
                self.slots[idx ^ 1]
                    .try_lock()
                    .is_some_and(|other| other.pending.is_some()),
            );
            self.peak_queued_batches
                .fetch_max(queued_batches, AtomicOrd::Relaxed);
            self.peak_queued_bytes
                .fetch_max(approx_bytes, AtomicOrd::Relaxed);
            !self.woken[idx].swap(true, AtomicOrd::AcqRel) || is_terminal
        };

        if should_wake && !wake_ui(idx) {
            self.woken[idx].store(false, AtomicOrd::Release);
        }
        true
    }

    pub fn take_pending(&self, pane_idx: usize) -> Option<LocalSearchUpdate> {
        let idx = pane_idx.min(1);
        let mut slot = self.slots[idx].lock();
        self.woken[idx].store(false, AtomicOrd::Release);
        slot.pending.take()
    }

    pub fn clear_pane(&self, pane_idx: usize) {
        let idx = pane_idx.min(1);
        let mut slot = self.slots[idx].lock();
        *slot = PaneDelivery::default();
        self.woken[idx].store(false, AtomicOrd::Release);
    }

    pub fn destroy(&self) {
        self.destroyed.store(true, AtomicOrd::Release);
        self.clear_pane(0);
        self.clear_pane(1);
    }

    #[must_use]
    pub fn stats(&self) -> LocalSearchDeliveryStats {
        LocalSearchDeliveryStats {
            published_updates: self.published_updates.load(AtomicOrd::Relaxed),
            coalesced_overwrites: self.coalesced_overwrites.load(AtomicOrd::Relaxed),
            peak_queued_batches: self.peak_queued_batches.load(AtomicOrd::Relaxed),
            peak_queued_bytes: self.peak_queued_bytes.load(AtomicOrd::Relaxed),
        }
    }

    #[cfg(test)]
    fn peek(&self, pane_idx: usize) -> Option<(u64, bool)> {
        self.slots[pane_idx]
            .lock()
            .pending
            .as_ref()
            .map(|u| (u.generation, u.final_batch || u.failed))
    }

    #[cfg(test)]
    fn set_before_publish(&self, hook: BeforePublishHook) {
        *self.before_publish.lock() = Some(hook);
    }
}

fn estimate_update_bytes(u: &LocalSearchUpdate) -> usize {
    u.items.len() * std::mem::size_of::<ExplorerFileItem>()
        + u.items
            .iter()
            .map(|it| {
                it.name.len() + it.full_path.len() + it.parent_path.len() + it.type_label.len()
            })
            .sum::<usize>()
}

/// A retained hit ordered by the list's own comparison contract, then by discovery
/// order so equal rows agree with a stable sort of every match (Q8).
#[derive(Clone)]
struct RankedHit {
    item: ExplorerFileItem,
    order: ListSortOrder,
    tie_seq: u64,
}

impl PartialEq for RankedHit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for RankedHit {}

/// Max-heap ordering: the WORST item among the retained top-K sits at the heap root so
/// admitting a better item replaces the root in O(log K) without keeping >K items in memory.
impl Ord for RankedHit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order
            .compare(
                &SortRowRef::from(&self.item),
                &SortRowRef::from(&other.item),
            )
            .then_with(|| self.tie_seq.cmp(&other.tie_seq))
    }
}
impl PartialOrd for RankedHit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct TopKMatches {
    heap: BinaryHeap<RankedHit>,
    order: ListSortOrder,
    limit: usize,
    total_matched: usize,
    next_seq: u64,
    dirty: bool,
}

impl TopKMatches {
    fn new(limit: usize, order: ListSortOrder) -> Self {
        let cap = limit.max(1);
        Self {
            heap: BinaryHeap::with_capacity(cap + 1),
            order,
            limit: cap,
            total_matched: 0,
            next_seq: 0,
            dirty: false,
        }
    }

    /// Counts one match and builds its row only if it makes the current page. A tie
    /// with the worst retained row loses because it was discovered later.
    fn offer(&mut self, key: &SortRowRef<'_>, build: impl FnOnce() -> ExplorerFileItem) {
        self.total_matched += 1;
        let tie_seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.heap.len() >= self.limit {
            let admits = self.heap.peek().is_some_and(|worst| {
                self.order.compare(key, &SortRowRef::from(&worst.item)) == Ordering::Less
            });
            if !admits {
                return;
            }
            self.heap.pop();
        }
        self.heap.push(RankedHit {
            item: build(),
            order: self.order,
            tie_seq,
        });
        self.dirty = true;
    }

    fn snapshot_sorted(&self) -> Vec<ExplorerFileItem> {
        let mut refs: Vec<&RankedHit> = self.heap.iter().collect();
        refs.sort_unstable();
        refs.into_iter().map(|h| h.item.clone()).collect()
    }

    fn into_sorted(self) -> Vec<ExplorerFileItem> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|h| h.item)
            .collect()
    }

    fn truncated(&self) -> bool {
        self.total_matched > self.limit
    }
}

struct QueuedLocalSearch {
    generation: u64,
    request: LocalSearchRequest,
}

struct CoordinatorQueueState {
    pending: [Option<QueuedLocalSearch>; 2],
    next_pane_rr: usize,
    shutdown: bool,
    live_workers: usize,
}

pub type LocalSearchWakeFn = Arc<dyn Fn(usize) -> bool + Send + Sync>;

/// Bounded 2-worker local fallback search coordinator with independent per-pane
/// lifetimes, single-slot coalescing, mid-directory cancellation, and explicit
/// failure delivery when no worker is available (Q1/Q4).
pub struct LocalSearchCoordinator {
    queue: Arc<(Mutex<CoordinatorQueueState>, Condvar)>,
    pane_gen: Arc<[AtomicU64; 2]>,
    delivery: Arc<LocalSearchDeliverySlot>,
    wake_ui: LocalSearchWakeFn,
    stopped: Arc<AtomicBool>,
    counters: Arc<LocalSearchWorkCounters>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl LocalSearchCoordinator {
    #[must_use]
    pub fn new(delivery: Arc<LocalSearchDeliverySlot>, wake_ui: LocalSearchWakeFn) -> Self {
        Self::with_config(
            delivery,
            wake_ui,
            Arc::new(|path, sink| {
                EngineClient::enum_directory_local_batched(path, &mut |batch| sink(batch))
            }),
            2,
            LocalSearchConfig::default(),
        )
    }

    /// Creates a coordinator with an injectable directory enumerator and worker count
    /// (`worker_count == 0` deterministically tests failed work admission).
    #[must_use]
    pub fn with_options(
        delivery: Arc<LocalSearchDeliverySlot>,
        wake_ui: LocalSearchWakeFn,
        enumerator: DirectoryEnumeratorFn,
        worker_count: usize,
    ) -> Self {
        Self::with_config(
            delivery,
            wake_ui,
            Arc::new(move |path, sink| {
                let dir = enumerator(path)?;
                for batch in dir.entries.chunks(K_CANCEL_CHECK_STRIDE) {
                    if sink(batch).is_break() {
                        break;
                    }
                }
                Some(dir.status)
            }),
            worker_count,
            LocalSearchConfig::default(),
        )
    }

    /// Creates a coordinator over a batched directory source with explicit budgets and
    /// clock.
    #[must_use]
    pub fn with_config(
        delivery: Arc<LocalSearchDeliverySlot>,
        wake_ui: LocalSearchWakeFn,
        source: DirectoryStreamFn,
        worker_count: usize,
        config: LocalSearchConfig,
    ) -> Self {
        let queue = Arc::new((
            Mutex::new(CoordinatorQueueState {
                pending: [None, None],
                next_pane_rr: 0,
                shutdown: false,
                live_workers: 0,
            }),
            Condvar::new(),
        ));
        let pane_gen = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let stopped = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(LocalSearchWorkCounters::default());
        let mut threads = Vec::with_capacity(worker_count.min(2));

        for worker_idx in 0..worker_count.min(2) {
            let q = Arc::clone(&queue);
            let worker = SearchWorker {
                pane_gen: Arc::clone(&pane_gen),
                delivery: Arc::clone(&delivery),
                wake_ui: Arc::clone(&wake_ui),
                stopped: Arc::clone(&stopped),
                source: Arc::clone(&source),
                config: config.clone(),
                counters: Arc::clone(&counters),
            };
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("ff-local-search-{worker_idx}"))
                .spawn(move || {
                    worker_loop(&q, &worker);
                })
            {
                queue.0.lock().live_workers += 1;
                threads.push(h);
            }
        }

        Self {
            queue,
            pane_gen,
            delivery,
            wake_ui,
            stopped,
            counters,
            threads: Mutex::new(threads),
        }
    }

    /// Submits a latest-request local fallback search for `req.pane_idx` without
    /// cancelling the other pane. Returns the per-pane generation token.
    /// If no worker thread is available (failed admission), immediately publishes a
    /// terminal `failed: true` update so the UI never stalls in a loading state.
    pub fn submit(&self, req: LocalSearchRequest) -> u64 {
        let idx = req.pane_idx.min(1);
        let generation = self.pane_gen[idx].fetch_add(1, AtomicOrd::AcqRel) + 1;
        self.delivery.bind_pane(idx, req.pane_epoch, generation);

        let admitted = {
            let (lock, cv) = &*self.queue;
            let mut st = lock.lock();
            if st.shutdown || st.live_workers == 0 {
                false
            } else {
                st.pending[idx] = Some(QueuedLocalSearch {
                    generation,
                    request: req.clone(),
                });
                cv.notify_one();
                true
            }
        };

        if !admitted {
            let wake = Arc::clone(&self.wake_ui);
            let _ = self.delivery.publish(
                LocalSearchUpdate {
                    pane_idx: idx,
                    pane_epoch: req.pane_epoch,
                    generation,
                    sort_field: req.sort_field,
                    sort_ascending: req.sort_ascending,
                    show_hidden: req.show_hidden,
                    items: Vec::new(),
                    truncated: false,
                    coverage_limited: true,
                    elapsed_ms: 0.0,
                    final_batch: true,
                    failed: true,
                },
                move |p| wake(p),
            );
        }

        generation
    }

    /// Cancels only `pane_idx`'s pending or active local fallback search.
    pub fn cancel_pane(&self, pane_idx: usize) -> u64 {
        let idx = pane_idx.min(1);
        let next_gen = self.pane_gen[idx].fetch_add(1, AtomicOrd::AcqRel) + 1;
        self.queue.0.lock().pending[idx] = None;
        self.delivery.clear_pane(idx);
        next_gen
    }

    #[must_use]
    pub fn live_worker_count(&self) -> usize {
        self.queue.0.lock().live_workers
    }

    #[must_use]
    pub fn work_stats(&self) -> LocalSearchWorkStats {
        LocalSearchWorkStats {
            finished_jobs: self.counters.finished_jobs.load(AtomicOrd::Acquire),
            peak_visited_entries: self.counters.peak_visited_entries.load(AtomicOrd::Relaxed),
            peak_scratch_bytes: self.counters.peak_scratch_bytes.load(AtomicOrd::Relaxed),
        }
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, AtomicOrd::Release);
        for idx in 0..2 {
            self.pane_gen[idx].fetch_add(1, AtomicOrd::AcqRel);
        }
        {
            let (lock, cv) = &*self.queue;
            let mut st = lock.lock();
            st.shutdown = true;
            st.pending = [None, None];
            cv.notify_all();
        }
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.threads.lock());
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for LocalSearchCoordinator {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct SearchWorker {
    pane_gen: Arc<[AtomicU64; 2]>,
    delivery: Arc<LocalSearchDeliverySlot>,
    wake_ui: LocalSearchWakeFn,
    stopped: Arc<AtomicBool>,
    source: DirectoryStreamFn,
    config: LocalSearchConfig,
    counters: Arc<LocalSearchWorkCounters>,
}

fn worker_loop(queue: &(Mutex<CoordinatorQueueState>, Condvar), worker: &SearchWorker) {
    let (lock, cv) = queue;
    loop {
        let job = {
            let mut st = lock.lock();
            loop {
                if st.shutdown {
                    st.live_workers = st.live_workers.saturating_sub(1);
                    return;
                }
                let start = st.next_pane_rr & 1;
                let picked = if let Some(j) = st.pending[start].take() {
                    st.next_pane_rr = start ^ 1;
                    Some(j)
                } else if let Some(j) = st.pending[start ^ 1].take() {
                    st.next_pane_rr = start;
                    Some(j)
                } else {
                    None
                };
                if let Some(j) = picked {
                    break j;
                }
                cv.wait(&mut st);
            }
        };

        let idx = job.request.pane_idx.min(1);
        let gen_id = job.generation;
        let is_cancelled = || {
            worker.stopped.load(AtomicOrd::Acquire)
                || worker.pane_gen[idx].load(AtomicOrd::Acquire) != gen_id
        };
        if !is_cancelled() {
            execute_local_search_job(&job.request, gen_id, worker, &is_cancelled);
        }
        worker
            .counters
            .finished_jobs
            .fetch_add(1, AtomicOrd::AcqRel);
    }
}

/// Why a search stopped before examining its whole scope.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Halt {
    Cancelled,
    Budget,
}

struct FallbackSearch<'a> {
    req: &'a LocalSearchRequest,
    generation: u64,
    worker: &'a SearchWorker,
    is_cancelled: &'a dyn Fn() -> bool,
    parsed: Query,
    query_lower: String,
    top_k: TopKMatches,
    started: Instant,
    last_post: Instant,
    visited: usize,
    coverage_limited: bool,
    /// Path bytes of directories waiting to be read.
    queued_path_bytes: usize,
    dedup_bytes: usize,
}

fn execute_local_search_job(
    req: &LocalSearchRequest,
    generation: u64,
    worker: &SearchWorker,
    is_cancelled: &dyn Fn() -> bool,
) {
    let started = (worker.config.clock)();
    let limit = if req.max_results == 0 {
        K_DEFAULT_MAX_RESULTS
    } else {
        req.max_results
    };
    let mut search = FallbackSearch {
        req,
        generation,
        worker,
        is_cancelled,
        parsed: parse_query(&req.effective_query, FilterRegistry::with_defaults()),
        query_lower: req.trimmed_query.to_lowercase(),
        top_k: TopKMatches::new(
            limit,
            ListSortOrder {
                field: req.sort_field,
                ascending: req.sort_ascending,
                folders_first: req.folders_first,
                natural_sort: req.natural_sort,
            },
        ),
        started,
        last_post: started,
        visited: 0,
        coverage_limited: false,
        queued_path_bytes: 0,
        dedup_bytes: 0,
    };
    let halted = search.run();
    worker
        .counters
        .peak_visited_entries
        .fetch_max(search.visited, AtomicOrd::Relaxed);
    if halted == Err(Halt::Cancelled) || is_cancelled() {
        return;
    }
    search.coverage_limited |= halted.is_err();
    search.publish_final();
}

impl FallbackSearch<'_> {
    fn everywhere(&self) -> bool {
        self.req.everywhere || self.req.scope_path.is_empty()
    }

    /// Cancellation and time are checked at every directory, batch and
    /// [`K_CANCEL_CHECK_STRIDE`] entries.
    fn checkpoint(&self) -> Result<(), Halt> {
        if (self.is_cancelled)() {
            return Err(Halt::Cancelled);
        }
        let elapsed = (self.worker.config.clock)().saturating_duration_since(self.started);
        if elapsed >= self.worker.config.limits.time_budget {
            return Err(Halt::Budget);
        }
        Ok(())
    }

    /// Charges one cached or live entry to the shared work budget.
    fn charge_entry(&mut self) -> Result<(), Halt> {
        if self.visited >= self.worker.config.limits.max_visited_entries {
            return Err(Halt::Budget);
        }
        self.visited += 1;
        if self.visited.is_multiple_of(K_CANCEL_CHECK_STRIDE) {
            self.checkpoint()?;
        }
        Ok(())
    }

    fn record_scratch(&self) {
        self.worker.counters.peak_scratch_bytes.fetch_max(
            self.queued_path_bytes + self.dedup_bytes,
            AtomicOrd::Relaxed,
        );
    }

    fn run(&mut self) -> Result<(), Halt> {
        // 1) Fast pass over cached snapshot directories when searching Everywhere.
        let req = self.req;
        let cached = req.snapshot.as_deref().filter(|_| self.everywhere());
        if let Some(snap) = cached {
            for (dir_u16, dir) in &snap.directories {
                self.checkpoint()?;
                let dir_str = from_wide(dir_u16);
                for entry in &dir.entries {
                    self.charge_entry()?;
                    self.offer_entry(&dir_str, entry);
                }
                self.publish_progress();
            }
        }

        // 2) Bounded BFS filesystem walk. Reaching this point means every cached
        // directory above was examined in full, so only entries of a live directory
        // that also exists in the snapshot can repeat.
        self.walk(cached)
    }

    fn walk(&mut self, cached: Option<&SnapshotReadResult>) -> Result<(), Halt> {
        let max_depth = if self.everywhere() {
            4usize
        } else if self.req.recursive {
            8usize
        } else {
            0usize
        };
        let mut queue: VecDeque<(String, usize)> = VecDeque::new();
        // Reparse points are never followed, so a directory can only be reached twice
        // when one starting point lies below another. Remembering the starting points is
        // enough to visit each directory once.
        let mut roots: HashSet<String> = HashSet::new();
        for (path, depth) in self.starting_points() {
            if roots.insert(path.to_lowercase()) {
                self.queued_path_bytes += path.len();
                queue.push_back((path, depth));
            }
        }

        let source = Arc::clone(&self.worker.source);
        while let Some((dir_path, depth)) = queue.pop_front() {
            self.checkpoint()?;
            self.queued_path_bytes = self.queued_path_bytes.saturating_sub(dir_path.len());
            let known = cached
                .and_then(|snap| snap.find_directory(&dir_path))
                .map(|dir| self.matched_cached_names(&dir_path, dir))
                .unwrap_or_default();

            let mut halted = Ok(());
            let status = source(&dir_path, &mut |batch| {
                halted = self.visit_batch(&dir_path, depth, max_depth, batch, &known, |child| {
                    if !roots.contains(&child.to_lowercase()) {
                        queue.push_back((child, depth + 1));
                        return true;
                    }
                    false
                });
                if halted.is_ok() {
                    self.publish_progress();
                    halted = self.checkpoint();
                }
                if halted.is_ok() {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            });
            halted?;
            self.dedup_bytes = 0;
            if status != Some(DirectoryEnumerationStatus::Success) {
                self.coverage_limited = true;
            }
        }
        Ok(())
    }

    fn starting_points(&self) -> Vec<(String, usize)> {
        if !self.everywhere() {
            return vec![(normalize_folder_path(&self.req.scope_path), 0)];
        }
        let mut points = Vec::new();
        if let Ok(profile) = std::env::var("USERPROFILE") {
            for sub in [
                "Desktop",
                "Downloads",
                "Documents",
                "Pictures",
                "Videos",
                "Music",
            ] {
                let p = join_path(&profile, sub);
                if is_directory_on_disk(&p) {
                    points.push((normalize_folder_path(&p), 0));
                }
            }
        }
        for root in &self.req.drive_roots {
            if !root.is_empty() {
                points.push((normalize_folder_path(root), 1));
            }
        }
        points
    }

    fn visit_batch(
        &mut self,
        dir_path: &str,
        depth: usize,
        max_depth: usize,
        batch: &[SnapshotDirectoryEntry],
        known: &CachedNames<'_>,
        mut enqueue: impl FnMut(String) -> bool,
    ) -> Result<(), Halt> {
        for entry in batch {
            self.charge_entry()?;
            if !known.contains(&entry.name) {
                self.offer_entry(dir_path, entry);
            }

            let is_hidden = (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0;
            if max_depth == 0
                || (entry.attributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
                || (entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                || (is_hidden && !self.req.show_hidden)
            {
                continue;
            }
            let child_name = from_wide(&entry.name);
            if child_name.is_empty() {
                continue;
            }
            let child_bytes = dir_path.len() + 1 + child_name.len();
            if depth >= max_depth
                || is_skipped_directory_name(&child_name)
                || self.queued_path_bytes + child_bytes
                    > self.worker.config.limits.max_queued_path_bytes
            {
                self.coverage_limited = true;
                continue;
            }
            let child = join_path(dir_path, &child_name);
            let bytes = child.len();
            if enqueue(child) {
                self.queued_path_bytes += bytes;
            }
        }
        self.record_scratch();
        Ok(())
    }

    /// Names in `dir` that the cached pass already offered. Bounded by the entries the
    /// cached pass was allowed to visit and released with the directory.
    fn matched_cached_names<'d>(
        &mut self,
        dir_path: &str,
        dir: &'d SnapshotDirectory,
    ) -> CachedNames<'d> {
        let mut names = CachedNames::default();
        for entry in &dir.entries {
            if self.accepts(dir_path, entry) {
                names.insert(&entry.name);
            }
        }
        self.dedup_bytes = names.approx_bytes();
        self.record_scratch();
        names
    }

    fn accepts(&self, dir_path: &str, entry: &SnapshotDirectoryEntry) -> bool {
        let is_hidden = (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0;
        if !self.req.show_hidden && is_hidden {
            return false;
        }

        if self.parsed.view_compatible {
            let name_is_ascii = is_ascii_u16(&entry.name);
            let name_ascii_lower = name_is_ascii
                && entry
                    .name
                    .iter()
                    .all(|&ch| !(b'A' as u16..=b'Z' as u16).contains(&ch));
            let view = CandidateView {
                name: &entry.name,
                folder: dir_path,
                size_bytes: entry.size_bytes,
                modified_time: entry.last_modified_time,
                is_directory: entry.is_directory,
                created_time: entry.creation_time,
                volume_id: entry.volume_row_id,
                id: entry.file_id_low,
                parent_id: entry.parent_id_low,
                persistent_indexed: entry.volume_row_id != 0,
                name_ascii_lower,
                allocated_size_bytes: entry.allocated_size_bytes,
                allocated_size_known: entry.allocated_size_known,
                name_is_ascii,
                is_hidden,
            };
            self.parsed.matches_view(&view, None)
        } else {
            let cand = Candidate {
                name: from_wide(&entry.name),
                folder: dir_path.to_owned(),
                size_bytes: entry.size_bytes,
                modified_time: entry.last_modified_time,
                created_time: entry.creation_time,
                is_directory: entry.is_directory,
                volume_id: entry.volume_row_id,
                id: entry.file_id_low,
                parent_id: entry.parent_id_low,
                persistent_indexed: entry.volume_row_id != 0,
                allocated_size_bytes: entry.allocated_size_bytes,
                allocated_size_known: entry.allocated_size_known,
                is_hidden,
            };
            self.parsed.matches(&cand)
        }
    }

    fn offer_entry(&mut self, dir_path: &str, entry: &SnapshotDirectoryEntry) {
        if !self.accepts(dir_path, entry) {
            return;
        }
        let name = from_wide(&entry.name);
        let name_lower = name.to_lowercase();
        let match_tier = if name_lower == self.query_lower {
            SearchMatchTier::Exact
        } else if name_lower.starts_with(&self.query_lower) {
            SearchMatchTier::Prefix
        } else {
            SearchMatchTier::Substring
        };
        // Only the text the requested order compares is built for a row that may lose.
        let full_path = if self.req.sort_field == ExplorerSortField::Path {
            join_path(dir_path, &name)
        } else {
            String::new()
        };
        let type_label = if self.req.sort_field == ExplorerSortField::Type {
            let ext = if entry.is_directory {
                String::new()
            } else {
                extract_extension_lower(&name)
            };
            describe_type_label(entry.is_directory, &ext)
        } else {
            String::new()
        };
        let key = SortRowRef {
            is_directory: entry.is_directory,
            match_tier,
            name: &name,
            full_path: &full_path,
            type_label: &type_label,
            // Folder sizes are unknown to the fallback, as in the rows it returns.
            effective_size: if entry.is_directory {
                0
            } else {
                entry.size_bytes
            },
            modified_time: entry.last_modified_time,
        };
        self.top_k.offer(&key, || {
            let mut item = snapshot_entry_to_explorer_item(dir_path, entry, true);
            item.match_tier = match_tier;
            item
        });
    }

    /// Strictly time-gated progressive update.
    fn publish_progress(&mut self) {
        let now = (self.worker.config.clock)();
        if !self.top_k.dirty
            || now.saturating_duration_since(self.last_post)
                < self.worker.config.limits.progress_interval
            || (self.is_cancelled)()
        {
            return;
        }
        self.top_k.dirty = false;
        self.last_post = now;
        let items = self.top_k.snapshot_sorted();
        self.publish(items, self.top_k.truncated(), false);
    }

    fn publish_final(mut self) {
        let truncated = self.top_k.truncated();
        let empty = TopKMatches::new(1, self.top_k.order);
        let items = std::mem::replace(&mut self.top_k, empty).into_sorted();
        self.publish(items, truncated, true);
    }

    fn publish(&self, items: Vec<ExplorerFileItem>, truncated: bool, final_batch: bool) {
        let elapsed = (self.worker.config.clock)().saturating_duration_since(self.started);
        let _ = self.worker.delivery.publish(
            LocalSearchUpdate {
                pane_idx: self.req.pane_idx.min(1),
                pane_epoch: self.req.pane_epoch,
                generation: self.generation,
                sort_field: self.req.sort_field,
                sort_ascending: self.req.sort_ascending,
                show_hidden: self.req.show_hidden,
                items,
                truncated,
                coverage_limited: self.coverage_limited,
                elapsed_ms: elapsed.as_secs_f64() * 1000.0,
                final_batch,
                failed: false,
            },
            |pane| (self.worker.wake_ui)(pane),
        );
    }
}

fn is_skipped_directory_name(name: &str) -> bool {
    [
        "$Recycle.Bin",
        "System Volume Information",
        "Windows",
        "node_modules",
        ".git",
    ]
    .iter()
    .any(|skipped| name.eq_ignore_ascii_case(skipped))
}

/// Borrowed, case-folded name set. Hash buckets are verified, so a collision never
/// drops a distinct row.
#[derive(Default)]
struct CachedNames<'a> {
    by_hash: HashMap<u64, Vec<&'a [u16]>>,
    len: usize,
}

impl<'a> CachedNames<'a> {
    fn insert(&mut self, name: &'a [u16]) {
        self.by_hash
            .entry(folded_name_hash(name))
            .or_default()
            .push(name);
        self.len += 1;
    }

    fn contains(&self, name: &[u16]) -> bool {
        self.len != 0
            && self
                .by_hash
                .get(&folded_name_hash(name))
                .is_some_and(|names| {
                    names
                        .iter()
                        .any(|known| folded_units(known).eq(folded_units(name)))
                })
    }

    fn approx_bytes(&self) -> usize {
        self.len * (std::mem::size_of::<(u64, Vec<&[u16]>)>() + std::mem::size_of::<&[u16]>())
    }
}

/// Lowercased code points; unpaired surrogates stay distinct from every character.
fn folded_units(name: &[u16]) -> impl Iterator<Item = u32> + '_ {
    char::decode_utf16(name.iter().copied()).flat_map(|decoded| {
        let (lower, lone) = match decoded {
            Ok(ch) => (Some(ch.to_lowercase()), None),
            Err(e) => (None, Some(0x11_0000 + u32::from(e.unpaired_surrogate()))),
        };
        lower.into_iter().flatten().map(u32::from).chain(lone)
    })
}

fn folded_name_hash(name: &[u16]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for unit in folded_units(name) {
        hasher.write_u32(unit);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn q1_q3_q4_independent_panes_top500_size_and_hidden_exclusion_and_failed_admission() {
        // Build a virtual filesystem with:
        // - C:\PaneA containing 550 visible matches (smallest first, largest at index 549)
        //   PLUS 100 giant hidden matches that must NOT occupy the top 500 when show_hidden=false.
        // - D:\PaneB containing 10 distinct matches.
        let pane_a_entries: Vec<SnapshotDirectoryEntry> = (0..650usize)
            .map(|i| {
                let is_hidden = i < 100;
                let size_bytes = if is_hidden {
                    10_000_000 + i as u64
                } else {
                    (i as u64) * 100
                };
                SnapshotDirectoryEntry {
                    name: format!("match_{i:04}.txt").encode_utf16().collect(),
                    is_directory: false,
                    size_bytes,
                    attributes: if is_hidden {
                        FILE_ATTRIBUTE_HIDDEN.0
                    } else {
                        0
                    },
                    volume_row_id: 1,
                    file_id_low: i as u64 + 1,
                    ..Default::default()
                }
            })
            .collect();
        let pane_b_entries: Vec<SnapshotDirectoryEntry> = (0..10usize)
            .map(|i| SnapshotDirectoryEntry {
                name: format!("beta_match_{i:02}.log").encode_utf16().collect(),
                is_directory: false,
                size_bytes: 500 + i as u64,
                volume_row_id: 2,
                file_id_low: 9000 + i as u64,
                ..Default::default()
            })
            .collect();

        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let done_signal = Arc::new((Mutex::new([false, false]), Condvar::new()));
        let sig_cb = Arc::clone(&done_signal);
        let del_cb = Arc::clone(&delivery);

        let coord = LocalSearchCoordinator::with_options(
            Arc::clone(&delivery),
            Arc::new(move |pane_idx| {
                if del_cb.peek(pane_idx).is_some_and(|(_, terminal)| terminal) {
                    let mut g = sig_cb.0.lock();
                    g[pane_idx] = true;
                    sig_cb.1.notify_all();
                }
                true
            }),
            Arc::new(move |path| {
                if path.eq_ignore_ascii_case(r"C:\PaneA") {
                    Some(SnapshotDirectory {
                        status: DirectoryEnumerationStatus::Success,
                        entries: pane_a_entries.clone(),
                        ..Default::default()
                    })
                } else if path.eq_ignore_ascii_case(r"D:\PaneB") {
                    Some(SnapshotDirectory {
                        status: DirectoryEnumerationStatus::Success,
                        entries: pane_b_entries.clone(),
                        ..Default::default()
                    })
                } else {
                    None
                }
            }),
            2,
        );

        // Submit overlapping searches on pane 0 (Size descending, hidden OFF) and pane 1 (Name asc).
        let gen0 = coord.submit(LocalSearchRequest {
            pane_idx: 0,
            pane_epoch: 1,
            effective_query: "match".to_owned(),
            trimmed_query: "match".to_owned(),
            scope_path: r"C:\PaneA".to_owned(),
            everywhere: false,
            recursive: true,
            show_hidden: false,
            sort_field: ExplorerSortField::Size,
            sort_ascending: false,
            folders_first: true,
            natural_sort: true,
            max_results: 500,
            snapshot: None,
            drive_roots: Vec::new(),
        });
        let gen1 = coord.submit(LocalSearchRequest {
            pane_idx: 1,
            pane_epoch: 1,
            effective_query: "beta_match".to_owned(),
            trimmed_query: "beta_match".to_owned(),
            scope_path: r"D:\PaneB".to_owned(),
            everywhere: false,
            recursive: true,
            show_hidden: false,
            sort_field: ExplorerSortField::Name,
            sort_ascending: true,
            folders_first: true,
            natural_sort: true,
            max_results: 500,
            snapshot: None,
            drive_roots: Vec::new(),
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut g = done_signal.0.lock();
            while !(g[0] && g[1]) {
                assert!(!done_signal.1.wait_until(&mut g, deadline).timed_out());
            }
        }

        let res0 = delivery.take_pending(0).expect("pane 0 result");
        let res1 = delivery.take_pending(1).expect("pane 1 result");
        assert_eq!(res0.generation, gen0);
        assert_eq!(res1.generation, gen1);
        assert!(res0.final_batch && !res0.failed);
        assert!(res1.final_batch && !res1.failed);
        assert!(res0.truncated);
        assert_eq!(res0.items.len(), 500);
        // The largest visible file (index 649, size 64900) MUST be first, and ZERO hidden items included!
        assert_eq!(res0.items[0].name, "match_0649.txt");
        assert_eq!(res0.items[0].size_bytes, 64_900);
        assert_eq!(res0.items[499].name, "match_0150.txt");
        assert!(res0.items.iter().all(|it| !it.is_hidden));

        // Pane 1 settled independently with its own root!
        assert_eq!(res1.items.len(), 10);
        assert!(res1.items.iter().all(|it| it.parent_path == r"D:\PaneB"));

        // Failed work admission (0 workers) delivers explicit terminal failure immediately.
        let fail_del = Arc::new(LocalSearchDeliverySlot::new());
        let fail_coord = LocalSearchCoordinator::with_options(
            Arc::clone(&fail_del),
            Arc::new(|_| true),
            Arc::new(|_| None),
            0,
        );
        let fg = fail_coord.submit(LocalSearchRequest {
            pane_idx: 0,
            pane_epoch: 1,
            effective_query: "x".to_owned(),
            trimmed_query: "x".to_owned(),
            scope_path: r"C:\PaneA".to_owned(),
            everywhere: false,
            recursive: true,
            show_hidden: false,
            sort_field: ExplorerSortField::Relevance,
            sort_ascending: true,
            folders_first: true,
            natural_sort: true,
            max_results: 500,
            snapshot: None,
            drive_roots: Vec::new(),
        });
        let fail_upd = fail_del.take_pending(0).expect("failed terminal update");
        assert_eq!(fail_upd.generation, fg);
        assert!(fail_upd.failed && fail_upd.final_batch);
    }

    #[test]
    fn q4_throttled_ui_rapid_typing_bounds_workers_and_queued_bytes_and_delivers_final() {
        // Build 120 productive folders x 30 matching files each = 3,600 matches while
        // simulating a paused UI consumer that never drains until the final query finishes.
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let final_gen_target = Arc::new(AtomicU64::new(0));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_cb = Arc::clone(&done);
        let del_cb = Arc::clone(&delivery);
        let target_cb = Arc::clone(&final_gen_target);

        let coord = LocalSearchCoordinator::with_options(
            Arc::clone(&delivery),
            Arc::new(move |pane_idx| {
                // UI consumer is throttled/paused: inspect without draining!
                if del_cb.peek(pane_idx) == Some((target_cb.load(AtomicOrd::Acquire), true)) {
                    *done_cb.0.lock() = true;
                    done_cb.1.notify_all();
                }
                true
            }),
            Arc::new(move |path| {
                if path.eq_ignore_ascii_case(r"C:\WideRoot") {
                    let entries = (0..120usize)
                        .map(|d| SnapshotDirectoryEntry {
                            name: format!("sub_{d:03}").encode_utf16().collect(),
                            is_directory: true,
                            attributes: FILE_ATTRIBUTE_DIRECTORY.0,
                            ..Default::default()
                        })
                        .collect();
                    Some(SnapshotDirectory {
                        status: DirectoryEnumerationStatus::Success,
                        entries,
                        ..Default::default()
                    })
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                    let entries = (0..30usize)
                        .map(|f| SnapshotDirectoryEntry {
                            name: format!("log_item_{f:02}.txt").encode_utf16().collect(),
                            is_directory: false,
                            size_bytes: (f as u64 + 1) * 1024,
                            ..Default::default()
                        })
                        .collect();
                    Some(SnapshotDirectory {
                        status: DirectoryEnumerationStatus::Success,
                        entries,
                        ..Default::default()
                    })
                }
            }),
            2,
        );
        assert_eq!(coord.live_worker_count(), 2);

        let mut last_gen = 0;
        for q in ["l", "lo", "log", "log_i", "log_item_29"] {
            last_gen = coord.submit(LocalSearchRequest {
                pane_idx: 0,
                pane_epoch: 1,
                effective_query: q.to_owned(),
                trimmed_query: q.to_owned(),
                scope_path: r"C:\WideRoot".to_owned(),
                everywhere: false,
                recursive: true,
                show_hidden: false,
                sort_field: ExplorerSortField::Size,
                sort_ascending: false,
                folders_first: true,
                natural_sort: true,
                max_results: 500,
                snapshot: None,
                drive_roots: Vec::new(),
            });
        }
        final_gen_target.store(last_gen, AtomicOrd::Release);
        // Check if final already arrived before storing target.
        if delivery.peek(0) == Some((last_gen, true)) {
            *done.0.lock() = true;
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut g = done.0.lock();
            while !*g {
                assert!(!done.1.wait_until(&mut g, deadline).timed_out());
            }
        }

        let stats = delivery.stats();
        assert!(
            stats.peak_queued_batches <= 1,
            "single replaceable slot per pane must bound peak queued batches to <= 1 (got {})",
            stats.peak_queued_batches
        );
        assert_eq!(coord.live_worker_count(), 2);

        let final_res = delivery.take_pending(0).expect("final result delivered");
        assert_eq!(final_res.generation, last_gen);
        assert!(final_res.final_batch && !final_res.failed);
        assert_eq!(final_res.items.len(), 120);
        assert!(
            final_res
                .items
                .iter()
                .all(|it| it.name == "log_item_29.txt")
        );
    }

    // ---- Q5-Q9: settlement, scope, ordering and budgets -------------------------------

    fn entry(name: &str, is_directory: bool, size_bytes: u64) -> SnapshotDirectoryEntry {
        SnapshotDirectoryEntry {
            name: name.encode_utf16().collect(),
            is_directory,
            size_bytes,
            attributes: if is_directory {
                FILE_ATTRIBUTE_DIRECTORY.0
            } else {
                0
            },
            ..Default::default()
        }
    }

    type VirtualTree = Vec<(String, Vec<SnapshotDirectoryEntry>)>;

    fn tree_source(tree: &Arc<VirtualTree>) -> DirectoryStreamFn {
        let tree = Arc::clone(tree);
        Arc::new(move |path, sink| {
            let (_, entries) = tree.iter().find(|(p, _)| p.eq_ignore_ascii_case(path))?;
            for batch in entries.chunks(K_CANCEL_CHECK_STRIDE) {
                if sink(batch).is_break() {
                    break;
                }
            }
            Some(DirectoryEnumerationStatus::Success)
        })
    }

    fn search_request(pane_idx: usize, query: &str, scope_path: &str) -> LocalSearchRequest {
        LocalSearchRequest {
            pane_idx,
            pane_epoch: 1,
            effective_query: query.to_owned(),
            trimmed_query: query.to_owned(),
            scope_path: scope_path.to_owned(),
            everywhere: false,
            recursive: true,
            show_hidden: false,
            sort_field: ExplorerSortField::Name,
            sort_ascending: true,
            folders_first: true,
            natural_sort: true,
            max_results: 500,
            snapshot: None,
            drive_roots: Vec::new(),
        }
    }

    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[derive(Default)]
    struct WriterGate {
        /// 0 = armed, 1 = writer paused, 2 = released.
        state: Mutex<u8>,
        cv: Condvar,
    }

    impl WriterGate {
        fn pause_here(&self) {
            let mut g = self.state.lock();
            if *g != 0 {
                return;
            }
            *g = 1;
            self.cv.notify_all();
            while *g != 2 {
                self.cv.wait(&mut g);
            }
        }
        fn wait_paused(&self) {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut g = self.state.lock();
            while *g == 0 {
                assert!(!self.cv.wait_until(&mut g, deadline).timed_out());
            }
        }
        fn release(&self) {
            *self.state.lock() = 2;
            self.cv.notify_all();
        }
    }

    struct ReleaseOnDrop(Arc<WriterGate>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    /// A coordinator whose first final write for `pane` pauses after the worker's last
    /// cancellation check, immediately before it touches the delivery slot.
    fn paused_writer(
        pane: usize,
    ) -> (
        Arc<LocalSearchDeliverySlot>,
        Arc<LocalSearchCoordinator>,
        ReleaseOnDrop,
    ) {
        let tree: Arc<VirtualTree> = Arc::new(vec![
            (r"C:\A".to_owned(), vec![entry("hit_a.txt", false, 1)]),
            (r"C:\B".to_owned(), vec![entry("hit_b.txt", false, 2)]),
            (r"C:\Other".to_owned(), vec![entry("hit_o.txt", false, 3)]),
        ]);
        let gate = Arc::new(WriterGate::default());
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let hook_gate = Arc::clone(&gate);
        delivery.set_before_publish(Arc::new(move |update| {
            if update.pane_idx == pane && update.final_batch {
                hook_gate.pause_here();
            }
        }));
        let coord = Arc::new(LocalSearchCoordinator::with_config(
            Arc::clone(&delivery),
            Arc::new(|_| true),
            tree_source(&tree),
            2,
            LocalSearchConfig::default(),
        ));
        (delivery, coord, ReleaseOnDrop(gate))
    }

    #[test]
    fn q5_paused_writer_cannot_replace_its_finished_successor() {
        for pane in 0..2usize {
            let (delivery, coord, release) = paused_writer(pane);
            let gen_a = coord.submit(search_request(pane, "hit", r"C:\A"));
            release.0.wait_paused();

            let gen_b = coord.submit(search_request(pane, "hit", r"C:\B"));
            wait_for("B's final", || delivery.peek(pane) == Some((gen_b, true)));
            let other = pane ^ 1;
            let gen_o = coord.submit(search_request(other, "hit", r"C:\Other"));
            wait_for("the other pane", || {
                delivery.peek(other) == Some((gen_o, true))
            });

            release.0.release();
            wait_for("A's writer to return", || {
                coord.work_stats().finished_jobs == 3
            });

            let settled = delivery.take_pending(pane).expect("B is still queued");
            assert_ne!(gen_a, gen_b);
            assert_eq!(settled.generation, gen_b, "pane {pane}: A overwrote B");
            assert_eq!(settled.items[0].full_path, r"C:\B\hit_b.txt");
            assert!(delivery.take_pending(pane).is_none(), "one terminal only");
            let independent = delivery.take_pending(other).expect("other pane");
            assert_eq!(independent.generation, gen_o);
        }
    }

    #[test]
    fn q5_paused_writer_leaves_nothing_behind_after_clear_or_close() {
        for close in [false, true] {
            let (delivery, coord, release) = paused_writer(0);
            coord.submit(search_request(0, "hit", r"C:\A"));
            release.0.wait_paused();
            if close {
                delivery.destroy();
            } else {
                coord.cancel_pane(0);
            }
            release.0.release();
            wait_for("the writer to return", || {
                coord.work_stats().finished_jobs == 1
            });
            assert_eq!(delivery.peek(0), None, "close={close}: payload retained");
        }
    }

    /// Exhaustive reference: every eligible row in discovery order, stably sorted by the
    /// list's own comparator, then capped.
    fn exhaustive_page(tree: &VirtualTree, req: &LocalSearchRequest) -> (Vec<String>, bool) {
        let mut pending = VecDeque::from([req.scope_path.clone()]);
        let mut rows = Vec::new();
        while let Some(dir) = pending.pop_front() {
            let Some((_, entries)) = tree.iter().find(|(p, _)| *p == dir) else {
                continue;
            };
            for e in entries {
                let hidden = e.attributes & FILE_ATTRIBUTE_HIDDEN.0 != 0;
                if hidden && !req.show_hidden {
                    continue;
                }
                let mut row = snapshot_entry_to_explorer_item(&dir, e, true);
                let lower = row.name.to_lowercase();
                if e.is_directory && req.recursive {
                    pending.push_back(row.full_path.clone());
                }
                if !lower.contains(&req.trimmed_query) {
                    continue;
                }
                row.match_tier = if lower == req.trimmed_query {
                    SearchMatchTier::Exact
                } else if lower.starts_with(&req.trimmed_query) {
                    SearchMatchTier::Prefix
                } else {
                    SearchMatchTier::Substring
                };
                rows.push(row);
            }
        }
        super::super::file_list_view::FileListView::sort_items_with_options(
            &mut rows,
            req.sort_field,
            req.sort_ascending,
            req.folders_first,
            req.natural_sort,
        );
        let truncated = rows.len() > req.max_results;
        rows.truncate(req.max_results);
        (rows.into_iter().map(|r| r.full_path).collect(), truncated)
    }

    /// 1,340 eligible rows: names repeated across folders, numeric runs that order
    /// differently with and without natural sort, Type and size ties, hidden rows, and the
    /// best rows discovered last.
    fn ordering_fixture() -> VirtualTree {
        let exts = ["txt", "rs", "png", "zzz", ""];
        let mut tree: VirtualTree = Vec::new();
        let mut root = Vec::new();
        for i in 0..620usize {
            let k = (i * 367) % 620;
            let ext = exts[k % exts.len()];
            let dot = if ext.is_empty() { "" } else { "." };
            let mut e = entry(
                &format!("hit{}{dot}{ext}", 620 - k),
                k % 9 == 0,
                (k % 40) as u64,
            );
            e.last_modified_time = (k % 25) as u64 + 1;
            if k % 13 == 0 {
                e.attributes |= FILE_ATTRIBUTE_HIDDEN.0;
            }
            root.push(e);
        }
        root.push(entry("deep", true, 0));
        tree.push((r"C:\Root".to_owned(), root));
        let mut deep = Vec::new();
        for i in 0..720usize {
            let k = (i * 131) % 720;
            let mut e = entry(
                &format!("Hit{}.{}", k % 300, exts[k % 4]),
                k % 50 == 0,
                1_000 - (k % 40) as u64,
            );
            e.last_modified_time = 100 + (k % 25) as u64;
            deep.push(e);
        }
        deep.push(entry("a_hit0.txt", false, 9_999));
        deep.push(entry("hit", false, 9_999));
        tree.push((r"C:\Root\deep".to_owned(), deep));
        tree
    }

    fn run_to_final(
        coord: &LocalSearchCoordinator,
        delivery: &LocalSearchDeliverySlot,
        req: LocalSearchRequest,
    ) -> LocalSearchUpdate {
        let generation = coord.submit(req);
        wait_for("the final batch", || {
            delivery.peek(0) == Some((generation, true))
        });
        delivery.take_pending(0).expect("final batch")
    }

    #[test]
    fn q7_q8_first_page_matches_exhaustive_order_for_every_preference() {
        let tree = Arc::new(ordering_fixture());
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let coord = LocalSearchCoordinator::with_config(
            Arc::clone(&delivery),
            Arc::new(|_| true),
            tree_source(&tree),
            1,
            LocalSearchConfig::default(),
        );
        let mut mismatches = Vec::new();
        let mut cases = 0usize;
        for sort_field in [
            ExplorerSortField::Relevance,
            ExplorerSortField::Name,
            ExplorerSortField::Path,
            ExplorerSortField::DateModified,
            ExplorerSortField::Type,
            ExplorerSortField::Size,
        ] {
            for bits in 0..32u32 {
                let mut req = search_request(0, "hit", r"C:\Root");
                req.sort_field = sort_field;
                req.sort_ascending = bits & 1 == 0;
                req.folders_first = bits & 2 == 0;
                req.natural_sort = bits & 4 == 0;
                req.show_hidden = bits & 8 != 0;
                req.recursive = bits & 16 == 0;
                let (expected, truncated) = exhaustive_page(&tree, &req);
                assert!(truncated && expected.len() == 500);
                let label = format!(
                    "{sort_field:?} asc={} folders_first={} natural={} hidden={} recursive={}",
                    req.sort_ascending,
                    req.folders_first,
                    req.natural_sort,
                    req.show_hidden,
                    req.recursive
                );
                let got = run_to_final(&coord, &delivery, req);
                let paths: Vec<String> = got.items.into_iter().map(|it| it.full_path).collect();
                cases += 1;
                if paths != expected || got.truncated != truncated {
                    mismatches.push(label);
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "{} of {cases} pages differ from the exhaustive order, first: {:?}",
            mismatches.len(),
            &mismatches[..mismatches.len().min(4)]
        );
    }

    #[test]
    fn q7_folder_only_scope_excludes_descendants_and_subtree_reports_unvisited_work() {
        let mut tree: VirtualTree = vec![(
            r"C:\Root".to_owned(),
            vec![entry("child", true, 0), entry("plain.txt", false, 1)],
        )];
        tree.push((
            r"C:\Root\child".to_owned(),
            vec![entry("hit.txt", false, 1), entry("node_modules", true, 0)],
        ));
        let tree = Arc::new(tree);
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let coord = LocalSearchCoordinator::with_config(
            Arc::clone(&delivery),
            Arc::new(|_| true),
            tree_source(&tree),
            1,
            LocalSearchConfig::default(),
        );
        let mut folder_only = search_request(0, "hit", r"C:\Root");
        folder_only.recursive = false;
        let got = run_to_final(&coord, &delivery, folder_only);
        assert!(got.items.is_empty(), "descendant leaked: {:?}", got.items);
        assert!(!got.coverage_limited, "the folder was examined in full");

        let got = run_to_final(&coord, &delivery, search_request(0, "hit", r"C:\Root"));
        assert_eq!(got.items.len(), 1);
        assert!(
            got.coverage_limited && !got.truncated,
            "a skipped folder is limited coverage, not a capped page"
        );
    }

    fn snapshot_of(tree: &VirtualTree) -> Arc<SnapshotReadResult> {
        Arc::new(SnapshotReadResult {
            generation: 1,
            directories: tree
                .iter()
                .map(|(path, entries)| {
                    (
                        path.encode_utf16().collect(),
                        SnapshotDirectory {
                            status: DirectoryEnumerationStatus::Success,
                            entries: entries.clone(),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        })
    }

    #[test]
    fn q9_overlapping_cached_and_live_folders_stay_unique() {
        // The cached copy spells the path and one name differently and lacks a new file.
        let live: VirtualTree = vec![
            (
                r"Q:\".to_owned(),
                vec![entry("Sub", true, 0), entry("hit_root.txt", false, 1)],
            ),
            (
                r"Q:\Sub".to_owned(),
                vec![
                    entry("Hit_One.txt", false, 1),
                    entry("hit_new.txt", false, 2),
                ],
            ),
        ];
        let cached: VirtualTree = vec![(
            r"q:\sub".to_owned(),
            vec![entry("hit_one.txt", false, 1), entry("other.txt", false, 1)],
        )];
        let live = Arc::new(live);
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let coord = LocalSearchCoordinator::with_config(
            Arc::clone(&delivery),
            Arc::new(|_| true),
            tree_source(&live),
            1,
            LocalSearchConfig::default(),
        );
        let mut req = search_request(0, "hit", "");
        req.everywhere = true;
        req.snapshot = Some(snapshot_of(&cached));
        // The second root lies inside the first and must not be visited twice.
        req.drive_roots = vec![r"Q:\".to_owned(), r"Q:\Sub".to_owned()];
        let got = run_to_final(&coord, &delivery, req);
        let mut names: Vec<String> = got.items.iter().map(|it| it.name.to_lowercase()).collect();
        names.sort();
        assert_eq!(names, ["hit_new.txt", "hit_one.txt", "hit_root.txt"]);
    }

    #[test]
    fn q9_scratch_does_not_grow_with_hits_and_cached_work_is_budgeted() {
        let scratch_for = |hits: usize| {
            let long = "x".repeat(120);
            let tree: Arc<VirtualTree> = Arc::new(vec![(
                r"C:\Root".to_owned(),
                (0..hits)
                    .map(|i| entry(&format!("hit_{long}_{i:06}.txt"), false, i as u64))
                    .collect(),
            )]);
            let delivery = Arc::new(LocalSearchDeliverySlot::new());
            let coord = LocalSearchCoordinator::with_config(
                Arc::clone(&delivery),
                Arc::new(|_| true),
                tree_source(&tree),
                1,
                LocalSearchConfig::default(),
            );
            let got = run_to_final(&coord, &delivery, search_request(0, "hit", r"C:\Root"));
            assert_eq!(got.items.len(), 500);
            coord.work_stats().peak_scratch_bytes
        };
        let (small, large) = (scratch_for(1_000), scratch_for(20_000));
        println!("Q9_PROBE scratch_1k={small} scratch_20k={large}");
        assert!(
            large <= small + 4096,
            "retained scratch grew with matches: {small} -> {large}"
        );

        let cached: VirtualTree = (0..40usize)
            .map(|d| {
                (
                    format!(r"Q:\dir_{d:02}"),
                    (0..1_000usize)
                        .map(|i| entry(&format!("hit_{d}_{i}.txt"), false, 1))
                        .collect(),
                )
            })
            .collect();
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let coord = LocalSearchCoordinator::with_config(
            Arc::clone(&delivery),
            Arc::new(|_| true),
            tree_source(&Arc::new(Vec::new())),
            1,
            LocalSearchConfig::default(),
        );
        let mut req = search_request(0, "hit", "");
        req.everywhere = true;
        req.snapshot = Some(snapshot_of(&cached));
        let got = run_to_final(&coord, &delivery, req);
        let visited = coord.work_stats().peak_visited_entries;
        println!("Q9_PROBE cached_entries=40000 visited={visited}");
        assert!(
            visited <= K_MAX_VISITED_ENTRIES,
            "cached pass visited {visited} entries"
        );
        assert!(got.coverage_limited, "stopping early must be disclosed");
    }

    #[test]
    fn q9_wide_directory_stops_between_batches_on_cancel_and_budget() {
        const BATCHES: usize = 400;
        for cancel in [true, false] {
            let produced = Arc::new(AtomicUsize::new(0));
            let gate = Arc::new(WriterGate::default());
            let (count, source_gate) = (Arc::clone(&produced), Arc::clone(&gate));
            let source: DirectoryStreamFn = Arc::new(move |_, sink| {
                let batch: Vec<_> = (0..K_CANCEL_CHECK_STRIDE)
                    .map(|i| entry(&format!("hit_{i}.txt"), false, 1))
                    .collect();
                for n in 0..BATCHES {
                    if n == 2 && cancel {
                        source_gate.pause_here();
                    }
                    count.fetch_add(1, AtomicOrd::SeqCst);
                    if sink(&batch).is_break() {
                        break;
                    }
                }
                Some(DirectoryEnumerationStatus::Success)
            });
            let delivery = Arc::new(LocalSearchDeliverySlot::new());
            let coord = LocalSearchCoordinator::with_config(
                Arc::clone(&delivery),
                Arc::new(|_| true),
                source,
                1,
                LocalSearchConfig::default(),
            );
            let _release = ReleaseOnDrop(Arc::clone(&gate));
            let generation = coord.submit(search_request(0, "hit", r"C:\Wide"));
            if cancel {
                gate.wait_paused();
                coord.cancel_pane(0);
                gate.release();
            }
            wait_for("the search to end", || {
                coord.work_stats().finished_jobs == 1
            });
            let produced = produced.load(AtomicOrd::SeqCst);
            println!("Q9_PROBE cancel={cancel} batches_produced={produced} of {BATCHES}");
            if cancel {
                assert!(produced <= 3, "read {produced} batches after cancellation");
                assert_eq!(delivery.peek(0), None);
            } else {
                assert!(
                    produced <= K_MAX_VISITED_ENTRIES / K_CANCEL_CHECK_STRIDE + 1,
                    "read {produced} batches past the entry budget"
                );
                let got = delivery.take_pending(0).expect("final");
                assert_eq!(got.generation, generation);
                assert!(got.coverage_limited && got.truncated);
            }
        }
    }

    #[test]
    fn q9_cancelled_cache_traversal_publishes_nothing() {
        let cached: VirtualTree = vec![(
            r"Q:\big".to_owned(),
            (0..20_000usize)
                .map(|i| entry(&format!("hit_{i}.txt"), false, 1))
                .collect(),
        )];
        // The clock is read at every checkpoint, so it can cancel mid-directory.
        let coord_cell: Arc<Mutex<Option<std::sync::Weak<LocalSearchCoordinator>>>> =
            Arc::new(Mutex::new(None));
        let reads = Arc::new(AtomicUsize::new(0));
        let base = Instant::now();
        let (cell, clock_reads) = (Arc::clone(&coord_cell), Arc::clone(&reads));
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let coord = Arc::new(LocalSearchCoordinator::with_config(
            Arc::clone(&delivery),
            Arc::new(|_| true),
            tree_source(&Arc::new(Vec::new())),
            1,
            LocalSearchConfig {
                clock: Arc::new(move || {
                    if clock_reads.fetch_add(1, AtomicOrd::SeqCst) == 5 {
                        let coord = cell.lock().as_ref().and_then(std::sync::Weak::upgrade);
                        if let Some(coord) = coord {
                            coord.cancel_pane(0);
                        }
                    }
                    base
                }),
                ..Default::default()
            },
        ));
        *coord_cell.lock() = Some(Arc::downgrade(&coord));
        let mut req = search_request(0, "hit", "");
        req.everywhere = true;
        req.snapshot = Some(snapshot_of(&cached));
        coord.submit(req);
        wait_for("the search to end", || {
            coord.work_stats().finished_jobs == 1
        });
        let visited = coord.work_stats().peak_visited_entries;
        assert!(
            visited <= 8 * K_CANCEL_CHECK_STRIDE,
            "visited {visited} entries after cancellation"
        );
        assert_eq!(delivery.peek(0), None);
        assert_eq!(delivery.stats().published_updates, 0);
    }

    #[test]
    fn q5_q9_fake_clock_and_stalled_consumer_deliver_one_terminal() {
        // Every clock read advances 10 ms and nothing is consumed until the end, so the
        // time budget is what stops the walk.
        let base = Instant::now();
        let ticks = Arc::new(AtomicU64::new(0));
        let clock_ticks = Arc::clone(&ticks);
        let source: DirectoryStreamFn = Arc::new(|_, sink| {
            let batch: Vec<_> = (0..64)
                .map(|i| entry(&format!("hit_{i}.txt"), false, 1))
                .collect();
            while sink(&batch).is_continue() {}
            Some(DirectoryEnumerationStatus::Success)
        });
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_count = Arc::clone(&wakes);
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let coord = LocalSearchCoordinator::with_config(
            Arc::clone(&delivery),
            Arc::new(move |_| {
                wake_count.fetch_add(1, AtomicOrd::SeqCst);
                true
            }),
            source,
            1,
            LocalSearchConfig {
                clock: Arc::new(move || {
                    base + Duration::from_millis(10 * clock_ticks.fetch_add(1, AtomicOrd::SeqCst))
                }),
                ..Default::default()
            },
        );
        let got = run_to_final(&coord, &delivery, search_request(0, "hit", r"C:\Endless"));
        assert!(got.final_batch && got.coverage_limited);
        let reads = ticks.load(AtomicOrd::SeqCst);
        assert!(
            reads <= K_TIME_BUDGET.as_millis() as u64 / 10 + 4,
            "{reads} checkpoints after the deadline"
        );
        let stats = delivery.stats();
        assert_eq!(stats.peak_queued_batches, 1);
        assert_eq!(
            wakes.load(AtomicOrd::SeqCst),
            2,
            "one progressive and one terminal wake"
        );
        // A second terminal, or a late progressive update, for the settled request.
        for late_final in [true, false] {
            let mut late = got.clone();
            late.final_batch = late_final;
            assert!(!delivery.publish(late, |_| true));
        }
        assert!(delivery.take_pending(0).is_none());
    }
}
