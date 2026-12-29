//! Bounded off-UI worker for cold/disconnected local directory fallback reads
//! and large folder filtering (R2: interactive listing operations).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use ff_protocol::snapshot_format::{DirectoryEnumerationStatus, SnapshotDirectory};
use ff_search::needle::is_ascii_u16;
use ff_search::query::{Candidate, CandidateView, FilterRegistry, parse_query};
use ff_ui_core::explorer_types::{ExplorerFileItem, SearchMatchTier};
use ff_ui_win32::util::from_wide;
use parking_lot::Mutex;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

use super::engine_client::{EngineClient, SnapshotReadResult};
use super::file_list_view::ListSortOrder;
use super::helpers::{normalize_folder_path, snapshot_entry_to_explorer_item};
use super::worker_lane::{
    K_WORKER_ADMISSION_TIMEOUT, LaneFailure, LaneHooks, WorkerLane, WorkerLifetimeConfig,
};

/// Threshold above which folder filtering is dispatched to the off-UI filter worker
/// rather than running synchronously on the UI thread.
pub const K_ASYNC_FOLDER_FILTER_THRESHOLD: usize = 256;

/// Two loaders so a stalled device on one navigation cannot block the next one. Loaders
/// stuck on abandoned folders are replaced up to the maximum.
const K_LOAD_WORKERS: usize = 2;
const K_MAX_LOAD_WORKERS: usize = 4;

/// Content + display-setting fingerprint for a rendered directory pane (R1).
/// Comparing this signature before replacing a pane ensures unrelated snapshot
/// generations never rebuild an unchanged pane or disrupt its draft/selection/scroll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryRenderSignature {
    path_lower: String,
    status: DirectoryEnumerationStatus,
    volume_row_id: i64,
    directory_id_low: u64,
    directory_id_high: u64,
    show_ext: bool,
    show_hidden: bool,
    entry_count: usize,
    content_hash_lo: u64,
    content_hash_hi: u64,
}

#[cfg(test)]
thread_local! {
    /// Entries hashed by the current thread, so tests can prove which thread signs.
    pub(super) static SIGNATURE_ENTRIES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

pub(super) fn compute_directory_render_signature(
    dir_path: &str,
    dir: &SnapshotDirectory,
    show_ext: bool,
    show_hidden: bool,
) -> DirectoryRenderSignature {
    const FNV_OFFSET_1: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME_1: u64 = 0x0000_0100_0000_01b3;
    const FNV_OFFSET_2: u64 = 0x8422_2325_cbf2_9ce4;
    const FNV_PRIME_2: u64 = 0x0000_0100_0000_01c5;

    let mut h1 = FNV_OFFSET_1;
    let mut h2 = FNV_OFFSET_2;
    let mix = |h1: &mut u64, h2: &mut u64, v: u64| {
        *h1 = (*h1 ^ v).wrapping_mul(FNV_PRIME_1);
        *h2 = (*h2 ^ v.rotate_left(17)).wrapping_mul(FNV_PRIME_2);
    };

    let mut visible_count = 0usize;
    for entry in &dir.entries {
        #[cfg(test)]
        SIGNATURE_ENTRIES.set(SIGNATURE_ENTRIES.get() + 1);
        if !show_hidden && (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            continue;
        }
        visible_count += 1;
        mix(&mut h1, &mut h2, entry.name.len() as u64);
        for &u in &entry.name {
            mix(&mut h1, &mut h2, u as u64);
        }
        mix(&mut h1, &mut h2, u64::from(entry.is_directory));
        mix(&mut h1, &mut h2, entry.size_bytes);
        mix(&mut h1, &mut h2, entry.allocated_size_bytes);
        mix(&mut h1, &mut h2, u64::from(entry.allocated_size_known));
        mix(&mut h1, &mut h2, entry.attributes as u64);
        mix(&mut h1, &mut h2, entry.creation_time);
        mix(&mut h1, &mut h2, entry.last_modified_time);
        mix(&mut h1, &mut h2, entry.volume_row_id as u64);
        mix(&mut h1, &mut h2, entry.file_id_low);
        mix(&mut h1, &mut h2, entry.file_id_high);
    }

    DirectoryRenderSignature {
        path_lower: normalize_folder_path(dir_path).to_lowercase(),
        status: dir.status,
        volume_row_id: dir.volume_row_id,
        directory_id_low: dir.directory_id_low,
        directory_id_high: dir.directory_id_high,
        show_ext,
        show_hidden,
        entry_count: visible_count,
        content_hash_lo: h1,
        content_hash_hi: h2,
    }
}

/// Shared, immutable listing source passed between the UI thread and filter worker
/// with zero `SnapshotDirectory` clones.
#[derive(Clone)]
pub enum FolderListingSource {
    Snapshot {
        snapshot: Arc<SnapshotReadResult>,
        path: String,
    },
    Local(Arc<SnapshotDirectory>),
}

impl FolderListingSource {
    #[must_use]
    pub fn directory(&self) -> Option<&SnapshotDirectory> {
        match self {
            Self::Snapshot { snapshot, path } => snapshot.find_directory(path),
            Self::Local(dir) => Some(dir.as_ref()),
        }
    }

    /// Whether both sources read the very same listing in memory.
    #[must_use]
    pub fn is_same_listing(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Snapshot { snapshot: a, .. }, Self::Snapshot { snapshot: b, .. }) => {
                Arc::ptr_eq(a, b)
            }
            (Self::Local(a), Self::Local(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.directory().map_or(0, |d| d.entries.len())
    }
}

/// Deterministic counters produced while filtering a directory listing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderFilterStats {
    pub scanned_entries: usize,
    pub materialized_rows: usize,
}

/// Filters a borrowed [`SnapshotDirectory`] without cloning it and without constructing
/// [`ExplorerFileItem`] display rows for rejected entries.
///
/// Returns `None` if `is_cancelled()` becomes true mid-scan.
#[allow(clippy::too_many_arguments)]
pub fn filter_directory_borrowed(
    dir: &SnapshotDirectory,
    folder_path: &str,
    effective_query: &str,
    trimmed_query: &str,
    show_ext: bool,
    show_hidden: bool,
    order: ListSortOrder,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<(Vec<ExplorerFileItem>, FolderFilterStats)> {
    let parsed = parse_query(effective_query, FilterRegistry::with_defaults());
    let q_lower = trimmed_query.to_lowercase();
    let mut matched_items = Vec::new();
    let mut stats = FolderFilterStats::default();

    for (idx, entry) in dir.entries.iter().enumerate() {
        if (idx & 0x1FF) == 0 && is_cancelled() {
            return None;
        }
        stats.scanned_entries += 1;
        if !show_hidden && (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            continue;
        }

        let is_match = if parsed.view_compatible {
            let name_is_ascii = is_ascii_u16(&entry.name);
            let name_ascii_lower = name_is_ascii
                && entry
                    .name
                    .iter()
                    .all(|&ch| !(b'A' as u16..=b'Z' as u16).contains(&ch));
            let view = CandidateView {
                name: &entry.name,
                folder: folder_path,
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
                is_hidden: (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0,
            };
            parsed.matches_view(&view, None)
        } else {
            let cand = Candidate {
                name: from_wide(&entry.name),
                folder: folder_path.to_owned(),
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
                is_hidden: (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0,
            };
            parsed.matches(&cand)
        };

        if is_match {
            let mut item = snapshot_entry_to_explorer_item(folder_path, entry, show_ext);
            let name_lower = item.name.to_lowercase();
            item.match_tier = if name_lower == q_lower {
                SearchMatchTier::Exact
            } else if name_lower.starts_with(&q_lower) {
                SearchMatchTier::Prefix
            } else {
                SearchMatchTier::Substring
            };
            stats.materialized_rows += 1;
            matched_items.push(item);
        }
    }

    if is_cancelled() {
        return None;
    }

    order.sort(&mut matched_items);
    if is_cancelled() {
        return None;
    }

    Some((matched_items, stats))
}

#[derive(Clone)]
pub struct FolderLoadRequest {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub path: String,
    pub preserve_interaction: bool,
    pub show_ext: bool,
    pub show_hidden: bool,
    pub order: ListSortOrder,
    /// A listing that was already read, to be prepared again under other settings.
    pub listing: Option<Arc<SnapshotDirectory>>,
}

pub struct FolderLoadResult {
    pub request_id: u64,
    pub request: FolderLoadRequest,
    pub directory: Option<Arc<SnapshotDirectory>>,
    /// Visible rows in the requested order.
    pub items: Vec<ExplorerFileItem>,
    pub signature: Option<DirectoryRenderSignature>,
}

#[derive(Clone)]
pub struct FolderFilterRequest {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub path: String,
    pub source: FolderListingSource,
    /// Set once the source was already replaced by a newer listing, so a busy index
    /// cannot keep a filter from being shown.
    pub source_refreshed: bool,
    pub effective_query: String,
    pub trimmed_query: String,
    pub show_ext: bool,
    pub show_hidden: bool,
    pub order: ListSortOrder,
}

pub struct FolderFilterResult {
    pub request_id: u64,
    pub request: FolderFilterRequest,
    pub items: Vec<ExplorerFileItem>,
    pub stats: FolderFilterStats,
}

/// How an admitted request ended. Every request that is not superseded gets exactly one.
pub enum FolderOutcome<T> {
    Ready(T),
    /// No worker was available or the worker failed. The request can be retried.
    Failed,
}

impl<T> FolderOutcome<T> {
    #[must_use]
    pub fn ready(self) -> Option<T> {
        match self {
            Self::Ready(value) => Some(value),
            Self::Failed => None,
        }
    }
}

pub type DirectoryEnumeratorFn = Arc<dyn Fn(&str) -> Option<SnapshotDirectory> + Send + Sync>;
/// Tells the UI that `pane` has something to collect. Returns whether the wake was sent;
/// an unsent wake leaves the outcome collectable.
pub type FolderWakeFn = Arc<dyn Fn(usize) -> bool + Send + Sync>;

struct PaneSlot<T> {
    /// The only request allowed to write here, until its outcome is collected.
    active: Option<u64>,
    outcome: Option<FolderOutcome<T>>,
}

impl<T> Default for PaneSlot<T> {
    fn default() -> Self {
        Self {
            active: None,
            outcome: None,
        }
    }
}

/// Latest request identity and at most one finished listing per pane for one job kind.
/// The identity and the outcome share a lock, so a superseded worker can never store
/// a listing (R5).
struct OutcomeSlots<T> {
    latest: [AtomicU64; 2],
    panes: [Mutex<PaneSlot<T>>; 2],
    closed: AtomicBool,
    wake: FolderWakeFn,
}

impl<T> OutcomeSlots<T> {
    fn new(wake: FolderWakeFn) -> Self {
        Self {
            latest: [AtomicU64::new(0), AtomicU64::new(0)],
            panes: [Mutex::default(), Mutex::default()],
            closed: AtomicBool::new(false),
            wake,
        }
    }

    /// Issues the next request id for `pane` and drops what earlier requests left.
    fn supersede(&self, pane: usize, admit: bool) -> u64 {
        let replaced;
        let id;
        {
            let mut slot = self.panes[pane].lock();
            id = self.latest[pane].fetch_add(1, Ordering::AcqRel) + 1;
            replaced = std::mem::replace(
                &mut *slot,
                PaneSlot {
                    active: (admit && !self.closed.load(Ordering::Acquire)).then_some(id),
                    outcome: None,
                },
            );
        }
        drop(replaced);
        id
    }

    fn is_current(&self, pane: usize, id: u64) -> bool {
        !self.closed.load(Ordering::Acquire) && self.latest[pane].load(Ordering::Acquire) == id
    }

    fn settle(&self, pane: usize, id: u64, outcome: FolderOutcome<T>) {
        {
            let mut slot = self.panes[pane].lock();
            if slot.active != Some(id) || slot.outcome.is_some() {
                return;
            }
            slot.outcome = Some(outcome);
        }
        // A lost wake is recovered by the shell, which polls while `is_outstanding`.
        let _ = (self.wake)(pane);
    }

    fn take(&self, pane: usize) -> Option<FolderOutcome<T>> {
        let mut slot = self.panes[pane].lock();
        let outcome = slot.outcome.take()?;
        slot.active = None;
        Some(outcome)
    }

    fn is_outstanding(&self, pane: usize) -> bool {
        self.panes[pane].lock().active.is_some()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        for pane in 0..2 {
            self.supersede(pane, false);
        }
    }
}

#[derive(Clone)]
struct Tracked<R> {
    id: u64,
    pane: usize,
    request: R,
}

fn lane_hooks<R, T>(
    slots: &Arc<OutcomeSlots<T>>,
    work: impl Fn(&Tracked<R>, &dyn Fn() -> bool) -> Option<T> + Send + Sync + 'static,
) -> LaneHooks<Tracked<R>>
where
    R: 'static,
    T: Send + 'static,
{
    let (run, current, failed) = (Arc::clone(slots), Arc::clone(slots), Arc::clone(slots));
    LaneHooks {
        run: Box::new(move |job| {
            let is_cancelled = || !run.is_current(job.pane, job.id);
            if let Some(result) = work(job, &is_cancelled) {
                run.settle(job.pane, job.id, FolderOutcome::Ready(result));
            }
        }),
        is_current: Box::new(move |job| current.is_current(job.pane, job.id)),
        failed: Box::new(move |job, _: LaneFailure| {
            failed.settle(job.pane, job.id, FolderOutcome::Failed);
        }),
    }
}

/// Bounded latest-request background worker for slow local folder reads and
/// large folder filtering.
///
/// An admitted request settles exactly once: with a prepared listing, or with
/// [`FolderOutcome::Failed`] when no worker can run it (R4). Outcomes wait in one slot
/// per pane and kind until the UI thread takes them (R5).
pub struct AsyncFolderWorker {
    loads: Arc<OutcomeSlots<FolderLoadResult>>,
    filters: Arc<OutcomeSlots<FolderFilterResult>>,
    load_lane: WorkerLane<Tracked<FolderLoadRequest>>,
    filter_lane: WorkerLane<Tracked<FolderFilterRequest>>,
}

impl AsyncFolderWorker {
    /// Creates a worker using the default Win32 local fallback directory enumerator.
    #[must_use]
    pub fn new(wake: FolderWakeFn) -> Self {
        Self::with_enumerator(Arc::new(EngineClient::enum_directory_local_fallback), wake)
    }

    /// Creates a worker with a custom directory enumerator (used for deterministic
    /// delayed/stalled device testing).
    #[must_use]
    pub fn with_enumerator(enumerator: DirectoryEnumeratorFn, wake: FolderWakeFn) -> Self {
        let lifetime = WorkerLifetimeConfig::default();
        Self::with_lifetimes(enumerator, wake, lifetime.clone(), lifetime)
    }

    /// Creates a worker whose loader and filter threads start through separate configs.
    #[must_use]
    pub fn with_lifetimes(
        enumerator: DirectoryEnumeratorFn,
        wake: FolderWakeFn,
        load_lifetime: WorkerLifetimeConfig,
        filter_lifetime: WorkerLifetimeConfig,
    ) -> Self {
        let loads = Arc::new(OutcomeSlots::new(Arc::clone(&wake)));
        let filters = Arc::new(OutcomeSlots::new(wake));
        let load_lane = WorkerLane::new(
            "ff-folder-load",
            K_LOAD_WORKERS,
            K_MAX_LOAD_WORKERS,
            load_lifetime,
            lane_hooks(&loads, move |job, is_cancelled| {
                prepare_load(&enumerator, job, is_cancelled)
            }),
        );
        // Dedicated filter worker: never blocks on disk I/O, cancels mid-scan on supersession.
        let filter_lane = WorkerLane::new(
            "ff-folder-filter",
            1,
            1,
            filter_lifetime,
            lane_hooks(&filters, prepare_filter),
        );
        Self {
            loads,
            filters,
            load_lane,
            filter_lane,
        }
    }

    /// Submits a latest-request local fallback enumeration for the request's pane.
    /// Any prior load request of that pane is superseded immediately.
    pub fn submit_load(&self, request: FolderLoadRequest) -> u64 {
        let pane = request.pane_idx.min(1);
        let id = self.loads.supersede(pane, true);
        self.load_lane.submit(pane, Tracked { id, pane, request });
        id
    }

    /// Submits a latest-request folder filter for the request's pane.
    /// Any unstarted or in-progress filter of that pane is superseded immediately.
    pub fn submit_filter(&self, request: FolderFilterRequest) -> u64 {
        let pane = request.pane_idx.min(1);
        let id = self.filters.supersede(pane, true);
        self.filter_lane.submit(pane, Tracked { id, pane, request });
        id
    }

    /// Cancels any pending or in-flight load & filter requests for `pane_idx`.
    pub fn invalidate_pane(&self, pane_idx: usize) {
        let pane = pane_idx.min(1);
        self.loads.supersede(pane, false);
        self.load_lane.cancel_pending(pane);
        self.invalidate_filter(pane);
    }

    /// Cancels pending or in-flight filter work for `pane_idx` without touching load work.
    pub fn invalidate_filter(&self, pane_idx: usize) {
        let pane = pane_idx.min(1);
        self.filters.supersede(pane, false);
        self.filter_lane.cancel_pending(pane);
    }

    /// Collects the settled load of `pane_idx`, if any. Each outcome is handed out once.
    pub fn take_load(&self, pane_idx: usize) -> Option<FolderOutcome<FolderLoadResult>> {
        self.loads.take(pane_idx.min(1))
    }

    /// Collects the settled filter of `pane_idx`, if any. Each outcome is handed out once.
    pub fn take_filter(&self, pane_idx: usize) -> Option<FolderOutcome<FolderFilterResult>> {
        self.filters.take(pane_idx.min(1))
    }

    /// Whether any live request still has to be collected.
    #[must_use]
    pub fn has_outstanding(&self) -> bool {
        (0..2).any(|pane| self.loads.is_outstanding(pane) || self.filters.is_outstanding(pane))
    }

    /// Fails requests that no worker picked up in time, so a pane whose loaders are all
    /// blocked reports that instead of loading forever.
    pub fn expire_unstarted(&self, now: Instant) {
        self.load_lane
            .expire_unstarted(now, K_WORKER_ADMISSION_TIMEOUT);
        self.filter_lane
            .expire_unstarted(now, K_WORKER_ADMISSION_TIMEOUT);
    }

    #[must_use]
    pub fn live_load_workers(&self) -> usize {
        self.load_lane.live_workers()
    }

    /// Returns the latest load request id issued for `pane_idx`.
    #[must_use]
    pub fn latest_load_request_id(&self, pane_idx: usize) -> u64 {
        self.loads.latest[pane_idx.min(1)].load(Ordering::Acquire)
    }

    /// Returns the latest filter request id issued for `pane_idx`.
    #[must_use]
    pub fn latest_filter_request_id(&self, pane_idx: usize) -> u64 {
        self.filters.latest[pane_idx.min(1)].load(Ordering::Acquire)
    }

    /// Closes delivery and retires the workers without waiting for them (R6).
    pub fn shutdown(&self) {
        self.loads.close();
        self.filters.close();
        self.load_lane.shutdown();
        self.filter_lane.shutdown();
    }
}

impl Drop for AsyncFolderWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn prepare_load(
    enumerator: &DirectoryEnumeratorFn,
    job: &Tracked<FolderLoadRequest>,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<FolderLoadResult> {
    let req = &job.request;
    let directory = match &req.listing {
        Some(listing) => Some(Arc::clone(listing)),
        None => enumerator(&req.path).map(Arc::new),
    };
    if is_cancelled() {
        return None;
    }

    let mut items = Vec::new();
    let mut signature = None;
    if let Some(dir) = &directory {
        if dir.status == DirectoryEnumerationStatus::Success {
            items.reserve(dir.entries.len());
            for (i, entry) in dir.entries.iter().enumerate() {
                if (i & 0x3FF) == 0 && is_cancelled() {
                    return None;
                }
                if !req.show_hidden && (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
                    continue;
                }
                items.push(snapshot_entry_to_explorer_item(
                    &req.path,
                    entry,
                    req.show_ext,
                ));
            }
            req.order.sort(&mut items);
            if is_cancelled() {
                return None;
            }
        }
        signature = Some(compute_directory_render_signature(
            &req.path,
            dir,
            req.show_ext,
            req.show_hidden,
        ));
    }
    Some(FolderLoadResult {
        request_id: job.id,
        request: req.clone(),
        directory,
        items,
        signature,
    })
}

fn prepare_filter(
    job: &Tracked<FolderFilterRequest>,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<FolderFilterResult> {
    let req = &job.request;
    let (items, stats) = match req.source.directory() {
        Some(dir) => filter_directory_borrowed(
            dir,
            &req.path,
            &req.effective_query,
            &req.trimmed_query,
            req.show_ext,
            req.show_hidden,
            req.order,
            is_cancelled,
        )?,
        None => Default::default(),
    };
    Some(FolderFilterResult {
        request_id: job.id,
        request: req.clone(),
        items,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use ff_protocol::snapshot_format::{DirectoryEnumerationStatus, SnapshotDirectoryEntry};

    use super::super::worker_lane::test_support::{
        Gate, OpenOnDrop, lifetime_with_failures, wait_for,
    };
    use super::*;
    use ff_ui_core::explorer_types::ExplorerSortField;
    use parking_lot::Condvar;

    const NAME_ORDER: ListSortOrder = ListSortOrder {
        field: ExplorerSortField::Name,
        ascending: true,
        folders_first: true,
        natural_sort: true,
    };

    fn synthetic_large_directory(count: usize) -> Arc<SnapshotDirectory> {
        let entries = (0..count)
            .map(|i| {
                let name = if i % 10_000 == 7 {
                    format!("needle_report_{i:05}.txt")
                } else {
                    format!("document_{i:05}.log")
                };
                SnapshotDirectoryEntry {
                    name: name.encode_utf16().collect(),
                    is_directory: i % 50 == 0,
                    size_bytes: (i as u64 + 1) * 64,
                    volume_row_id: 1,
                    file_id_low: (i as u64) + 1000,
                    ..Default::default()
                }
            })
            .collect();
        Arc::new(SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries,
            volume_row_id: 1,
            directory_id_low: 1,
            ..Default::default()
        })
    }

    #[test]
    fn r2_borrowed_filter_only_materializes_accepted_rows_on_50k_list() {
        let dir = synthetic_large_directory(50_000);
        let (items, stats) = filter_directory_borrowed(
            &dir,
            r"C:\Big",
            "needle_report",
            "needle_report",
            true,
            true,
            NAME_ORDER,
            &|| false,
        )
        .expect("completed");

        assert_eq!(stats.scanned_entries, 50_000);
        assert_eq!(items.len(), 5);
        assert_eq!(
            stats.materialized_rows, 5,
            "rejected entries MUST NOT construct ExplorerFileItem display rows"
        );
    }

    #[test]
    fn r2_slow_cold_read_never_stalls_navigation_and_rapid_filter_coalesces_to_latest() {
        let slow_entered = Arc::new(Barrier::new(2));
        let slow_release = Arc::new(Mutex::new(false));
        let slow_cv = Arc::new(Condvar::new());

        struct ReleaseGuard(Arc<Mutex<bool>>, Arc<Condvar>);
        impl Drop for ReleaseGuard {
            fn drop(&mut self) {
                *self.0.lock() = true;
                self.1.notify_all();
            }
        }

        let dir_fast = synthetic_large_directory(50_000);
        let dir_fast_enum = Arc::clone(&dir_fast);
        let slow_entered_cb = Arc::clone(&slow_entered);
        let slow_release_cb = Arc::clone(&slow_release);
        let slow_cv_cb = Arc::clone(&slow_cv);

        let worker = AsyncFolderWorker::with_enumerator(
            Arc::new(move |path| {
                if path.eq_ignore_ascii_case(r"Z:\SlowCold") {
                    slow_entered_cb.wait();
                    let mut g = slow_release_cb.lock();
                    while !*g {
                        slow_cv_cb.wait(&mut g);
                    }
                    Some(SnapshotDirectory {
                        status: DirectoryEnumerationStatus::Success,
                        entries: vec![SnapshotDirectoryEntry {
                            name: "stale_slow.txt".encode_utf16().collect(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                } else {
                    Some((*dir_fast_enum).clone())
                }
            }),
            Arc::new(|_| true),
        );
        // Declared AFTER `worker` so drop order releases the blocked slow enumerator BEFORE
        // `worker`'s Drop joins worker threads.
        let _release_guard = ReleaseGuard(Arc::clone(&slow_release), Arc::clone(&slow_cv));

        // 1) Start a cold read on slow device Z:\SlowCold (epoch 1) — returns immediately.
        let t_submit = Instant::now();
        let slow_req = worker.submit_load(load_request(0, r"Z:\SlowCold"));
        assert!(t_submit.elapsed() < Duration::from_millis(50));
        slow_entered.wait();

        // 2) Navigate away to fast location C:\Fast (epoch 2) while Z:\SlowCold is stalled!
        let fast_req = worker.submit_load(load_request(0, r"C:\Fast"));
        assert_ne!(slow_req, fast_req);

        // Fast location completes while Z:\SlowCold is STILL blocked.
        let fast = settled("the fast navigation", || worker.take_load(0)).expect("rows");
        assert_eq!(fast.request_id, fast_req);

        // 3) Burst rapid filter edits on 50,000-row listing; only latest edit settles cleanly.
        let mut last_filter_req = 0;
        for q in ["d", "do", "doc", "nee", "needle_report_20007"] {
            last_filter_req = worker.submit_filter(filter_request(0, &dir_fast, q));
        }
        let final_filter = settled("the latest filter", || worker.take_filter(0)).expect("rows");
        assert_eq!(final_filter.request_id, last_filter_req);

        // Release slow enumerator; its superseded request MUST NOT emit a completion!
        {
            *slow_release.lock() = true;
            slow_cv.notify_all();
        }
        std::thread::sleep(Duration::from_millis(40));

        assert!(
            worker.take_load(0).is_none(),
            "stale slow enumerator delivered after navigation"
        );
        assert_eq!(final_filter.items.len(), 1);
        assert_eq!(final_filter.items[0].name, "needle_report_20007.txt");
        assert_eq!(final_filter.stats.materialized_rows, 1);
    }

    fn load_request(pane: usize, path: &str) -> FolderLoadRequest {
        FolderLoadRequest {
            pane_idx: pane,
            pane_epoch: 1,
            path: path.to_owned(),
            preserve_interaction: false,
            show_ext: true,
            show_hidden: true,
            order: NAME_ORDER,
            listing: None,
        }
    }

    fn filter_request(
        pane: usize,
        dir: &Arc<SnapshotDirectory>,
        query: &str,
    ) -> FolderFilterRequest {
        FolderFilterRequest {
            pane_idx: pane,
            pane_epoch: 1,
            path: r"C:\Big".to_owned(),
            source: FolderListingSource::Local(Arc::clone(dir)),
            source_refreshed: false,
            effective_query: query.to_owned(),
            trimmed_query: query.to_owned(),
            show_ext: true,
            show_hidden: true,
            order: NAME_ORDER,
        }
    }

    fn settled<T>(what: &str, mut take: impl FnMut() -> Option<FolderOutcome<T>>) -> Option<T> {
        let mut outcome = None;
        wait_for(what, || {
            outcome = take();
            outcome.is_some()
        });
        outcome.and_then(FolderOutcome::ready)
    }

    fn small_listing() -> Option<SnapshotDirectory> {
        Some((*synthetic_large_directory(3)).clone())
    }

    #[test]
    fn r4_loader_and_filter_start_failures_settle_apart_and_recover() {
        let dir = synthetic_large_directory(300);
        for loads_fail in [true, false] {
            let failing = Arc::new(AtomicUsize::new(usize::MAX));
            let broken = lifetime_with_failures(16, &failing);
            let healthy = lifetime_with_failures(16, &Arc::default());
            let (load_lifetime, filter_lifetime) = if loads_fail {
                (broken, healthy)
            } else {
                (healthy, broken)
            };
            let worker = AsyncFolderWorker::with_lifetimes(
                Arc::new(|_| small_listing()),
                Arc::new(|_| true),
                load_lifetime,
                filter_lifetime,
            );
            worker.submit_load(load_request(0, r"C:\A"));
            worker.submit_filter(filter_request(0, &dir, "document"));
            let load = settled("the load", || worker.take_load(0));
            let filter = settled("the filter", || worker.take_filter(0));
            assert_eq!(load.is_none(), loads_fail);
            assert_eq!(filter.is_none(), !loads_fail);
            assert!(!worker.has_outstanding());

            // The next request starts a worker as soon as the system allows it.
            failing.store(0, Ordering::SeqCst);
            worker.submit_load(load_request(0, r"C:\A"));
            worker.submit_filter(filter_request(0, &dir, "document"));
            assert!(settled("the retried load", || worker.take_load(0)).is_some());
            assert!(settled("the retried filter", || worker.take_filter(0)).is_some());
        }
    }

    #[test]
    fn r4_panicking_reads_settle_and_the_lane_survives() {
        let worker = AsyncFolderWorker::with_enumerator(
            Arc::new(|path| {
                assert!(!path.contains("Panic"), "injected enumerator panic");
                small_listing()
            }),
            Arc::new(|_| true),
        );
        for _ in 0..4 {
            worker.submit_load(load_request(0, r"C:\Panic"));
            assert!(settled("the crashed load", || worker.take_load(0)).is_none());
        }
        worker.submit_load(load_request(0, r"C:\Healthy"));
        let ready = settled("the healthy load", || worker.take_load(0)).expect("rows");
        assert_eq!(ready.items.len(), 3);
        assert!(worker.live_load_workers() <= K_LOAD_WORKERS);
    }

    #[test]
    fn r5_slow_receiver_retains_one_listing_per_pane_and_kind_and_settles_once() {
        let listings: Arc<Mutex<Vec<std::sync::Weak<SnapshotDirectory>>>> = Arc::default();
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        let worker = AsyncFolderWorker::with_enumerator(
            Arc::new(|_| small_listing()),
            // Every wake is lost.
            Arc::new(move |_| {
                w.fetch_add(1, Ordering::SeqCst);
                false
            }),
        );
        let mut last = [0, 0];
        for round in 1..=6 {
            for (pane, last) in last.iter_mut().enumerate() {
                let listing = synthetic_large_directory(1_000);
                listings.lock().push(Arc::downgrade(&listing));
                let mut request = load_request(pane, r"C:\Big");
                request.listing = Some(listing);
                *last = worker.submit_load(request);
            }
            // Let both finish and stay uncollected while newer loads arrive.
            wait_for("both loads", || wakes.load(Ordering::SeqCst) == round * 2);
            wait_for("obsolete listings to be freed", || {
                listings
                    .lock()
                    .iter()
                    .filter(|l| l.strong_count() > 0)
                    .count()
                    <= 2
            });
        }
        for (pane, last) in last.into_iter().enumerate() {
            assert!(worker.has_outstanding());
            let ready = settled("the latest load", || worker.take_load(pane)).expect("rows");
            assert_eq!(ready.request_id, last);
            assert!(worker.take_load(pane).is_none(), "settled twice");
        }
        assert!(!worker.has_outstanding());

        // Invalidation drops an uncollected listing and lets the poll stop.
        worker.submit_load(load_request(0, r"C:\Gone"));
        wait_for("the abandoned load", || wakes.load(Ordering::SeqCst) == 13);
        worker.invalidate_pane(0);
        assert!(worker.take_load(0).is_none());
        assert!(!worker.has_outstanding());
    }

    #[test]
    fn r6_close_is_prompt_while_every_loader_is_blocked_and_late_reads_stay_silent() {
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(Arc::clone(&gate));
        let lifetime = lifetime_with_failures(8, &Arc::default());
        let wakes = Arc::new(AtomicUsize::new(0));
        let mut refused = 0;
        for _ in 0..6 {
            let (g, w) = (Arc::clone(&gate), Arc::clone(&wakes));
            let worker = AsyncFolderWorker::with_lifetimes(
                Arc::new(move |_| {
                    g.pass();
                    small_listing()
                }),
                Arc::new(move |_| {
                    w.fetch_add(1, Ordering::SeqCst);
                    true
                }),
                lifetime.clone(),
                WorkerLifetimeConfig::default(),
            );
            let before = gate.entered();
            worker.submit_load(load_request(0, r"Z:\A"));
            worker.submit_load(load_request(1, r"Z:\B"));
            if worker.live_load_workers() == 0 {
                // The process-wide limit is reached: refuse with a retryable failure.
                assert!(settled("the refusal", || worker.take_load(0)).is_none());
                refused += 1;
                continue;
            }
            wait_for("two blocked reads", || gate.entered() == before + 2);
            // Navigating away from both stuck reads still gets a worker each.
            worker.submit_load(load_request(0, r"Z:\C"));
            worker.submit_load(load_request(1, r"Z:\D"));
            wait_for("the replacements", || gate.entered() == before + 4);
            assert_eq!(worker.live_load_workers(), K_MAX_LOAD_WORKERS);
            let t = Instant::now();
            drop(worker);
            assert!(t.elapsed() < Duration::from_millis(500), "close waited");
        }
        assert_eq!(refused, 4);
        assert_eq!(lifetime.budget.retired(), 8);
        let wakes_at_close = wakes.load(Ordering::SeqCst);
        gate.open();
        wait_for("the reads to return", || lifetime.budget.retired() == 0);
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_at_close);
    }

    #[test]
    fn r6_loads_that_no_worker_can_start_expire_as_retryable() {
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(Arc::clone(&gate));
        let g = Arc::clone(&gate);
        let worker = AsyncFolderWorker::with_enumerator(
            Arc::new(move |path| {
                if path.starts_with('Z') {
                    g.pass();
                }
                small_listing()
            }),
            Arc::new(|_| true),
        );
        for n in 1..=K_MAX_LOAD_WORKERS {
            worker.submit_load(load_request(0, r"Z:\Stuck"));
            wait_for("a blocked read", || gate.entered() == n);
        }
        worker.submit_load(load_request(0, r"C:\Next"));
        worker.expire_unstarted(Instant::now());
        assert!(worker.take_load(0).is_none());
        worker.expire_unstarted(Instant::now() + K_WORKER_ADMISSION_TIMEOUT);
        assert!(matches!(worker.take_load(0), Some(FolderOutcome::Failed)));

        gate.open();
        wait_for("surplus loaders to leave", || {
            worker.live_load_workers() == K_LOAD_WORKERS
        });
        worker.submit_load(load_request(0, r"C:\Next"));
        assert!(settled("the retry", || worker.take_load(0)).is_some());
    }
}
