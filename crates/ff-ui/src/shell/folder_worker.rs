//! Bounded off-UI worker for cold/disconnected local directory fallback reads
//! and large folder filtering (R2: interactive listing operations).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;

use ff_protocol::snapshot_format::SnapshotDirectory;
use ff_search::needle::is_ascii_u16;
use ff_search::query::{Candidate, CandidateView, FilterRegistry, parse_query};
use ff_ui_core::explorer_types::{ExplorerFileItem, ExplorerSortField, SearchMatchTier};
use ff_ui_win32::util::from_wide;
use parking_lot::{Condvar, Mutex};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

use super::engine_client::{EngineClient, SnapshotReadResult};
use super::file_list_view::FileListView;
use super::helpers::snapshot_entry_to_explorer_item;

/// Threshold above which folder filtering is dispatched to the off-UI filter worker
/// rather than running synchronously on the UI thread.
pub const K_ASYNC_FOLDER_FILTER_THRESHOLD: usize = 256;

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
    sort_field: ExplorerSortField,
    sort_ascending: bool,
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

    FileListView::sort_items(&mut matched_items, sort_field, sort_ascending);
    if is_cancelled() {
        return None;
    }

    Some((matched_items, stats))
}

#[derive(Clone)]
pub struct FolderLoadRequest {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub request_id: u64,
    pub path: String,
    pub preserve_interaction: bool,
    pub show_ext: bool,
    pub show_hidden: bool,
    pub sort_field: ExplorerSortField,
    pub sort_ascending: bool,
}

pub struct FolderLoadResult {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub request_id: u64,
    pub path: String,
    pub preserve_interaction: bool,
    pub show_ext: bool,
    pub show_hidden: bool,
    pub directory: Option<Arc<SnapshotDirectory>>,
    pub items: Vec<ExplorerFileItem>,
}

#[derive(Clone)]
pub struct FolderFilterRequest {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub request_id: u64,
    pub path: String,
    pub source: FolderListingSource,
    pub effective_query: String,
    pub trimmed_query: String,
    pub show_ext: bool,
    pub show_hidden: bool,
    pub sort_field: ExplorerSortField,
    pub sort_ascending: bool,
}

pub struct FolderFilterResult {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub request_id: u64,
    pub path: String,
    pub trimmed_query: String,
    pub items: Vec<ExplorerFileItem>,
    pub stats: FolderFilterStats,
}

pub enum FolderWorkerCompletion {
    Load(FolderLoadResult),
    Filter(FolderFilterResult),
}

pub type DirectoryEnumeratorFn = Arc<dyn Fn(&str) -> Option<SnapshotDirectory> + Send + Sync>;
pub type WorkerCompletionSink = Arc<dyn Fn(FolderWorkerCompletion) + Send + Sync>;

struct LoadQueueState {
    pending: [Option<FolderLoadRequest>; 2],
    next_pane_rr: usize,
    shutdown: bool,
}

struct FilterQueueState {
    pending: [Option<FolderFilterRequest>; 2],
    next_pane_rr: usize,
    shutdown: bool,
}

/// Bounded latest-request background worker for slow local folder reads and
/// large folder filtering.
pub struct AsyncFolderWorker {
    load_state: Arc<(Mutex<LoadQueueState>, Condvar)>,
    filter_state: Arc<(Mutex<FilterQueueState>, Condvar)>,
    latest_load_req: Arc<[AtomicU64; 2]>,
    latest_filter_req: Arc<[AtomicU64; 2]>,
    stopped: Arc<AtomicBool>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl AsyncFolderWorker {
    /// Creates a worker using the default Win32 local fallback directory enumerator.
    #[must_use]
    pub fn new(on_complete: WorkerCompletionSink) -> Self {
        Self::with_enumerator(
            Arc::new(EngineClient::enum_directory_local_fallback),
            on_complete,
        )
    }

    /// Creates a worker with a custom directory enumerator (used for deterministic
    /// delayed/stalled device testing).
    #[must_use]
    pub fn with_enumerator(
        enumerator: DirectoryEnumeratorFn,
        on_complete: WorkerCompletionSink,
    ) -> Self {
        let load_state = Arc::new((
            Mutex::new(LoadQueueState {
                pending: [None, None],
                next_pane_rr: 0,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let filter_state = Arc::new((
            Mutex::new(FilterQueueState {
                pending: [None, None],
                next_pane_rr: 0,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let latest_load_req = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let latest_filter_req = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let stopped = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::with_capacity(3);

        // Two bounded load workers so a stalled slow device on one navigation cannot
        // block fallback enumeration for a newly navigated location.
        for worker_idx in 0..2 {
            let ls = Arc::clone(&load_state);
            let lr = Arc::clone(&latest_load_req);
            let stop = Arc::clone(&stopped);
            let enum_fn = Arc::clone(&enumerator);
            let sink = Arc::clone(&on_complete);
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("ff-folder-load-{worker_idx}"))
                .spawn(move || {
                    load_worker_loop(&ls, &lr, &stop, &enum_fn, &sink);
                })
            {
                threads.push(h);
            }
        }

        // Dedicated filter worker: never blocks on disk I/O, cancels mid-scan on supersession.
        {
            let fs = Arc::clone(&filter_state);
            let fr = Arc::clone(&latest_filter_req);
            let stop = Arc::clone(&stopped);
            let sink = Arc::clone(&on_complete);
            if let Ok(h) = std::thread::Builder::new()
                .name("ff-folder-filter".to_owned())
                .spawn(move || {
                    filter_worker_loop(&fs, &fr, &stop, &sink);
                })
            {
                threads.push(h);
            }
        }

        Self {
            load_state,
            filter_state,
            latest_load_req,
            latest_filter_req,
            stopped,
            threads: Mutex::new(threads),
        }
    }

    /// Submits a latest-request local fallback enumeration for `pane_idx`.
    /// Any unstarted prior load request for `pane_idx` is immediately superseded.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_load(
        &self,
        pane_idx: usize,
        pane_epoch: u64,
        path: String,
        preserve_interaction: bool,
        show_ext: bool,
        show_hidden: bool,
        sort_field: ExplorerSortField,
        sort_ascending: bool,
    ) -> u64 {
        let idx = pane_idx.min(1);
        let req_id = self.latest_load_req[idx].fetch_add(1, Ordering::AcqRel) + 1;
        let (lock, cv) = &*self.load_state;
        let mut st = lock.lock();
        if st.shutdown {
            return req_id;
        }
        st.pending[idx] = Some(FolderLoadRequest {
            pane_idx: idx,
            pane_epoch,
            request_id: req_id,
            path,
            preserve_interaction,
            show_ext,
            show_hidden,
            sort_field,
            sort_ascending,
        });
        cv.notify_one();
        req_id
    }

    /// Submits a latest-request folder filter for `pane_idx`.
    /// Any unstarted or in-progress filter for `pane_idx` is superseded immediately.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_filter(
        &self,
        pane_idx: usize,
        pane_epoch: u64,
        path: String,
        source: FolderListingSource,
        effective_query: String,
        trimmed_query: String,
        show_ext: bool,
        show_hidden: bool,
        sort_field: ExplorerSortField,
        sort_ascending: bool,
    ) -> u64 {
        let idx = pane_idx.min(1);
        let req_id = self.latest_filter_req[idx].fetch_add(1, Ordering::AcqRel) + 1;
        let (lock, cv) = &*self.filter_state;
        let mut st = lock.lock();
        if st.shutdown {
            return req_id;
        }
        st.pending[idx] = Some(FolderFilterRequest {
            pane_idx: idx,
            pane_epoch,
            request_id: req_id,
            path,
            source,
            effective_query,
            trimmed_query,
            show_ext,
            show_hidden,
            sort_field,
            sort_ascending,
        });
        cv.notify_one();
        req_id
    }

    /// Cancels any pending or in-flight load & filter requests for `pane_idx`.
    pub fn invalidate_pane(&self, pane_idx: usize) {
        let idx = pane_idx.min(1);
        self.latest_load_req[idx].fetch_add(1, Ordering::AcqRel);
        self.latest_filter_req[idx].fetch_add(1, Ordering::AcqRel);
        {
            let mut st = self.load_state.0.lock();
            st.pending[idx] = None;
        }
        {
            let mut st = self.filter_state.0.lock();
            st.pending[idx] = None;
        }
    }

    /// Cancels pending or in-flight filter work for `pane_idx` without touching load work.
    pub fn invalidate_filter(&self, pane_idx: usize) {
        let idx = pane_idx.min(1);
        self.latest_filter_req[idx].fetch_add(1, Ordering::AcqRel);
        let mut st = self.filter_state.0.lock();
        st.pending[idx] = None;
    }

    /// Returns the latest load request id issued for `pane_idx`.
    #[must_use]
    pub fn latest_load_request_id(&self, pane_idx: usize) -> u64 {
        self.latest_load_req[pane_idx.min(1)].load(Ordering::Acquire)
    }

    /// Returns the latest filter request id issued for `pane_idx`.
    #[must_use]
    pub fn latest_filter_request_id(&self, pane_idx: usize) -> u64 {
        self.latest_filter_req[pane_idx.min(1)].load(Ordering::Acquire)
    }

    /// Signals shutdown and joins all worker threads.
    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        for idx in 0..2 {
            self.latest_load_req[idx].fetch_add(1, Ordering::AcqRel);
            self.latest_filter_req[idx].fetch_add(1, Ordering::AcqRel);
        }
        {
            let (lock, cv) = &*self.load_state;
            let mut st = lock.lock();
            st.shutdown = true;
            st.pending = [None, None];
            cv.notify_all();
        }
        {
            let (lock, cv) = &*self.filter_state;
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

impl Drop for AsyncFolderWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn load_worker_loop(
    state: &(Mutex<LoadQueueState>, Condvar),
    latest_req: &[AtomicU64; 2],
    stopped: &AtomicBool,
    enumerator: &DirectoryEnumeratorFn,
    on_complete: &WorkerCompletionSink,
) {
    let (lock, cv) = state;
    loop {
        let req = {
            let mut st = lock.lock();
            loop {
                if st.shutdown {
                    return;
                }
                let start = st.next_pane_rr & 1;
                let picked = if let Some(r) = st.pending[start].take() {
                    st.next_pane_rr = start ^ 1;
                    Some(r)
                } else if let Some(r) = st.pending[start ^ 1].take() {
                    st.next_pane_rr = start;
                    Some(r)
                } else {
                    None
                };
                if let Some(r) = picked {
                    break r;
                }
                cv.wait(&mut st);
            }
        };

        let idx = req.pane_idx.min(1);
        if stopped.load(Ordering::Acquire)
            || latest_req[idx].load(Ordering::Acquire) != req.request_id
        {
            continue;
        }

        let dir_opt = enumerator(&req.path).map(Arc::new);
        if stopped.load(Ordering::Acquire)
            || latest_req[idx].load(Ordering::Acquire) != req.request_id
        {
            continue;
        }

        let mut items = Vec::new();
        if let Some(ref dir) = dir_opt
            && dir.status == ff_protocol::snapshot_format::DirectoryEnumerationStatus::Success
        {
            items.reserve(dir.entries.len());
            for (i, entry) in dir.entries.iter().enumerate() {
                if (i & 0x3FF) == 0
                    && (stopped.load(Ordering::Acquire)
                        || latest_req[idx].load(Ordering::Acquire) != req.request_id)
                {
                    break;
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
            if stopped.load(Ordering::Acquire)
                || latest_req[idx].load(Ordering::Acquire) != req.request_id
            {
                continue;
            }
            FileListView::sort_items(&mut items, req.sort_field, req.sort_ascending);
        }

        if stopped.load(Ordering::Acquire)
            || latest_req[idx].load(Ordering::Acquire) != req.request_id
        {
            continue;
        }

        on_complete(FolderWorkerCompletion::Load(FolderLoadResult {
            pane_idx: idx,
            pane_epoch: req.pane_epoch,
            request_id: req.request_id,
            path: req.path,
            preserve_interaction: req.preserve_interaction,
            show_ext: req.show_ext,
            show_hidden: req.show_hidden,
            directory: dir_opt,
            items,
        }));
    }
}

fn filter_worker_loop(
    state: &(Mutex<FilterQueueState>, Condvar),
    latest_req: &[AtomicU64; 2],
    stopped: &AtomicBool,
    on_complete: &WorkerCompletionSink,
) {
    let (lock, cv) = state;
    loop {
        let req = {
            let mut st = lock.lock();
            loop {
                if st.shutdown {
                    return;
                }
                let start = st.next_pane_rr & 1;
                let picked = if let Some(r) = st.pending[start].take() {
                    st.next_pane_rr = start ^ 1;
                    Some(r)
                } else if let Some(r) = st.pending[start ^ 1].take() {
                    st.next_pane_rr = start;
                    Some(r)
                } else {
                    None
                };
                if let Some(r) = picked {
                    break r;
                }
                cv.wait(&mut st);
            }
        };

        let idx = req.pane_idx.min(1);
        let is_cancelled = || {
            stopped.load(Ordering::Acquire)
                || latest_req[idx].load(Ordering::Acquire) != req.request_id
        };
        if is_cancelled() {
            continue;
        }

        let Some(dir) = req.source.directory() else {
            continue;
        };
        let Some((items, stats)) = filter_directory_borrowed(
            dir,
            &req.path,
            &req.effective_query,
            &req.trimmed_query,
            req.show_ext,
            req.show_hidden,
            req.sort_field,
            req.sort_ascending,
            &is_cancelled,
        ) else {
            continue;
        };

        if is_cancelled() {
            continue;
        }

        on_complete(FolderWorkerCompletion::Filter(FolderFilterResult {
            pane_idx: idx,
            pane_epoch: req.pane_epoch,
            request_id: req.request_id,
            path: req.path,
            trimmed_query: req.trimmed_query,
            items,
            stats,
        }));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    use ff_protocol::snapshot_format::{DirectoryEnumerationStatus, SnapshotDirectoryEntry};

    use super::*;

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
            ExplorerSortField::Name,
            true,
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

        let completions: Arc<Mutex<Vec<FolderWorkerCompletion>>> = Arc::new(Mutex::new(Vec::new()));
        let comp_cv = Arc::new(Condvar::new());
        let comp_cb = Arc::clone(&completions);
        let comp_cv_cb = Arc::clone(&comp_cv);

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
            Arc::new(move |done| {
                comp_cb.lock().push(done);
                comp_cv_cb.notify_all();
            }),
        );
        // Declared AFTER `worker` so drop order releases the blocked slow enumerator BEFORE
        // `worker`'s Drop joins worker threads.
        let _release_guard = ReleaseGuard(Arc::clone(&slow_release), Arc::clone(&slow_cv));

        // 1) Start a cold read on slow device Z:\SlowCold (epoch 1) — returns immediately.
        let t_submit = Instant::now();
        let slow_req = worker.submit_load(
            0,
            1,
            r"Z:\SlowCold".to_owned(),
            false,
            true,
            true,
            ExplorerSortField::Name,
            true,
        );
        assert!(t_submit.elapsed() < Duration::from_millis(50));
        slow_entered.wait();

        // 2) Navigate away to fast location C:\Fast (epoch 2) while Z:\SlowCold is stalled!
        let fast_req = worker.submit_load(
            0,
            2,
            r"C:\Fast".to_owned(),
            false,
            true,
            true,
            ExplorerSortField::Name,
            true,
        );
        assert_ne!(slow_req, fast_req);

        // Fast location completes while Z:\SlowCold is STILL blocked.
        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut g = completions.lock();
            while !g
                .iter()
                .any(|c| matches!(c, FolderWorkerCompletion::Load(r) if r.request_id == fast_req))
            {
                assert!(
                    !comp_cv.wait_until(&mut g, deadline).timed_out(),
                    "fast navigation stalled behind slow enumerator"
                );
            }
        }

        // 3) Burst rapid filter edits on 50,000-row listing; only latest edit settles cleanly.
        let source = FolderListingSource::Local(Arc::clone(&dir_fast));
        let mut last_filter_req = 0;
        for q in ["d", "do", "doc", "nee", "needle_report_20007"] {
            last_filter_req = worker.submit_filter(
                0,
                2,
                r"C:\Fast".to_owned(),
                source.clone(),
                q.to_owned(),
                q.to_owned(),
                true,
                true,
                ExplorerSortField::Name,
                true,
            );
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut g = completions.lock();
            while !g.iter().any(
                |c| matches!(c, FolderWorkerCompletion::Filter(r) if r.request_id == last_filter_req),
            ) {
                assert!(
                    !comp_cv.wait_until(&mut g, deadline).timed_out(),
                    "latest filter did not settle"
                );
            }
        }

        // Release slow enumerator; its superseded request MUST NOT emit a completion!
        {
            *slow_release.lock() = true;
            slow_cv.notify_all();
        }
        std::thread::sleep(Duration::from_millis(40));

        let g = completions.lock();
        assert!(
            !g.iter()
                .any(|c| matches!(c, FolderWorkerCompletion::Load(r) if r.request_id == slow_req)),
            "stale slow enumerator delivered after navigation"
        );
        let final_filter = g
            .iter()
            .rev()
            .find_map(|c| match c {
                FolderWorkerCompletion::Filter(r) if r.request_id == last_filter_req => Some(r),
                _ => None,
            })
            .expect("final filter completion");
        assert_eq!(final_filter.items.len(), 1);
        assert_eq!(final_filter.items[0].name, "needle_report_20007.txt");
        assert_eq!(final_filter.stats.materialized_rows, 1);
    }
}
