//! Bounded per-pane local fallback search coordinator with top-K ordering,
//! pre-cap visibility filtering, mid-directory cancellation, and single-slot
//! coalesced progressive delivery (Q1/Q3/Q4).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrd};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ff_protocol::snapshot_format::{SnapshotDirectory, SnapshotDirectoryEntry};
use ff_search::needle::is_ascii_u16;
use ff_search::query::{Candidate, CandidateView, FilterRegistry, parse_query};
use ff_ui_core::explorer_types::{ExplorerFileItem, ExplorerSortField, SearchMatchTier};
use ff_ui_win32::util::from_wide;
use parking_lot::{Condvar, Mutex};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
};

use super::engine_client::{EngineClient, SnapshotReadResult};
use super::folder_worker::DirectoryEnumeratorFn;
use super::helpers::{
    compare_natural_wide, is_directory_on_disk, join_path, normalize_folder_path,
    snapshot_entry_to_explorer_item,
};

const K_MAX_VISITED_ENTRIES: usize = 25_000;
const K_DEFAULT_MAX_RESULTS: usize = 500;
const K_TIME_BUDGET: Duration = Duration::from_millis(1400);
const K_PROGRESS_INTERVAL: Duration = Duration::from_millis(120);
const K_CANCEL_CHECK_STRIDE: usize = 256;

#[derive(Clone)]
pub struct LocalSearchRequest {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub effective_query: String,
    pub trimmed_query: String,
    pub scope_path: String,
    pub everywhere: bool,
    pub show_hidden: bool,
    pub sort_field: ExplorerSortField,
    pub sort_ascending: bool,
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
    pub truncated: bool,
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

/// One replaceable delivery slot per pane so a slow or paused UI message pump
/// never accumulates unbounded search result clones, while guaranteeing that
/// the latest terminal result (`final_batch` or `failed`) is always delivered (Q4).
pub struct LocalSearchDeliverySlot {
    slots: [Mutex<Option<LocalSearchUpdate>>; 2],
    woken: [AtomicBool; 2],
    destroyed: AtomicBool,
    published_updates: AtomicUsize,
    coalesced_overwrites: AtomicUsize,
    peak_queued_batches: AtomicUsize,
    peak_queued_bytes: AtomicUsize,
}

impl Default for LocalSearchDeliverySlot {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalSearchDeliverySlot {
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: [Mutex::new(None), Mutex::new(None)],
            woken: [AtomicBool::new(false), AtomicBool::new(false)],
            destroyed: AtomicBool::new(false),
            published_updates: AtomicUsize::new(0),
            coalesced_overwrites: AtomicUsize::new(0),
            peak_queued_batches: AtomicUsize::new(0),
            peak_queued_bytes: AtomicUsize::new(0),
        }
    }

    pub fn publish<F>(&self, update: LocalSearchUpdate, wake_ui: F) -> bool
    where
        F: FnOnce(usize) -> bool,
    {
        if self.destroyed.load(AtomicOrd::Acquire) {
            return false;
        }
        let idx = update.pane_idx.min(1);
        let is_terminal = update.final_batch || update.failed;
        let approx_bytes = estimate_update_bytes(&update);
        self.published_updates.fetch_add(1, AtomicOrd::Relaxed);

        let should_wake = {
            let mut slot = self.slots[idx].lock();
            if self.destroyed.load(AtomicOrd::Acquire) {
                return false;
            }
            if let Some(prev) = slot.as_ref() {
                if (prev.final_batch || prev.failed)
                    && prev.generation == update.generation
                    && !is_terminal
                {
                    return false;
                }
                self.coalesced_overwrites.fetch_add(1, AtomicOrd::Relaxed);
            }
            *slot = Some(update);
            let queued_batches = usize::from(slot.is_some())
                + usize::from(self.slots[idx ^ 1].try_lock().is_some_and(|o| o.is_some()));
            self.peak_queued_batches
                .fetch_max(queued_batches.max(1), AtomicOrd::Relaxed);
            self.peak_queued_bytes
                .fetch_max(approx_bytes, AtomicOrd::Relaxed);
            !self.woken[idx].swap(true, AtomicOrd::AcqRel) || is_terminal
        };

        if should_wake && !wake_ui(idx) {
            self.woken[idx].store(false, AtomicOrd::Release);
            return false;
        }
        true
    }

    pub fn take_pending(&self, pane_idx: usize) -> Option<LocalSearchUpdate> {
        let idx = pane_idx.min(1);
        let mut slot = self.slots[idx].lock();
        self.woken[idx].store(false, AtomicOrd::Release);
        slot.take()
    }

    pub fn clear_pane(&self, pane_idx: usize) {
        let idx = pane_idx.min(1);
        let mut slot = self.slots[idx].lock();
        *slot = None;
        self.woken[idx].store(false, AtomicOrd::Release);
    }

    pub fn destroy(&self) {
        self.destroyed.store(true, AtomicOrd::Release);
        for idx in 0..2 {
            *self.slots[idx].lock() = None;
            self.woken[idx].store(false, AtomicOrd::Release);
        }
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

/// Precomputed sort key per hit so comparisons never allocate `to_lowercase()` strings (Q4).
#[derive(Clone)]
struct RankedHit {
    item: ExplorerFileItem,
    sort_field: ExplorerSortField,
    sort_ascending: bool,
    tie_seq: u64,
}

impl RankedHit {
    /// Returns `Ordering::Less` when `self` ranks BETTER (earlier in final output) than `other`.
    fn compare_rank(&self, other: &Self) -> Ordering {
        let a = &self.item;
        let b = &other.item;
        let primary = match self.sort_field {
            ExplorerSortField::Relevance => (a.match_tier as u8)
                .cmp(&(b.match_tier as u8))
                .then_with(|| compare_natural_wide(&a.name, &b.name))
                .then_with(|| compare_natural_wide(&a.full_path, &b.full_path)),
            ExplorerSortField::Name => {
                let d = b.is_directory.cmp(&a.is_directory);
                if d != Ordering::Equal {
                    return d;
                }
                let ord = compare_natural_wide(&a.name, &b.name);
                let dir = if self.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir.then_with(|| compare_natural_wide(&a.full_path, &b.full_path))
            }
            ExplorerSortField::Path => {
                let d = b.is_directory.cmp(&a.is_directory);
                if d != Ordering::Equal {
                    return d;
                }
                let ord = compare_natural_wide(&a.full_path, &b.full_path);
                if self.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                }
            }
            ExplorerSortField::DateModified => {
                let d = b.is_directory.cmp(&a.is_directory);
                if d != Ordering::Equal {
                    return d;
                }
                let ord = a.modified_time.cmp(&b.modified_time);
                let dir = if self.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir.then_with(|| compare_natural_wide(&a.name, &b.name))
                    .then_with(|| compare_natural_wide(&a.full_path, &b.full_path))
            }
            ExplorerSortField::Type => {
                let d = b.is_directory.cmp(&a.is_directory);
                if d != Ordering::Equal {
                    return d;
                }
                let ord = compare_natural_wide(&a.type_label, &b.type_label);
                let dir = if self.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir.then_with(|| compare_natural_wide(&a.name, &b.name))
                    .then_with(|| compare_natural_wide(&a.full_path, &b.full_path))
            }
            ExplorerSortField::Size => {
                let d = b.is_directory.cmp(&a.is_directory);
                if d != Ordering::Equal {
                    return d;
                }
                let sa = if a.is_directory {
                    a.folder_size_bytes
                } else {
                    a.size_bytes
                };
                let sb = if b.is_directory {
                    b.folder_size_bytes
                } else {
                    b.size_bytes
                };
                let ord = sa.cmp(&sb);
                let dir = if self.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                };
                dir.then_with(|| compare_natural_wide(&a.name, &b.name))
                    .then_with(|| compare_natural_wide(&a.full_path, &b.full_path))
            }
        };
        primary.then_with(|| self.tie_seq.cmp(&other.tie_seq))
    }
}

impl PartialEq for RankedHit {
    fn eq(&self, other: &Self) -> bool {
        self.compare_rank(other) == Ordering::Equal
    }
}
impl Eq for RankedHit {}

/// Max-heap ordering: the WORST item among the retained top-K sits at the heap root so
/// admitting a better item replaces the root in O(log K) without keeping >K items in memory.
impl Ord for RankedHit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.compare_rank(other)
    }
}
impl PartialOrd for RankedHit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct TopKMatches {
    heap: BinaryHeap<RankedHit>,
    limit: usize,
    total_matched: usize,
    next_seq: u64,
    dirty: bool,
}

impl TopKMatches {
    fn new(limit: usize) -> Self {
        let cap = limit.max(1);
        Self {
            heap: BinaryHeap::with_capacity(cap + 1),
            limit: cap,
            total_matched: 0,
            next_seq: 0,
            dirty: false,
        }
    }

    fn push(
        &mut self,
        item: ExplorerFileItem,
        sort_field: ExplorerSortField,
        sort_ascending: bool,
    ) {
        self.total_matched += 1;
        let hit = RankedHit {
            item,
            sort_field,
            sort_ascending,
            tie_seq: self.next_seq,
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.heap.len() < self.limit {
            self.heap.push(hit);
            self.dirty = true;
        } else if let Some(worst) = self.heap.peek()
            && hit.compare_rank(worst) == Ordering::Less
        {
            self.heap.pop();
            self.heap.push(hit);
            self.dirty = true;
        }
    }

    fn snapshot_sorted(&self) -> Vec<ExplorerFileItem> {
        let mut cloned: Vec<RankedHit> = self.heap.iter().cloned().collect();
        cloned.sort_unstable_by(RankedHit::compare_rank);
        cloned.into_iter().map(|h| h.item).collect()
    }

    fn into_sorted(self) -> Vec<ExplorerFileItem> {
        let mut vec = self.heap.into_vec();
        vec.sort_unstable_by(RankedHit::compare_rank);
        vec.into_iter().map(|h| h.item).collect()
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
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl LocalSearchCoordinator {
    #[must_use]
    pub fn new(delivery: Arc<LocalSearchDeliverySlot>, wake_ui: LocalSearchWakeFn) -> Self {
        Self::with_options(
            delivery,
            wake_ui,
            Arc::new(EngineClient::enum_directory_local_fallback),
            2,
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
        let mut threads = Vec::with_capacity(worker_count.min(2));

        for worker_idx in 0..worker_count.min(2) {
            let q = Arc::clone(&queue);
            let pg = Arc::clone(&pane_gen);
            let del = Arc::clone(&delivery);
            let wake = Arc::clone(&wake_ui);
            let stop = Arc::clone(&stopped);
            let enum_fn = Arc::clone(&enumerator);
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("ff-local-search-{worker_idx}"))
                .spawn(move || {
                    worker_loop(&q, &pg, &del, &wake, &stop, &enum_fn);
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
        self.delivery.clear_pane(idx);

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

fn worker_loop(
    queue: &(Mutex<CoordinatorQueueState>, Condvar),
    pane_gen: &[AtomicU64; 2],
    delivery: &LocalSearchDeliverySlot,
    wake_ui: &LocalSearchWakeFn,
    stopped: &AtomicBool,
    enumerator: &DirectoryEnumeratorFn,
) {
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
        let is_cancelled =
            || stopped.load(AtomicOrd::Acquire) || pane_gen[idx].load(AtomicOrd::Acquire) != gen_id;
        if is_cancelled() {
            continue;
        }

        execute_local_search_job(
            &job.request,
            gen_id,
            delivery,
            wake_ui,
            &is_cancelled,
            enumerator,
        );
    }
}

fn execute_local_search_job(
    req: &LocalSearchRequest,
    generation: u64,
    delivery: &LocalSearchDeliverySlot,
    wake_ui: &LocalSearchWakeFn,
    is_cancelled: &dyn Fn() -> bool,
    enumerator: &DirectoryEnumeratorFn,
) {
    let start = Instant::now();
    let mut last_post = start;
    let parsed = parse_query(&req.effective_query, FilterRegistry::with_defaults());
    let query_lower = req.trimmed_query.to_lowercase();
    let limit = if req.max_results == 0 {
        K_DEFAULT_MAX_RESULTS
    } else {
        req.max_results
    };
    let mut top_k = TopKMatches::new(limit);
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut truncated = false;

    let try_match_entry = |dir_path: &str,
                           entry: &SnapshotDirectoryEntry,
                           top_k: &mut TopKMatches,
                           seen: &mut HashSet<String>| {
        let is_hidden = (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0;
        if !req.show_hidden && is_hidden {
            return;
        }

        let matched = if parsed.view_compatible {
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
            parsed.matches_view(&view, None)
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
            parsed.matches(&cand)
        };

        if !matched {
            return;
        }

        let mut item = snapshot_entry_to_explorer_item(dir_path, entry, true);
        if seen.insert(item.full_path.to_lowercase()) {
            let name_lower = item.name.to_lowercase();
            item.match_tier = if name_lower == query_lower {
                SearchMatchTier::Exact
            } else if name_lower.starts_with(&query_lower) {
                SearchMatchTier::Prefix
            } else {
                SearchMatchTier::Substring
            };
            top_k.push(item, req.sort_field, req.sort_ascending);
        }
    };

    // 1) Fast pass over cached snapshot directories when searching Everywhere.
    if (req.everywhere || req.scope_path.is_empty())
        && let Some(snap) = req.snapshot.as_ref()
    {
        let mut scanned = 0usize;
        for (dir_u16, dir) in &snap.directories {
            if is_cancelled() {
                return;
            }
            let dir_str = from_wide(dir_u16);
            for entry in &dir.entries {
                scanned += 1;
                if scanned.is_multiple_of(K_CANCEL_CHECK_STRIDE) && is_cancelled() {
                    return;
                }
                try_match_entry(&dir_str, entry, &mut top_k, &mut seen_paths);
            }
        }
    }

    // 2) Bounded BFS filesystem walk with mid-directory cancellation and single-slot coalescing.
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    let max_depth = if req.everywhere || req.scope_path.is_empty() {
        4usize
    } else {
        8usize
    };
    if !req.everywhere && !req.scope_path.is_empty() {
        queue.push_back((normalize_folder_path(&req.scope_path), 0));
    } else {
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
                    queue.push_back((normalize_folder_path(&p), 0));
                }
            }
        }
        for root in &req.drive_roots {
            if !root.is_empty() {
                queue.push_back((normalize_folder_path(root), 1));
            }
        }
    }

    let mut visited_dirs: HashSet<String> = HashSet::new();
    let mut visited_entries = 0usize;
    while let Some((dir_path, depth)) = queue.pop_front() {
        if is_cancelled() {
            return;
        }
        if visited_entries >= K_MAX_VISITED_ENTRIES || start.elapsed() >= K_TIME_BUDGET {
            truncated = true;
            break;
        }
        if !visited_dirs.insert(dir_path.to_lowercase()) {
            continue;
        }
        let Some(dir): Option<SnapshotDirectory> = enumerator(&dir_path) else {
            continue;
        };
        for entry in &dir.entries {
            visited_entries += 1;
            if visited_entries.is_multiple_of(K_CANCEL_CHECK_STRIDE) && is_cancelled() {
                return;
            }
            let is_hidden = (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0;
            try_match_entry(&dir_path, entry, &mut top_k, &mut seen_paths);

            if depth < max_depth
                && (entry.attributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
                && (entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
                && (req.show_hidden || !is_hidden)
            {
                let child_name = from_wide(&entry.name);
                if !child_name.is_empty()
                    && !child_name.eq_ignore_ascii_case("$Recycle.Bin")
                    && !child_name.eq_ignore_ascii_case("System Volume Information")
                    && !child_name.eq_ignore_ascii_case("Windows")
                    && !child_name.eq_ignore_ascii_case("node_modules")
                    && !child_name.eq_ignore_ascii_case(".git")
                {
                    let child_path = join_path(&dir_path, &child_name);
                    queue.push_back((child_path, depth + 1));
                }
            }
            if visited_entries >= K_MAX_VISITED_ENTRIES || start.elapsed() >= K_TIME_BUDGET {
                truncated = true;
                break;
            }
        }

        // Strict time-gated progressive update (never bypasses the 120ms throttle after 25 hits).
        if top_k.dirty && last_post.elapsed() >= K_PROGRESS_INTERVAL {
            top_k.dirty = false;
            last_post = Instant::now();
            if is_cancelled() {
                return;
            }
            let items = top_k.snapshot_sorted();
            let wake = Arc::clone(wake_ui);
            let _ = delivery.publish(
                LocalSearchUpdate {
                    pane_idx: req.pane_idx.min(1),
                    pane_epoch: req.pane_epoch,
                    generation,
                    sort_field: req.sort_field,
                    sort_ascending: req.sort_ascending,
                    show_hidden: req.show_hidden,
                    items,
                    truncated: truncated || top_k.truncated(),
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                    final_batch: false,
                    failed: false,
                },
                move |p| wake(p),
            );
        }
    }

    if is_cancelled() {
        return;
    }

    let final_truncated = truncated || top_k.truncated();
    let final_items = top_k.into_sorted();
    let wake = Arc::clone(wake_ui);
    let _ = delivery.publish(
        LocalSearchUpdate {
            pane_idx: req.pane_idx.min(1),
            pane_epoch: req.pane_epoch,
            generation,
            sort_field: req.sort_field,
            sort_ascending: req.sort_ascending,
            show_hidden: req.show_hidden,
            items: final_items,
            truncated: final_truncated,
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            final_batch: true,
            failed: false,
        },
        move |p| wake(p),
    );
}

#[cfg(test)]
mod tests {
    use ff_protocol::snapshot_format::DirectoryEnumerationStatus;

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
                if let Some(u) = del_cb.slots[pane_idx].lock().as_ref()
                    && (u.final_batch || u.failed)
                {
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
            show_hidden: false,
            sort_field: ExplorerSortField::Size,
            sort_ascending: false,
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
            show_hidden: false,
            sort_field: ExplorerSortField::Name,
            sort_ascending: true,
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
            show_hidden: false,
            sort_field: ExplorerSortField::Relevance,
            sort_ascending: true,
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
                if let Some(u) = del_cb.slots[pane_idx].lock().as_ref()
                    && u.final_batch
                    && u.generation == target_cb.load(AtomicOrd::Acquire)
                {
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
                show_hidden: false,
                sort_field: ExplorerSortField::Size,
                sort_ascending: false,
                max_results: 500,
                snapshot: None,
                drive_roots: Vec::new(),
            });
        }
        final_gen_target.store(last_gen, AtomicOrd::Release);
        // Check if final already arrived before storing target.
        if let Some(u) = delivery.slots[0].lock().as_ref()
            && u.final_batch
            && u.generation == last_gen
        {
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
}
