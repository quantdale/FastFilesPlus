//! Fluent 2 Storage Analytics Dashboard (`StorageAnalysisView.*`), implementing
//! [`StorageAnalysisHost`] with drive health cards, 5-column KPI strip,
//! interactive category proportion bar + chips, and virtualized leaderboards
//! with recursive per-category cross-filtering.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use ff_protocol::windows_path::windows_path_equal;
use ff_ui_core::seams::display_path::compact_path_label;
use ff_ui_core::seams::treemap_semantics::treemap_format_size;
use ff_ui_core::storage::{
    AllocationCoverage, CategorySummary, CushionTreemap, ScanCoverageStatus, Shared,
    StorageCategoryRuleset, StorageRankingKey, StorageRankingSnapshot, StorageTree,
    compute_storage_ranking_snapshot_cancellable, format_node_allocated_label,
    format_summary_allocated_label,
};
use ff_ui_core::ui_theme::{RectF, UiTheme};
use ff_ui_win32::d2d_renderer::{D2DRenderer, TextStyle};
use ff_ui_win32::drive_info::{
    DriveMetadata, find_drive_metadata_for_path, query_all_drive_metadata,
};
use ff_ui_win32::ui_style::{
    draw_rounded_rect, draw_text_at, draw_text_centered, fill_rounded_rect, to_d2d_color,
    to_d2d_rect,
};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct2D::{ID2D1Brush, ID2D1DeviceContext};
use windows::Win32::Graphics::Gdi::{ClientToScreen, InvalidateRect};
use windows_core::Interface;

use crate::shell_bridge::{
    BridgeDriveMetadata, BridgeFileItem, BridgeHwnd, BridgePoint, BridgeRectF,
    StorageAnalysisCallbacks, StorageAnalysisHost,
};
use crate::worker_lane::{WorkerLifetimeConfig, WorkerSpawner};

const K_MAX_LEADERBOARD_ROWS: usize = 200;
/// Maximum number of `(tree_generation, ruleset_revision, category_filter, use_allocated)`
/// ranking snapshots retained in the LRU cache (S7).
pub const K_MAX_RANKING_CACHE_VARIANTS: usize = 8;
const K_ROW_HEIGHT: f32 = 34.0;
const K_HEADER_HEIGHT: f32 = 52.0;
const K_SCOPE_PICKER_MIN_WIDTH: f32 = 110.0;
const K_KPI_MIN_WIDTH: f32 = 132.0;
const K_KPI_HEIGHT: f32 = 66.0;

/// Public read-only summary of a materialized leaderboard row for verification & diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaderboardRowSummary {
    pub node_idx: u32,
    pub ext_id: u16,
    pub is_dir: bool,
    pub name: String,
    pub secondary_text: String,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub estimated_allocated_bytes: u64,
    pub allocation_coverage: AllocationCoverage,
    pub bar_ratio: f32,
    pub size_label: String,
}

/// Diagnostic metrics for off-paint storage ranking, bounded caching, and scratch memory (S7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StorageRankingStats {
    pub completed_jobs: u64,
    pub cancelled_jobs: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub full_tree_passes_on_paint: u64,
    pub last_scratch_bytes: usize,
    pub peak_scratch_bytes: usize,
    pub cached_variants: usize,
    pub cached_bytes: usize,
    pub pending: bool,
    /// Rankings that could not be computed because no worker started or the worker failed.
    pub failed_jobs: u64,
}

struct RankingRequest {
    key: StorageRankingKey,
    tree: Arc<StorageTree>,
    ruleset: Arc<StorageCategoryRuleset>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct RankingWorkerShared {
    pending_request: Option<RankingRequest>,
    active_cancel: Option<Arc<AtomicBool>>,
    ready_snapshot: Option<StorageRankingSnapshot>,
    /// The request whose computation failed while it was still wanted.
    failed_key: Option<StorageRankingKey>,
    /// Whether a worker exists that will look at `pending_request` again.
    worker_live: bool,
    failed_jobs: u64,
    callbacks: Option<Arc<StorageAnalysisCallbacks>>,
    stop: bool,
    completed_jobs: u64,
    cancelled_jobs: u64,
    last_scratch_bytes: usize,
    peak_scratch_bytes: usize,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaderboardTab {
    LargestFiles = 0,
    LargestFolders = 1,
    RecentLarge = 2,
    FileExtensions = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HitKind {
    #[default]
    None,
    ScopePicker,
    MetricLogical,
    MetricAllocated,
    ScanOrCancel,
    OpenDiskMap,
    DriveCardAnalyze,
    DriveCardDiskMap,
    KpiLargestFolder,
    CategoryBarSegment,
    CategoryChip,
    ClearCategoryFilter,
    LeaderboardTabBtn,
    LeaderboardRow,
    RetryRanking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct HitTarget {
    kind: HitKind,
    index: i32,
}

#[derive(Debug, Clone, Copy, Default)]
struct DriveCardLayout {
    drive_index: usize,
    card_rect: RectF,
    analyze_rect: RectF,
    disk_map_rect: RectF,
}

#[derive(Debug, Clone, Copy, Default)]
struct CategorySegmentLayout {
    category_index: u8,
    percent: f32,
    bar_rect: RectF,
    chip_rect: RectF,
}

#[derive(Debug, Clone, Default)]
struct LeaderboardRow {
    node_idx: u32,
    ext_id: u16,
    is_dir: bool,
    is_cloud_placeholder: bool,
    is_sparse_or_compressed: bool,
    is_partial: bool,
    is_hard_link_alias: bool,
    is_identity_uncertain: bool,
    name: String,
    secondary_text: String,
    logical_bytes: u64,
    allocated_bytes: u64,
    estimated_allocated_bytes: u64,
    allocated_known: bool,
    allocation_coverage: AllocationCoverage,
    modified_time: u64,
    bar_ratio: f32,
}

impl LeaderboardRow {
    fn format_size_label(&self, use_allocated: bool) -> String {
        if !use_allocated {
            return if self.is_partial {
                format!("{} (partial)", treemap_format_size(self.logical_bytes))
            } else {
                treemap_format_size(self.logical_bytes)
            };
        }
        if !self.is_dir && self.is_hard_link_alias {
            return "0 B (shared)".to_owned();
        }
        format_summary_allocated_label(
            self.allocated_bytes,
            self.estimated_allocated_bytes,
            self.allocation_coverage,
            self.is_identity_uncertain,
            self.is_partial,
            self.logical_bytes,
        )
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ScrollbarState {
    viewport: RectF,
    content_height: f32,
    scroll_y: f32,
    max_scroll_y: f32,
    hovered: bool,
    dragging: bool,
    drag_grab_offset_y: f32,
}

impl ScrollbarState {
    const TRACK_HIT_WIDTH: f32 = 14.0;

    fn set_metrics(&mut self, vp: RectF, total_height: f32) {
        self.viewport = vp;
        self.content_height = total_height.max(0.0);
        let vp_h = (vp.bottom - vp.top).max(0.0);
        self.max_scroll_y = (self.content_height - vp_h).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y);
    }

    fn scroll_by_wheel(&mut self, wheel_delta: i32, step_dip: f32) -> bool {
        if self.max_scroll_y <= 0.5 {
            return false;
        }
        let notches = -(wheel_delta as f32 / 120.0);
        let next = (self.scroll_y + notches * step_dip).clamp(0.0, self.max_scroll_y);
        if (next - self.scroll_y).abs() > 0.1 {
            self.scroll_y = next;
            true
        } else {
            false
        }
    }

    fn ensure_visible(&mut self, top_dip: f32, bottom_dip: f32, pad_dip: f32) {
        let vp_h = (self.viewport.bottom - self.viewport.top).max(0.0);
        if top_dip - pad_dip < self.scroll_y {
            self.scroll_y = (top_dip - pad_dip).clamp(0.0, self.max_scroll_y);
        } else if bottom_dip + pad_dip > self.scroll_y + vp_h {
            self.scroll_y = (bottom_dip + pad_dip - vp_h).clamp(0.0, self.max_scroll_y);
        }
    }

    fn visible(&self) -> bool {
        self.max_scroll_y > 0.5
    }

    fn track_rect(&self) -> RectF {
        RectF::new(
            (self.viewport.right - Self::TRACK_HIT_WIDTH).max(self.viewport.left),
            self.viewport.top,
            self.viewport.right,
            self.viewport.bottom,
        )
    }

    fn thumb_rect(&self) -> RectF {
        let tr = self.track_rect();
        let tr_h = (tr.bottom - tr.top).max(1.0);
        let vp_h = (self.viewport.bottom - self.viewport.top).max(1.0);
        let thumb_h = ((vp_h / self.content_height.max(1.0)) * tr_h)
            .max(24.0)
            .min(tr_h);
        let ratio = if self.max_scroll_y > 0.0 {
            self.scroll_y / self.max_scroll_y
        } else {
            0.0
        };
        let top = tr.top + ratio * (tr_h - thumb_h);
        let w = if self.hovered || self.dragging {
            6.0
        } else {
            4.0
        };
        RectF::new(tr.right - 3.0 - w, top, tr.right - 3.0, top + thumb_h)
    }

    fn hit_test_track(&self, x: f32, y: f32) -> bool {
        self.visible() && self.track_rect().contains(x, y)
    }

    fn on_lbutton_down(&mut self, x: f32, y: f32) -> bool {
        if !self.hit_test_track(x, y) {
            return false;
        }
        let thumb = self.thumb_rect();
        if thumb.contains(x, y) {
            self.dragging = true;
            self.drag_grab_offset_y = y - thumb.top;
        } else {
            let tr = self.track_rect();
            let tr_h = (tr.bottom - tr.top).max(1.0);
            let thumb_h = thumb.bottom - thumb.top;
            let ratio = ((y - tr.top - thumb_h * 0.5) / (tr_h - thumb_h).max(1.0)).clamp(0.0, 1.0);
            self.scroll_y = ratio * self.max_scroll_y;
            self.dragging = true;
            self.drag_grab_offset_y = thumb_h * 0.5;
        }
        true
    }

    fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        if self.dragging {
            let tr = self.track_rect();
            let thumb = self.thumb_rect();
            let tr_h = (tr.bottom - tr.top).max(1.0);
            let thumb_h = thumb.bottom - thumb.top;
            let ratio = ((y - self.drag_grab_offset_y - tr.top) / (tr_h - thumb_h).max(1.0))
                .clamp(0.0, 1.0);
            self.scroll_y = ratio * self.max_scroll_y;
            return true;
        }
        let h = self.hit_test_track(x, y);
        if h != self.hovered {
            self.hovered = h;
            return true;
        }
        false
    }

    fn on_lbutton_up(&mut self) -> bool {
        if self.dragging {
            self.dragging = false;
            return true;
        }
        false
    }
}

/// Computes requests until none is left, then exits. A panic ends only the request that
/// caused it; a newer request still runs, and the failed one is reported if it is current.
fn run_ranking_worker(
    sync: &(Mutex<RankingWorkerShared>, Condvar),
    hwnd_raw: &AtomicIsize,
    before: impl Fn(StorageRankingKey),
) {
    let (lock, cv) = sync;
    loop {
        let req = {
            let mut st = lock.lock();
            let next = if st.stop {
                None
            } else {
                st.pending_request.take()
            };
            let Some(r) = next else {
                st.worker_live = false;
                cv.notify_all();
                return;
            };
            st.active_cancel = Some(Arc::clone(&r.cancel));
            r
        };

        let RankingRequest {
            key,
            tree,
            ruleset,
            cancel,
        } = req;
        let computed = catch_unwind(AssertUnwindSafe(|| {
            before(key);
            compute_storage_ranking_snapshot_cancellable(
                &tree,
                &ruleset,
                key.category_filter,
                key.use_allocated,
                K_MAX_LEADERBOARD_ROWS,
                || cancel.load(Ordering::Relaxed),
            )
        }));
        // Drop heavy tree & ruleset references before locking.
        drop(tree);
        drop(ruleset);

        let cb_to_notify = {
            let mut st = lock.lock();
            st.active_cancel = None;
            let wanted = !cancel.load(Ordering::Acquire) && !st.stop;
            let settled = match computed {
                Ok(Some(mut snap)) if wanted => {
                    st.completed_jobs = st.completed_jobs.saturating_add(1);
                    st.last_scratch_bytes = snap.scratch_bytes;
                    st.peak_scratch_bytes = st.peak_scratch_bytes.max(snap.scratch_bytes);
                    snap.key = Some(key);
                    st.ready_snapshot = Some(snap);
                    true
                }
                Ok(_) => {
                    st.cancelled_jobs = st.cancelled_jobs.saturating_add(1);
                    false
                }
                Err(_) => {
                    st.failed_jobs = st.failed_jobs.saturating_add(1);
                    if wanted {
                        st.failed_key = Some(key);
                    }
                    wanted
                }
            };
            cv.notify_all();
            settled.then(|| st.callbacks.clone()).flatten()
        };

        if let Some(cb) = cb_to_notify {
            (cb.on_request_repaint)();
        }
        let raw = hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Waking the owner window asynchronously from the ranking worker.
            unsafe {
                let _ = InvalidateRect(Some(HWND(raw as *mut c_void)), None, false);
            }
        }
    }
}

#[cfg(test)]
type RankingHook = Arc<dyn Fn(StorageRankingKey) + Send + Sync>;

/// Fluent 2 Storage Analytics dashboard view.
pub struct StorageAnalysisView {
    callbacks: Option<Arc<StorageAnalysisCallbacks>>,
    owner_hwnd: BridgeHwnd,
    owner_hwnd_raw: Arc<AtomicIsize>,
    last_dpi_scale: f32,

    drives: Vec<DriveMetadata>,
    scope_path: String,
    tree: Option<Arc<StorageTree>>,
    tree_generation: u64,
    category_ruleset: Arc<StorageCategoryRuleset>,

    scanning: bool,
    scan_files: u64,
    scan_folders: u64,
    scan_bytes: u64,

    use_allocated: bool,
    active_category_filter: i8,
    active_tab: LeaderboardTab,

    leaderboard_rows: Vec<LeaderboardRow>,
    tab_counts: [usize; 4],
    largest_folder_node_idx: u32,
    ranking_cache: VecDeque<StorageRankingSnapshot>,
    active_snapshot: Option<StorageRankingSnapshot>,
    ranking_pending: bool,
    in_flight_ranking_key: Option<StorageRankingKey>,
    ranking_sync: Arc<(Mutex<RankingWorkerShared>, Condvar)>,
    /// The current request, when it ended without a result. Only an explicit retry or a
    /// different request leaves this state; painting never does.
    failed_ranking_key: Option<StorageRankingKey>,
    ranking_spawner: WorkerSpawner,
    #[cfg(test)]
    before_ranking: Option<RankingHook>,
    cache_hits: u64,
    cache_misses: u64,
    full_tree_passes_on_paint: u64,

    bounds: RectF,
    scrollbar: ScrollbarState,
    content_height: f32,
    layout_dirty: bool,

    scope_picker_rect: RectF,
    metric_logical_rect: RectF,
    metric_allocated_rect: RectF,
    scan_button_rect: RectF,
    open_disk_map_rect: RectF,

    drives_title_y: f32,
    drive_cards: Vec<DriveCardLayout>,

    kpi_strip_rect: RectF,
    kpi_rects: [RectF; 5],

    cat_title_y: f32,
    clear_filter_rect: RectF,
    cat_bar_rect: RectF,
    category_layouts: Vec<CategorySegmentLayout>,

    leaderboard_tabs_y: f32,
    tab_rects: [RectF; 4],
    leaderboard_header_rect: RectF,
    leaderboard_rows_top_y: f32,
    content_left: f32,
    content_right: f32,

    hovered: HitTarget,
    pressed: HitTarget,
    selected_row: Option<usize>,
}

impl Drop for StorageAnalysisView {
    fn drop(&mut self) {
        // A running worker notices the cancellation within a few thousand nodes and exits.
        let (lock, cv) = &*self.ranking_sync;
        let mut st = lock.lock();
        st.stop = true;
        if let Some(cancel) = st.active_cancel.as_ref() {
            cancel.store(true, Ordering::Release);
        }
        let dropped = (st.pending_request.take(), st.ready_snapshot.take());
        st.callbacks = None;
        cv.notify_all();
        drop(st);
        drop(dropped);
    }
}

impl Default for StorageAnalysisView {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageAnalysisView {
    #[must_use]
    pub fn new() -> Self {
        Self {
            callbacks: None,
            owner_hwnd: BridgeHwnd(0),
            owner_hwnd_raw: Arc::new(AtomicIsize::new(0)),
            last_dpi_scale: 1.0,
            drives: Vec::new(),
            scope_path: String::new(),
            tree: None,
            tree_generation: 0,
            category_ruleset: Arc::new(StorageCategoryRuleset::from_defaults(0)),
            scanning: false,
            scan_files: 0,
            scan_folders: 0,
            scan_bytes: 0,
            use_allocated: false,
            active_category_filter: -1,
            active_tab: LeaderboardTab::LargestFiles,
            leaderboard_rows: Vec::new(),
            tab_counts: [0; 4],
            largest_folder_node_idx: u32::MAX,
            ranking_cache: VecDeque::with_capacity(K_MAX_RANKING_CACHE_VARIANTS),
            active_snapshot: None,
            ranking_pending: false,
            in_flight_ranking_key: None,
            ranking_sync: Arc::new((Mutex::new(RankingWorkerShared::default()), Condvar::new())),
            failed_ranking_key: None,
            ranking_spawner: WorkerLifetimeConfig::default().spawner,
            #[cfg(test)]
            before_ranking: None,
            cache_hits: 0,
            cache_misses: 0,
            full_tree_passes_on_paint: 0,
            bounds: RectF::default(),
            scrollbar: ScrollbarState::default(),
            content_height: 0.0,
            layout_dirty: true,
            scope_picker_rect: RectF::default(),
            metric_logical_rect: RectF::default(),
            metric_allocated_rect: RectF::default(),
            scan_button_rect: RectF::default(),
            open_disk_map_rect: RectF::default(),
            drives_title_y: 0.0,
            drive_cards: Vec::new(),
            kpi_strip_rect: RectF::default(),
            kpi_rects: [RectF::default(); 5],
            cat_title_y: 0.0,
            clear_filter_rect: RectF::default(),
            cat_bar_rect: RectF::default(),
            category_layouts: Vec::new(),
            leaderboard_tabs_y: 0.0,
            tab_rects: [RectF::default(); 4],
            leaderboard_header_rect: RectF::default(),
            leaderboard_rows_top_y: 0.0,
            content_left: 0.0,
            content_right: 0.0,
            hovered: HitTarget::default(),
            pressed: HitTarget::default(),
            selected_row: None,
        }
    }

    /// Updates the committed storage category ruleset without re-scanning the filesystem (S6).
    ///
    /// Identical rule definitions are treated as a no-op so unrelated preference commits
    /// preserve cached rankings. Changed rulesets invalidate derived caches and trigger
    /// an asynchronous off-paint refresh.
    pub fn set_category_ruleset(&mut self, ruleset: Arc<StorageCategoryRuleset>) {
        if self.category_ruleset.revision() == ruleset.revision()
            && self.category_ruleset.same_rules_as(&ruleset)
        {
            return;
        }
        let next_ruleset = if self.category_ruleset.revision() == ruleset.revision() {
            Arc::new(ruleset.with_revision(ruleset.revision().wrapping_add(1).max(1)))
        } else {
            ruleset
        };
        self.category_ruleset = next_ruleset;
        if self.active_category_filter >= 0
            && (self.active_category_filter as usize) >= self.category_ruleset.category_count()
        {
            self.active_category_filter = -1;
        }
        self.cancel_pending_ranking();
        self.ranking_cache.clear();
        self.active_snapshot = None;
        self.leaderboard_rows.clear();
        self.tab_counts = [0; 4];
        self.largest_folder_node_idx = u32::MAX;
        self.category_layouts.clear();
        self.selected_row = None;
        self.layout_dirty = true;
        self.request_or_apply_ranking();
        self.notify_repaint();
    }

    #[must_use]
    pub fn category_ruleset(&self) -> &Arc<StorageCategoryRuleset> {
        &self.category_ruleset
    }

    pub fn set_tree(&mut self, tree: Option<Arc<StorageTree>>) {
        if tree.is_none() {
            self.release_backing_buffers();
            self.notify_repaint();
            return;
        }
        self.cancel_pending_ranking();
        self.tree = tree;
        self.tree_generation = self.tree_generation.wrapping_add(1).max(1);
        self.ranking_cache.clear();
        self.active_snapshot = None;
        self.leaderboard_rows.clear();
        self.tab_counts = [0; 4];
        self.largest_folder_node_idx = u32::MAX;
        self.category_layouts.clear();
        self.selected_row = None;
        self.layout_dirty = true;
        self.request_or_apply_ranking();
        self.notify_repaint();
    }

    /// Drops the attached `StorageTree` and shrinks cached leaderboard/category buffers
    /// back to zero capacity when navigating away from Storage Analysis.
    pub fn release_backing_buffers(&mut self) {
        self.cancel_pending_ranking();
        self.tree = None;
        self.tree_generation = self.tree_generation.wrapping_add(1).max(1);
        self.scanning = false;
        self.scan_files = 0;
        self.scan_folders = 0;
        self.scan_bytes = 0;
        self.selected_row = None;
        self.leaderboard_rows.clear();
        self.leaderboard_rows.shrink_to_fit();
        self.tab_counts = [0; 4];
        self.largest_folder_node_idx = u32::MAX;
        self.ranking_cache.clear();
        self.ranking_cache.shrink_to_fit();
        self.active_snapshot = None;
        self.ranking_pending = false;
        self.category_layouts.clear();
        self.category_layouts.shrink_to_fit();
        self.layout_dirty = true;
    }

    #[must_use]
    pub fn tree(&self) -> Option<&Arc<StorageTree>> {
        self.tree.as_ref()
    }

    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.scanning
    }

    #[must_use]
    pub fn active_category_filter(&self) -> i8 {
        self.active_category_filter
    }

    #[must_use]
    pub fn active_tab(&self) -> LeaderboardTab {
        self.active_tab
    }

    #[must_use]
    pub fn is_ranking_pending(&self) -> bool {
        self.ranking_pending
    }

    /// Whether the current ranking ended without a result and waits for a retry (S10).
    #[must_use]
    pub fn has_ranking_failed(&self) -> bool {
        self.failed_ranking_key.is_some()
    }

    /// Requests the current ranking again after it failed. Needs no new tree or selection.
    pub fn retry_ranking(&mut self) {
        if self.failed_ranking_key.take().is_some() {
            self.request_or_apply_ranking();
            self.layout_dirty = true;
            self.notify_repaint();
        }
    }

    #[must_use]
    pub fn tab_counts(&self) -> [usize; 4] {
        self.tab_counts
    }

    #[must_use]
    pub fn largest_folder_node_idx(&self) -> u32 {
        self.largest_folder_node_idx
    }

    #[must_use]
    pub fn category_breakdown(&self) -> &[CategorySummary] {
        if let Some(snap) = self.active_snapshot.as_ref() {
            return &snap.category_breakdown;
        }
        &[]
    }

    #[must_use]
    pub fn leaderboard_row_count(&self) -> usize {
        self.leaderboard_rows.len()
    }

    #[must_use]
    pub fn leaderboard_row_summary(&self, row_idx: usize) -> Option<LeaderboardRowSummary> {
        let r = self.leaderboard_rows.get(row_idx)?;
        Some(LeaderboardRowSummary {
            node_idx: r.node_idx,
            ext_id: r.ext_id,
            is_dir: r.is_dir,
            name: r.name.clone(),
            secondary_text: r.secondary_text.clone(),
            logical_bytes: r.logical_bytes,
            allocated_bytes: r.allocated_bytes,
            estimated_allocated_bytes: r.estimated_allocated_bytes,
            allocation_coverage: r.allocation_coverage,
            bar_ratio: r.bar_ratio,
            size_label: r.format_size_label(self.use_allocated),
        })
    }

    /// Diagnostic snapshot of off-paint ranking worker activity, cache usage, and scratch bytes.
    #[must_use]
    pub fn ranking_stats(&self) -> StorageRankingStats {
        let (lock, _) = &*self.ranking_sync;
        let st = lock.lock();
        let cached_bytes: usize = self
            .ranking_cache
            .iter()
            .map(StorageRankingSnapshot::estimated_heap_bytes)
            .sum();
        StorageRankingStats {
            completed_jobs: st.completed_jobs,
            cancelled_jobs: st.cancelled_jobs,
            cache_hits: self.cache_hits,
            cache_misses: self.cache_misses,
            full_tree_passes_on_paint: self.full_tree_passes_on_paint,
            last_scratch_bytes: st.last_scratch_bytes,
            peak_scratch_bytes: st.peak_scratch_bytes,
            cached_variants: self.ranking_cache.len(),
            cached_bytes,
            pending: self.ranking_pending,
            failed_jobs: st.failed_jobs,
        }
    }

    /// Marks any displayed tree visibly incomplete when a scan is cancelled or fails
    /// after an intermediate snapshot was already shown. Rankings do not depend on coverage
    /// and stay valid (S8).
    pub fn mark_incomplete(&mut self, status: ScanCoverageStatus) {
        self.scanning = false;
        if let Some(existing) = self.tree.as_mut() {
            Arc::make_mut(existing).mark_coverage_status(status);
            self.materialize_rows_from_active_snapshot();
        }
        self.layout_dirty = true;
        self.notify_repaint();
    }

    /// Replaces the displayed tree by another revision of the same scanned data, keeping
    /// rankings and selection. Other trees are ignored.
    pub(crate) fn adopt_revision(&mut self, tree: &Arc<StorageTree>) {
        if let Some(existing) = self.tree.as_mut()
            && Shared::ptr_eq(&existing.nodes, &tree.nodes)
        {
            *existing = Arc::clone(tree);
        }
    }

    /// Returns a concise coverage/accounting summary for the current tree (or empty if none).
    #[must_use]
    pub fn coverage_summary(&self) -> String {
        self.tree
            .as_ref()
            .map(|t| t.format_coverage_summary())
            .unwrap_or_default()
    }

    /// Truthful formatted "TOTAL SCANNED" KPI value.
    #[must_use]
    pub fn kpi_total_scanned_label(&self) -> String {
        if let Some(t) = self.tree.as_ref()
            && let Some(root) = t.nodes.first()
        {
            if t.has_incomplete_coverage() || root.is_partial() {
                format!("{} (partial)", treemap_format_size(root.logical_bytes))
            } else {
                treemap_format_size(root.logical_bytes)
            }
        } else {
            treemap_format_size(self.scan_bytes)
        }
    }

    /// Truthful formatted "ON DISK" KPI value (distinguishes known zero, unknown, estimated, partial).
    #[must_use]
    pub fn kpi_on_disk_label(&self) -> String {
        if let Some(t) = self.tree.as_ref()
            && let Some(root) = t.nodes.first()
        {
            format_node_allocated_label(root)
        } else {
            "\u{2014}".to_owned()
        }
    }

    /// Truthful formatted size label for a materialized leaderboard row.
    #[must_use]
    pub fn leaderboard_row_size_label(&self, row_idx: usize) -> Option<String> {
        self.leaderboard_rows
            .get(row_idx)
            .map(|r| r.format_size_label(self.use_allocated))
    }

    pub fn set_active_category_filter(&mut self, category_index: i8) {
        if self.active_category_filter != category_index {
            self.active_category_filter = category_index;
            self.selected_row = None;
            self.request_or_apply_ranking();
            self.layout_dirty = true;
            self.notify_repaint();
        } else {
            self.retry_ranking();
        }
    }

    pub fn set_active_tab(&mut self, tab: LeaderboardTab) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.selected_row = None;
            // Tab switches reuse the cached snapshot with zero full-tree pass (S7).
            self.materialize_rows_from_active_snapshot();
            self.layout_dirty = true;
            self.notify_repaint();
        }
        self.retry_ranking();
    }

    /// Applies any completed off-thread ranking matching the current revision and returns
    /// `true` if the active snapshot was updated.
    pub fn poll_and_apply_ranking(&mut self) -> bool {
        let applied = self.poll_ready_ranking();
        if applied && self.layout_dirty {
            self.rebuild_layout();
        }
        applied
    }

    /// Waits up to `timeout` for any in-flight off-thread ranking to finish and applies it.
    /// Intended for deterministic integration tests and benchmarks.
    pub fn wait_for_ranking_ready(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let _ = self.poll_and_apply_ranking();
            if !self.ranking_pending {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let desired = self.desired_ranking_key();
            let (lock, cv) = &*self.ranking_sync;
            let mut st = lock.lock();
            if st.ready_snapshot.is_some()
                || (st.pending_request.is_none() && st.active_cancel.is_none())
            {
                drop(st);
                let _ = self.poll_and_apply_ranking();
                if !self.ranking_pending || desired.is_none() {
                    return true;
                }
                continue;
            }
            let _ = cv.wait_for(&mut st, deadline.saturating_duration_since(now));
        }
    }

    pub fn render(&mut self, renderer: &mut D2DRenderer, theme: &UiTheme, dark_theme: bool) {
        self.last_dpi_scale = renderer.dpi_scale().max(0.5);
        // Never perform full-tree ranking on paint; only poll completed off-thread snapshots (S7).
        let _ = self.poll_ready_ranking();
        if self.layout_dirty {
            self.rebuild_layout();
        }
        let Some(ctx) = renderer.device_context().cloned() else {
            return;
        };
        let scroll_y = self.scrollbar.scroll_y;
        // SAFETY: Clipping dashboard content to view bounds.
        unsafe {
            ctx.PushAxisAlignedClip(
                &to_d2d_rect(self.bounds),
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED,
            );
        }
        self.render_header(&ctx, renderer, theme, scroll_y);
        self.render_drives_section(&ctx, renderer, theme, scroll_y);
        self.render_kpi_strip(&ctx, renderer, theme, scroll_y);
        self.render_category_section(&ctx, renderer, theme, scroll_y, dark_theme);
        self.render_leaderboard_section(&ctx, renderer, theme, scroll_y);
        // SAFETY: Matching `PushAxisAlignedClip`.
        unsafe {
            ctx.PopAxisAlignedClip();
        }
        if self.scrollbar.visible()
            && let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.control_stroke))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            fill_rounded_rect(&ctx, to_d2d_rect(self.scrollbar.thumb_rect()), &tb, 3.0);
        }
    }

    fn desired_ranking_key(&self) -> Option<StorageRankingKey> {
        let tree = self.tree.as_ref()?;
        if tree.nodes.is_empty() {
            return None;
        }
        Some(StorageRankingKey {
            tree_generation: self.tree_generation,
            ruleset_revision: self.category_ruleset.revision(),
            category_filter: self.active_category_filter,
            use_allocated: self.use_allocated,
        })
    }

    /// Hands `req` to the ranking worker, starting one if none exists. Returns `false` when
    /// no worker can be started; nothing is left queued then.
    fn submit_ranking(&self, req: RankingRequest) -> bool {
        let (lock, _) = &*self.ranking_sync;
        let dropped_old;
        let start_worker = {
            let mut st = lock.lock();
            if let Some(active_cancel) = st.active_cancel.as_ref() {
                active_cancel.store(true, Ordering::Release);
            }
            dropped_old = (st.pending_request.replace(req), st.ready_snapshot.take());
            st.failed_key = None;
            !std::mem::replace(&mut st.worker_live, true)
        };
        drop(dropped_old);
        if !start_worker {
            return true;
        }
        let sync = Arc::clone(&self.ranking_sync);
        let hwnd_raw = Arc::clone(&self.owner_hwnd_raw);
        #[cfg(test)]
        let before = self.before_ranking.clone();
        let started = (self.ranking_spawner)(
            "ff-storage-ranking",
            Box::new(move || {
                run_ranking_worker(&sync, &hwnd_raw, |_key| {
                    #[cfg(test)]
                    if let Some(before) = before.as_ref() {
                        before(_key);
                    }
                });
            }),
        );
        if started.is_ok() {
            return true;
        }
        let refused = {
            let mut st = lock.lock();
            st.worker_live = false;
            st.failed_jobs = st.failed_jobs.saturating_add(1);
            st.pending_request.take()
        };
        drop(refused);
        false
    }

    fn cancel_pending_ranking(&mut self) {
        self.in_flight_ranking_key = None;
        self.failed_ranking_key = None;
        self.ranking_pending = false;
        let dropped_req;
        let dropped_snap;
        {
            let (lock, cv) = &*self.ranking_sync;
            let mut st = lock.lock();
            if let Some(cancel) = st.active_cancel.as_ref() {
                cancel.store(true, Ordering::Release);
            }
            dropped_req = st.pending_request.take();
            dropped_snap = st.ready_snapshot.take();
            st.failed_key = None;
            cv.notify_all();
        }
        drop(dropped_req);
        drop(dropped_snap);
    }

    fn lookup_cached_ranking(&mut self, key: StorageRankingKey) -> Option<StorageRankingSnapshot> {
        let pos = self
            .ranking_cache
            .iter()
            .position(|snap| snap.key == Some(key))?;
        let snap = self.ranking_cache.remove(pos)?;
        self.ranking_cache.push_back(snap.clone());
        Some(snap)
    }

    fn insert_cached_ranking(&mut self, snap: StorageRankingSnapshot) {
        if let Some(key) = snap.key
            && let Some(pos) = self.ranking_cache.iter().position(|s| s.key == Some(key))
        {
            self.ranking_cache.remove(pos);
        }
        while self.ranking_cache.len() >= K_MAX_RANKING_CACHE_VARIANTS {
            self.ranking_cache.pop_front();
        }
        self.ranking_cache.push_back(snap);
    }

    fn request_or_apply_ranking(&mut self) {
        let Some(key) = self.desired_ranking_key() else {
            self.cancel_pending_ranking();
            self.active_snapshot = None;
            self.leaderboard_rows.clear();
            self.tab_counts = [0; 4];
            self.largest_folder_node_idx = u32::MAX;
            return;
        };

        if self.active_snapshot.as_ref().and_then(|s| s.key) == Some(key) {
            self.cancel_pending_ranking();
            self.materialize_rows_from_active_snapshot();
            return;
        }

        if let Some(cached) = self.lookup_cached_ranking(key) {
            self.cache_hits = self.cache_hits.saturating_add(1);
            self.cancel_pending_ranking();
            self.active_snapshot = Some(cached);
            self.ranking_pending = false;
            self.materialize_rows_from_active_snapshot();
            self.layout_dirty = true;
            return;
        }

        // Cache miss: clear displayed rows so stale rows from a different filter/tree cannot be
        // clicked while the off-thread ranking computes the new variant.
        self.cache_misses = self.cache_misses.saturating_add(1);
        self.leaderboard_rows.clear();
        self.selected_row = None;
        if let Some(active_key) = self.active_snapshot.as_ref().and_then(|s| s.key)
            && (active_key.tree_generation != key.tree_generation
                || active_key.ruleset_revision != key.ruleset_revision)
        {
            self.active_snapshot = None;
            self.tab_counts = [0; 4];
            self.largest_folder_node_idx = u32::MAX;
            self.category_layouts.clear();
        }
        if self.in_flight_ranking_key == Some(key) {
            self.ranking_pending = true;
            return;
        }
        let Some(tree) = self.tree.as_ref().map(Arc::clone) else {
            return;
        };
        // Pending is published only once a worker is known to exist (S10).
        let admitted = self.submit_ranking(RankingRequest {
            key,
            tree,
            ruleset: Arc::clone(&self.category_ruleset),
            cancel: Arc::new(AtomicBool::new(false)),
        });
        self.ranking_pending = admitted;
        self.in_flight_ranking_key = admitted.then_some(key);
        self.failed_ranking_key = (!admitted).then_some(key);
    }

    fn poll_ready_ranking(&mut self) -> bool {
        let (ready, failed) = {
            let (lock, _) = &*self.ranking_sync;
            let mut st = lock.lock();
            (st.ready_snapshot.take(), st.failed_key.take())
        };
        // A failure settles only the request it belongs to.
        if failed.is_some() && failed == self.in_flight_ranking_key {
            self.in_flight_ranking_key = None;
            self.ranking_pending = false;
            self.failed_ranking_key = failed;
            self.layout_dirty = true;
        }
        let Some(snap) = ready else {
            return false;
        };
        let Some(desired) = self.desired_ranking_key() else {
            return false;
        };
        if snap.key != Some(desired) {
            // Stale-result rejection: discard results from superseded tree/ruleset/filter/metric.
            return false;
        }
        self.in_flight_ranking_key = None;
        self.ranking_pending = false;
        self.insert_cached_ranking(snap.clone());
        self.active_snapshot = Some(snap);
        self.materialize_rows_from_active_snapshot();
        self.layout_dirty = true;
        true
    }

    fn notify_repaint(&self) {
        if let Some(cb) = self.callbacks.as_ref() {
            (cb.on_request_repaint)();
        }
    }

    fn display_scope_label(&self) -> String {
        if self.scope_path.is_empty() {
            return "Choose scope\u{2026}".to_owned();
        }
        if self.scope_path.len() <= 3
            && let Some(drive) = find_drive_metadata_for_path(&self.drives, &self.scope_path)
        {
            return drive.display_name();
        }
        compact_path_label(&self.scope_path, 22)
    }

    fn dip_point_to_screen(&self, x_dip: f32, y_dip: f32) -> BridgePoint {
        let scale = if self.last_dpi_scale > 0.0 {
            self.last_dpi_scale
        } else {
            1.0
        };
        let mut pt = POINT {
            x: (x_dip * scale + 0.5) as i32,
            y: (y_dip * scale + 0.5) as i32,
        };
        if self.owner_hwnd.0 != 0 {
            // SAFETY: Converting client pixel coordinates to screen coordinates.
            unsafe {
                let _ = ClientToScreen(HWND(self.owner_hwnd.0 as *mut c_void), &raw mut pt);
            }
        }
        BridgePoint { x: pt.x, y: pt.y }
    }

    fn materialize_rows_from_active_snapshot(&mut self) {
        self.leaderboard_rows.clear();
        self.tab_counts = [0; 4];
        self.largest_folder_node_idx = u32::MAX;

        let Some(tree) = self.tree.as_ref() else {
            return;
        };
        let Some(snap) = self.active_snapshot.as_ref() else {
            return;
        };
        if tree.nodes.is_empty() {
            return;
        }
        // Rows of another tree, ruleset, filter or metric must never become clickable.
        if snap.key != self.desired_ranking_key() {
            return;
        }

        self.largest_folder_node_idx = snap.largest_folder_node_idx;
        let use_alloc = self.use_allocated;

        self.tab_counts = [
            snap.largest_files.len(),
            snap.largest_folders.len(),
            snap.recent_large_files.len(),
            snap.extensions.len(),
        ];

        match self.active_tab {
            LeaderboardTab::LargestFiles | LeaderboardTab::RecentLarge => {
                let list = if self.active_tab == LeaderboardTab::LargestFiles {
                    &snap.largest_files
                } else {
                    &snap.recent_large_files
                };
                let max_b = list
                    .first()
                    .map_or(1, |&idx| tree.metric_bytes(idx, use_alloc).max(1));
                for &idx in list {
                    let Some(node) = tree.nodes.get(idx as usize) else {
                        continue;
                    };
                    let bytes = tree.metric_bytes(idx, use_alloc);
                    let parent_path = if node.parent_idx != u32::MAX {
                        tree.full_path_of(node.parent_idx)
                    } else {
                        String::new()
                    };
                    self.leaderboard_rows.push(LeaderboardRow {
                        node_idx: idx,
                        ext_id: node.ext_id,
                        is_dir: false,
                        is_cloud_placeholder: node.is_cloud_placeholder(),
                        is_sparse_or_compressed: node.is_sparse_or_compressed(),
                        is_partial: node.is_partial(),
                        is_hard_link_alias: node.is_hard_link_alias(),
                        is_identity_uncertain: node.is_identity_uncertain(),
                        name: tree.name_of(idx),
                        secondary_text: parent_path,
                        logical_bytes: node.logical_bytes,
                        allocated_bytes: node.allocated_bytes,
                        estimated_allocated_bytes: node.effective_allocated_bytes(),
                        allocated_known: node.is_allocated_known(),
                        allocation_coverage: node.allocation_coverage(),
                        modified_time: node.modified_time,
                        bar_ratio: (bytes as f32 / max_b as f32).clamp(0.0, 1.0),
                    });
                }
            }
            LeaderboardTab::LargestFolders => {
                let max_b = snap
                    .largest_folders
                    .first()
                    .map_or(1, |f| f.metric_bytes(use_alloc).max(1));
                for entry in &snap.largest_folders {
                    let Some(node) = tree.nodes.get(entry.node_idx as usize) else {
                        continue;
                    };
                    let bytes = entry.metric_bytes(use_alloc);
                    let parent_path = if node.parent_idx != u32::MAX {
                        tree.full_path_of(node.parent_idx)
                    } else {
                        String::new()
                    };
                    self.leaderboard_rows.push(LeaderboardRow {
                        node_idx: entry.node_idx,
                        ext_id: 0,
                        is_dir: true,
                        is_cloud_placeholder: node.is_cloud_placeholder(),
                        is_sparse_or_compressed: node.is_sparse_or_compressed(),
                        is_partial: entry.is_partial,
                        is_hard_link_alias: false,
                        is_identity_uncertain: entry.identity_uncertain,
                        name: tree.name_of(entry.node_idx),
                        secondary_text: parent_path,
                        logical_bytes: entry.logical_bytes,
                        allocated_bytes: entry.allocated_bytes,
                        estimated_allocated_bytes: entry.estimated_allocated_bytes,
                        allocated_known: entry.allocation_coverage == AllocationCoverage::Exact,
                        allocation_coverage: entry.allocation_coverage,
                        modified_time: node.modified_time,
                        bar_ratio: (bytes as f32 / max_b as f32).clamp(0.0, 1.0),
                    });
                }
            }
            LeaderboardTab::FileExtensions => {
                let max_b = snap.extensions.first().map_or(1, |e| {
                    (if use_alloc {
                        e.effective_allocated_bytes()
                    } else {
                        e.logical_bytes
                    })
                    .max(1)
                });
                for ext in &snap.extensions {
                    let bytes = if use_alloc {
                        ext.effective_allocated_bytes()
                    } else {
                        ext.logical_bytes
                    };
                    self.leaderboard_rows.push(LeaderboardRow {
                        node_idx: u32::MAX,
                        ext_id: ext.ext_id,
                        is_dir: false,
                        is_cloud_placeholder: false,
                        is_sparse_or_compressed: false,
                        is_partial: tree.is_partial,
                        is_hard_link_alias: false,
                        is_identity_uncertain: ext.identity_uncertain,
                        name: tree.extension_of(ext.ext_id).to_owned(),
                        secondary_text: self
                            .category_ruleset
                            .category_label(ext.category_index)
                            .to_owned(),
                        logical_bytes: ext.logical_bytes,
                        allocated_bytes: ext.allocated_bytes,
                        estimated_allocated_bytes: ext.effective_allocated_bytes(),
                        allocated_known: ext.allocation_coverage == AllocationCoverage::Exact,
                        allocation_coverage: ext.allocation_coverage,
                        modified_time: 0,
                        bar_ratio: (bytes as f32 / max_b as f32).clamp(0.0, 1.0),
                    });
                }
            }
        }
    }

    fn rebuild_layout(&mut self) {
        self.layout_dirty = false;
        let b = self.bounds;
        let pad = 20.0;
        let left = b.left + pad;
        let right = (b.right - pad - 14.0).max(left + 200.0);
        self.content_left = left;
        self.content_right = right;
        let width = right - left;

        let mut y = b.top + 12.0;

        // 1. Header controls.
        let mut hx = left;
        // The other buttons need 402 DIPs in one row, 248 without the last one.
        let one_row = width >= 402.0 + K_SCOPE_PICKER_MIN_WIDTH;
        let others = if one_row { 402.0 } else { 248.0 };
        let picker_w = (width - others).clamp(K_SCOPE_PICKER_MIN_WIDTH, 190.0);
        self.scope_picker_rect = RectF::new(hx, y, hx + picker_w, y + 32.0);
        hx += picker_w + 8.0;
        self.metric_logical_rect = RectF::new(hx, y, hx + 64.0, y + 32.0);
        hx += 66.0;
        self.metric_allocated_rect = RectF::new(hx, y, hx + 74.0, y + 32.0);
        hx += 82.0;
        self.scan_button_rect = RectF::new(hx, y, hx + 92.0, y + 32.0);
        if !one_row {
            y += 40.0;
        }
        self.open_disk_map_rect = RectF::new(right - 146.0, y, right, y + 32.0);
        y += K_HEADER_HEIGHT;

        // 2. Drives & Volumes grid (1..4 columns).
        self.drives_title_y = y;
        y += 26.0;
        self.drive_cards.clear();
        let cols = ((width / 260.0).floor() as usize).clamp(1, 4);
        let gap = 12.0;
        let card_w = (width - gap * (cols as f32 - 1.0)) / cols as f32;
        let card_h = 104.0;
        for (idx, _d) in self.drives.iter().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let cx = left + col as f32 * (card_w + gap);
            let cy = y + row as f32 * (card_h + gap);
            let card_rect = RectF::new(cx, cy, cx + card_w, cy + card_h);
            let analyze_rect =
                RectF::new(cx + 12.0, cy + card_h - 34.0, cx + 88.0, cy + card_h - 10.0);
            let disk_map_rect = RectF::new(
                cx + 96.0,
                cy + card_h - 34.0,
                cx + 178.0,
                cy + card_h - 10.0,
            );
            self.drive_cards.push(DriveCardLayout {
                drive_index: idx,
                card_rect,
                analyze_rect,
                disk_map_rect,
            });
        }
        if !self.drives.is_empty() {
            let rows = self.drives.len().div_ceil(cols);
            y += rows as f32 * (card_h + gap) + 8.0;
        } else {
            y += 16.0;
        }

        // 3. KPI strip: five columns, or three when their titles would run into each other.
        let kpi_cols = if width >= 5.0 * K_KPI_MIN_WIDTH { 5 } else { 3 };
        let kpi_w = width / kpi_cols as f32;
        for (i, cell) in self.kpi_rects.iter_mut().enumerate() {
            let x = left + (i % kpi_cols) as f32 * kpi_w;
            let cell_y = y + (i / kpi_cols) as f32 * K_KPI_HEIGHT;
            *cell = RectF::new(x, cell_y, x + kpi_w, cell_y + K_KPI_HEIGHT);
        }
        let kpi_bottom = self.kpi_rects[4].bottom;
        self.kpi_strip_rect = RectF::new(left, y, right, kpi_bottom);
        y = kpi_bottom + 18.0;

        // 4. Category Breakdown stacked bar + wrapping chips.
        self.cat_title_y = y;
        self.clear_filter_rect = RectF::new(right - 92.0, y, right, y + 24.0);
        y += 28.0;
        self.cat_bar_rect = RectF::new(left, y, right, y + 18.0);
        y += 28.0;

        self.category_layouts.clear();
        let mut bar_x = left;
        let mut chip_x = left;
        let mut chip_y = y;
        let chip_h = 26.0;
        let breakdown: &[CategorySummary] = if let Some(snap) = self.active_snapshot.as_ref() {
            &snap.category_breakdown
        } else {
            &[]
        };
        if !breakdown.is_empty() {
            let total_bytes: u64 = breakdown
                .iter()
                .map(|c| {
                    if self.use_allocated {
                        c.effective_allocated_bytes()
                    } else {
                        c.logical_bytes
                    }
                })
                .sum();
            for cat in breakdown {
                let bytes = if self.use_allocated {
                    cat.effective_allocated_bytes()
                } else {
                    cat.logical_bytes
                };
                if bytes == 0 {
                    continue;
                }
                let ratio = if total_bytes > 0 {
                    bytes as f32 / total_bytes as f32
                } else {
                    0.0
                };
                let seg_w = (ratio * width).max(2.0);
                let bar_rect = RectF::new(
                    bar_x,
                    self.cat_bar_rect.top,
                    (bar_x + seg_w).min(right),
                    self.cat_bar_rect.bottom,
                );
                bar_x += seg_w;

                let chip_label_w = (cat.label.len() as f32 * 7.2 + 54.0).clamp(88.0, 180.0);
                if chip_x + chip_label_w > right && chip_x > left {
                    chip_x = left;
                    chip_y += chip_h + 8.0;
                }
                let chip_rect = RectF::new(
                    chip_x,
                    chip_y,
                    (chip_x + chip_label_w).min(right),
                    chip_y + chip_h,
                );
                chip_x += chip_label_w + 8.0;

                self.category_layouts.push(CategorySegmentLayout {
                    category_index: cat.category_index,
                    percent: ratio * 100.0,
                    bar_rect,
                    chip_rect,
                });
            }
            if !self.category_layouts.is_empty() {
                y = chip_y + chip_h + 18.0;
            }
        } else {
            y += 12.0;
        }

        // 5. Leaderboard tabs + virtualized rows.
        self.leaderboard_tabs_y = y;
        let tab_cols = if width >= 4.0 * (148.0 + 8.0) - 8.0 {
            4
        } else {
            2
        };
        for (i, tab) in self.tab_rects.iter_mut().enumerate() {
            let x = left + (i % tab_cols) as f32 * (148.0 + 8.0);
            let tab_y = y + (i / tab_cols) as f32 * 36.0;
            *tab = RectF::new(x, tab_y, x + 148.0, tab_y + 28.0);
        }
        y = self.tab_rects[3].bottom + 8.0;
        self.leaderboard_header_rect = RectF::new(left, y, right, y + 24.0);
        y += 26.0;
        self.leaderboard_rows_top_y = y;
        y += (self.leaderboard_rows.len() as f32 * K_ROW_HEIGHT).max(60.0) + 24.0;

        self.content_height = y - b.top;
        self.scrollbar.set_metrics(self.bounds, self.content_height);
    }

    fn shift_y(r: RectF, scroll_y: f32) -> RectF {
        RectF::new(r.left, r.top - scroll_y, r.right, r.bottom - scroll_y)
    }

    fn hit_test(&self, x_dip: f32, y_dip: f32) -> HitTarget {
        if !self.bounds.contains(x_dip, y_dip) {
            return HitTarget::default();
        }
        let cy = y_dip + self.scrollbar.scroll_y;
        if self.scope_picker_rect.contains(x_dip, cy) {
            return HitTarget {
                kind: HitKind::ScopePicker,
                index: -1,
            };
        }
        if self.metric_logical_rect.contains(x_dip, cy) {
            return HitTarget {
                kind: HitKind::MetricLogical,
                index: -1,
            };
        }
        if self.metric_allocated_rect.contains(x_dip, cy) {
            return HitTarget {
                kind: HitKind::MetricAllocated,
                index: -1,
            };
        }
        if self.scan_button_rect.contains(x_dip, cy) {
            return HitTarget {
                kind: HitKind::ScanOrCancel,
                index: -1,
            };
        }
        if self.open_disk_map_rect.contains(x_dip, cy) {
            return HitTarget {
                kind: HitKind::OpenDiskMap,
                index: -1,
            };
        }
        for (idx, card) in self.drive_cards.iter().enumerate() {
            if card.analyze_rect.contains(x_dip, cy) {
                return HitTarget {
                    kind: HitKind::DriveCardAnalyze,
                    index: idx as i32,
                };
            }
            if card.disk_map_rect.contains(x_dip, cy) {
                return HitTarget {
                    kind: HitKind::DriveCardDiskMap,
                    index: idx as i32,
                };
            }
        }
        if self.largest_folder_node_idx != u32::MAX && self.kpi_rects[4].contains(x_dip, cy) {
            return HitTarget {
                kind: HitKind::KpiLargestFolder,
                index: -1,
            };
        }
        if self.active_category_filter >= 0 && self.clear_filter_rect.contains(x_dip, cy) {
            return HitTarget {
                kind: HitKind::ClearCategoryFilter,
                index: -1,
            };
        }
        for (idx, seg) in self.category_layouts.iter().enumerate() {
            if seg.bar_rect.contains(x_dip, cy) {
                return HitTarget {
                    kind: HitKind::CategoryBarSegment,
                    index: idx as i32,
                };
            }
            if seg.chip_rect.contains(x_dip, cy) {
                return HitTarget {
                    kind: HitKind::CategoryChip,
                    index: idx as i32,
                };
            }
        }
        for (idx, tr) in self.tab_rects.iter().enumerate() {
            if tr.contains(x_dip, cy) {
                return HitTarget {
                    kind: HitKind::LeaderboardTabBtn,
                    index: idx as i32,
                };
            }
        }
        if cy >= self.leaderboard_rows_top_y
            && x_dip >= self.content_left
            && x_dip <= self.content_right
        {
            let row = ((cy - self.leaderboard_rows_top_y) / K_ROW_HEIGHT).floor() as isize;
            if row >= 0 && (row as usize) < self.leaderboard_rows.len() {
                return HitTarget {
                    kind: HitKind::LeaderboardRow,
                    index: row as i32,
                };
            }
            if self.has_ranking_failed() && cy <= self.leaderboard_rows_top_y + 64.0 {
                return HitTarget {
                    kind: HitKind::RetryRanking,
                    index: -1,
                };
            }
        }
        HitTarget::default()
    }

    fn activate_hit(&mut self, hit: HitTarget) {
        match hit.kind {
            HitKind::ScopePicker => {
                let pt = self.dip_point_to_screen(
                    self.scope_picker_rect.left,
                    self.scope_picker_rect.bottom - self.scrollbar.scroll_y,
                );
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_pick_scope)(pt);
                }
            }
            HitKind::MetricLogical => {
                self.set_use_allocated(false);
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_metric_mode_changed)(false);
                }
            }
            HitKind::MetricAllocated => {
                self.set_use_allocated(true);
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_metric_mode_changed)(true);
                }
            }
            HitKind::ScanOrCancel => {
                if let Some(cb) = self.callbacks.as_ref() {
                    if self.scanning {
                        (cb.on_cancel_scan)();
                    } else {
                        let scope = self.scope_path.clone();
                        (cb.on_request_scan)(&scope);
                    }
                }
            }
            HitKind::OpenDiskMap => {
                let scope = self.scope_path.clone();
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_open_disk_map)(&scope);
                }
            }
            HitKind::DriveCardAnalyze => {
                if let Some(card) = self.drive_cards.get(hit.index as usize)
                    && let Some(drive) = self.drives.get(card.drive_index)
                {
                    let root = drive.root_path.clone();
                    self.set_scope_path(&root);
                    if let Some(cb) = self.callbacks.as_ref() {
                        (cb.on_request_scan)(&root);
                    }
                }
            }
            HitKind::DriveCardDiskMap => {
                if let Some(card) = self.drive_cards.get(hit.index as usize)
                    && let Some(drive) = self.drives.get(card.drive_index)
                {
                    let root = drive.root_path.clone();
                    if let Some(cb) = self.callbacks.as_ref() {
                        (cb.on_open_disk_map)(&root);
                    }
                }
            }
            HitKind::KpiLargestFolder => {
                if let Some(tree) = self.tree.as_ref()
                    && (self.largest_folder_node_idx as usize) < tree.nodes.len()
                {
                    let path = tree.full_path_of(self.largest_folder_node_idx);
                    if let Some(cb) = self.callbacks.as_ref() {
                        (cb.on_open_disk_map)(&path);
                    }
                }
            }
            HitKind::CategoryBarSegment | HitKind::CategoryChip => {
                if let Some(seg) = self.category_layouts.get(hit.index as usize) {
                    let next = if self.active_category_filter == seg.category_index as i8 {
                        -1
                    } else {
                        seg.category_index as i8
                    };
                    self.set_active_category_filter(next);
                }
            }
            HitKind::ClearCategoryFilter => self.set_active_category_filter(-1),
            HitKind::LeaderboardTabBtn => {
                let tab = match hit.index {
                    1 => LeaderboardTab::LargestFolders,
                    2 => LeaderboardTab::RecentLarge,
                    3 => LeaderboardTab::FileExtensions,
                    _ => LeaderboardTab::LargestFiles,
                };
                self.set_active_tab(tab);
            }
            HitKind::LeaderboardRow => {
                let idx = hit.index as usize;
                self.select_leaderboard_row(idx, false);
            }
            HitKind::RetryRanking => self.retry_ranking(),
            HitKind::None => {}
        }
    }

    fn select_leaderboard_row(&mut self, row_index: usize, ensure_visible: bool) {
        if row_index >= self.leaderboard_rows.len() {
            return;
        }
        self.selected_row = Some(row_index);
        if ensure_visible {
            let top = self.leaderboard_rows_top_y + row_index as f32 * K_ROW_HEIGHT;
            self.scrollbar.ensure_visible(top, top + K_ROW_HEIGHT, 16.0);
        }
        if let Some(cb) = self.callbacks.as_ref() {
            let item = self.build_file_item_for_row(row_index);
            (cb.on_selection_changed)(item.as_ref());
        }
        self.notify_repaint();
    }

    fn build_file_item_for_row(&self, row_index: usize) -> Option<BridgeFileItem> {
        let row = self.leaderboard_rows.get(row_index)?;
        if row.node_idx == u32::MAX {
            return None;
        }
        let tree = self.tree.as_ref()?;
        let node = tree.nodes.get(row.node_idx as usize)?;
        Some(BridgeFileItem {
            name: row.name.clone(),
            full_path: tree.full_path_of(row.node_idx),
            parent_path: row.secondary_text.clone(),
            extension: if node.ext_id != 0 {
                tree.extension_of(node.ext_id).to_owned()
            } else {
                String::new()
            },
            type_label: if row.is_dir { "File folder" } else { "File" }.to_owned(),
            size_bytes: row.logical_bytes,
            allocated_size_bytes: row.allocated_bytes,
            allocated_size_known: row.allocated_known,
            modified_time: row.modified_time,
            created_time: 0,
            attributes: 0,
            is_directory: row.is_dir,
            is_cloud_placeholder: row.is_cloud_placeholder,
            is_hidden: false,
            persistent_indexed: false,
            volume_row_id: 0,
            frn: 0,
            parent_frn: 0,
        })
    }

    fn render_header(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        scroll_y: f32,
    ) {
        let Some(caption_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        let body_semi_fmt = renderer
            .get_text_format(TextStyle::BodySemibold)
            .cloned()
            .unwrap_or_else(|| caption_fmt.clone());
        let icon10_fmt = renderer.get_text_format(TextStyle::Icon10).cloned();

        // Scope picker dropdown button (leading-padded label + right chevron).
        {
            let sr = Self::shift_y(self.scope_picker_rect, scroll_y);
            let hov = self.hovered.kind == HitKind::ScopePicker;
            let pres = self.pressed.kind == HitKind::ScopePicker;
            let fill = if pres {
                theme.press_overlay
            } else if hov {
                theme.control_hover
            } else {
                theme.control_fill
            };
            if let Some(fb) = renderer
                .solid_brush(to_d2d_color(fill))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(sr), &fb, 6.0);
            }
            if let Some(sb) = renderer
                .solid_brush(to_d2d_color(if hov {
                    theme.border
                } else {
                    theme.control_stroke
                }))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_rounded_rect(ctx, to_d2d_rect(sr), &sb, 6.0, 1.0);
            }
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(
                    ctx,
                    &caption_fmt,
                    &self.display_scope_label(),
                    sr.left + 12.0,
                    sr.top,
                    sr.bottom,
                    &tb,
                );
            }
            if let Some(ref ic_fmt) = icon10_fmt
                && let Some(tb) = renderer
                    .solid_brush(to_d2d_color(theme.text_secondary))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                let chev_r = RectF::new(sr.right - 24.0, sr.top, sr.right - 6.0, sr.bottom);
                draw_text_centered(ctx, ic_fmt, "\u{E70D}", to_d2d_rect(chev_r), &tb);
            }
        }

        let draw_btn = |renderer: &mut D2DRenderer,
                        kind: HitKind,
                        r: RectF,
                        label: &str,
                        active: bool,
                        primary: bool| {
            let sr = Self::shift_y(r, scroll_y);
            let hov = self.hovered.kind == kind;
            let pres = self.pressed.kind == kind;
            let fill = if primary {
                if hov || pres {
                    theme.accent_hover
                } else {
                    theme.accent
                }
            } else if active {
                theme.selection_soft
            } else if pres {
                theme.press_overlay
            } else if hov {
                theme.control_hover
            } else {
                theme.control_fill
            };
            if let Some(fb) = renderer
                .solid_brush(to_d2d_color(fill))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(sr), &fb, 6.0);
            }
            if !primary
                && let Some(sb) = renderer
                    .solid_brush(to_d2d_color(if active {
                        theme.accent
                    } else if hov {
                        theme.border
                    } else {
                        theme.control_stroke
                    }))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_rounded_rect(ctx, to_d2d_rect(sr), &sb, 6.0, 1.0);
            }
            let tc = if primary {
                theme.text_on_accent
            } else if active {
                theme.accent
            } else {
                theme.text
            };
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(tc))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                let fmt = if primary {
                    &body_semi_fmt
                } else {
                    &caption_fmt
                };
                draw_text_centered(ctx, fmt, label, to_d2d_rect(sr), &tb);
            }
        };

        draw_btn(
            renderer,
            HitKind::MetricLogical,
            self.metric_logical_rect,
            "Size",
            !self.use_allocated,
            false,
        );
        draw_btn(
            renderer,
            HitKind::MetricAllocated,
            self.metric_allocated_rect,
            "On Disk",
            self.use_allocated,
            false,
        );
        draw_btn(
            renderer,
            HitKind::ScanOrCancel,
            self.scan_button_rect,
            if self.scanning { "Cancel" } else { "Analyze" },
            self.scanning,
            false,
        );
        draw_btn(
            renderer,
            HitKind::OpenDiskMap,
            self.open_disk_map_rect,
            "Open in Disk Map",
            false,
            true,
        );
    }

    fn render_drives_section(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        scroll_y: f32,
    ) {
        let Some(sub_fmt) = renderer.get_text_format(TextStyle::BodySemibold).cloned() else {
            return;
        };
        let Some(cap_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        if let Some(tb) = renderer
            .solid_brush(to_d2d_color(theme.text))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            draw_text_at(
                ctx,
                &sub_fmt,
                "Drives & Volumes",
                self.content_left,
                self.drives_title_y - scroll_y,
                self.drives_title_y + 22.0 - scroll_y,
                &tb,
            );
        }

        for card in &self.drive_cards {
            let Some(drive) = self.drives.get(card.drive_index) else {
                continue;
            };
            let cr = Self::shift_y(card.card_rect, scroll_y);
            if let Some(bg) = renderer
                .solid_brush(to_d2d_color(theme.surface_elevated))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(cr), &bg, 6.0);
            }
            if let Some(br) = renderer
                .solid_brush(to_d2d_color(theme.border))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_rounded_rect(ctx, to_d2d_rect(cr), &br, 6.0, 1.0);
            }
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(
                    ctx,
                    &sub_fmt,
                    &drive.display_name(),
                    cr.left + 12.0,
                    cr.top + 8.0,
                    cr.top + 28.0,
                    &tb,
                );
            }

            let ratio = drive.used_ratio() as f32;
            let bar_bg = RectF::new(
                cr.left + 12.0,
                cr.top + 36.0,
                cr.right - 12.0,
                cr.top + 44.0,
            );
            if let Some(bb) = renderer
                .solid_brush(to_d2d_color(theme.surface_subtle))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(bar_bg), &bb, 3.0);
            }
            let bar_col = if ratio > 0.90 {
                theme.drive_bar_critical
            } else if ratio > 0.75 {
                theme.warning
            } else {
                theme.accent
            };
            let bar_fill = RectF::new(
                bar_bg.left,
                bar_bg.top,
                bar_bg.left + (bar_bg.width() * ratio),
                bar_bg.bottom,
            );
            if let Some(fb) = renderer
                .solid_brush(to_d2d_color(bar_col))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(bar_fill), &fb, 3.0);
            }

            let cap = if drive.space_known {
                format!(
                    "{} free of {}",
                    treemap_format_size(drive.free_bytes),
                    treemap_format_size(drive.total_bytes)
                )
            } else {
                "Capacity unavailable".to_owned()
            };
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text_secondary))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(
                    ctx,
                    &cap_fmt,
                    &cap,
                    cr.left + 12.0,
                    cr.top + 48.0,
                    cr.top + 64.0,
                    &tb,
                );
            }

            for (kind, btn_r, lbl) in [
                (HitKind::DriveCardAnalyze, card.analyze_rect, "Analyze"),
                (HitKind::DriveCardDiskMap, card.disk_map_rect, "Disk Map"),
            ] {
                let sr = Self::shift_y(btn_r, scroll_y);
                let is_hov =
                    self.hovered.kind == kind && self.hovered.index == card.drive_index as i32;
                let is_pres =
                    self.pressed.kind == kind && self.pressed.index == card.drive_index as i32;
                let fill = if is_pres {
                    theme.press_overlay
                } else if is_hov {
                    theme.control_hover
                } else {
                    theme.control_fill
                };
                if let Some(bg) = renderer
                    .solid_brush(to_d2d_color(fill))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
                {
                    fill_rounded_rect(ctx, to_d2d_rect(sr), &bg, 5.0);
                }
                if let Some(sb) = renderer
                    .solid_brush(to_d2d_color(if is_hov {
                        theme.border
                    } else {
                        theme.control_stroke
                    }))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
                {
                    draw_rounded_rect(ctx, to_d2d_rect(sr), &sb, 5.0, 1.0);
                }
                if let Some(tb) = renderer
                    .solid_brush(to_d2d_color(theme.text))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
                {
                    draw_text_centered(ctx, &cap_fmt, lbl, to_d2d_rect(sr), &tb);
                }
            }
        }
    }

    fn render_kpi_strip(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        scroll_y: f32,
    ) {
        let Some(cap_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        let Some(val_fmt) = renderer.get_text_format(TextStyle::Subtitle).cloned() else {
            return;
        };
        let sr = Self::shift_y(self.kpi_strip_rect, scroll_y);
        if let Some(bg) = renderer
            .solid_brush(to_d2d_color(theme.surface_elevated))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            fill_rounded_rect(ctx, to_d2d_rect(sr), &bg, 6.0);
        }

        let (total_sz, on_disk_sz, files, folders, largest_name) = if let Some(t) =
            self.tree.as_ref()
            && !t.nodes.is_empty()
        {
            let root = &t.nodes[0];
            let l_name = if (self.largest_folder_node_idx as usize) < t.nodes.len() {
                t.name_of(self.largest_folder_node_idx).to_owned()
            } else {
                "\u{2014}".to_owned()
            };
            (
                self.kpi_total_scanned_label(),
                self.kpi_on_disk_label(),
                root.file_count.to_string(),
                root.folder_count.to_string(),
                l_name,
            )
        } else {
            (
                self.kpi_total_scanned_label(),
                self.kpi_on_disk_label(),
                self.scan_files.to_string(),
                self.scan_folders.to_string(),
                "\u{2014}".to_owned(),
            )
        };

        let items = [
            ("TOTAL SCANNED", total_sz),
            ("ON DISK", on_disk_sz),
            ("FILES", files),
            ("FOLDERS", folders),
            ("LARGEST FOLDER", largest_name),
        ];
        for (i, (title, val)) in items.iter().enumerate() {
            let sr = Self::shift_y(self.kpi_rects[i], scroll_y);
            let x = sr.left + 14.0;
            let clip = to_d2d_rect(RectF::new(sr.left, sr.top, sr.right - 6.0, sr.bottom));
            // SAFETY: `ctx` is drawing, and the matching pop ends this iteration.
            unsafe {
                ctx.PushAxisAlignedClip(
                    &clip,
                    windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
            }
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text_tertiary))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(ctx, &cap_fmt, title, x, sr.top + 8.0, sr.top + 24.0, &tb);
            }
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(
                    if i == 4 && self.largest_folder_node_idx != u32::MAX {
                        theme.accent
                    } else {
                        theme.text
                    },
                ))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(ctx, &val_fmt, val, x, sr.top + 28.0, sr.bottom - 8.0, &tb);
            }
            // SAFETY: Pops the clip pushed above.
            unsafe {
                ctx.PopAxisAlignedClip();
            }
        }
    }

    fn render_category_section(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        scroll_y: f32,
        dark_theme: bool,
    ) {
        let Some(sub_fmt) = renderer.get_text_format(TextStyle::BodySemibold).cloned() else {
            return;
        };
        let Some(cap_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        if let Some(tb) = renderer
            .solid_brush(to_d2d_color(theme.text))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            let title = {
                let cov = self.coverage_summary();
                if cov.is_empty() {
                    "Storage by Category".to_owned()
                } else {
                    format!("Storage by Category  \u{2022}  {cov}")
                }
            };
            draw_text_at(
                ctx,
                &sub_fmt,
                &title,
                self.content_left,
                self.cat_title_y - scroll_y,
                self.cat_title_y + 22.0 - scroll_y,
                &tb,
            );
        }

        if self.active_category_filter >= 0 {
            let clr = Self::shift_y(self.clear_filter_rect, scroll_y);
            if let Some(bg) = renderer
                .solid_brush(to_d2d_color(theme.selection_soft))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(clr), &bg, 4.0);
            }
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.accent))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_centered(ctx, &cap_fmt, "Clear filter", to_d2d_rect(clr), &tb);
            }
        }

        for seg in &self.category_layouts {
            let col = CushionTreemap::category_color(seg.category_index, dark_theme, false);
            let br = Self::shift_y(seg.bar_rect, scroll_y);
            if let Some(b) = renderer
                .solid_brush(to_d2d_color(col))
                .and_then(|br_obj| br_obj.cast::<ID2D1Brush>().ok())
            {
                // SAFETY: Drawing category stacked proportion segment.
                unsafe {
                    ctx.FillRectangle(&to_d2d_rect(br), &b);
                }
            }

            let cr = Self::shift_y(seg.chip_rect, scroll_y);
            let selected = self.active_category_filter == seg.category_index as i8;
            if let Some(bg) = renderer
                .solid_brush(to_d2d_color(if selected {
                    theme.selection_soft
                } else {
                    theme.surface_elevated
                }))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(cr), &bg, 4.0);
            }
            if let Some(sw) = renderer
                .solid_brush(to_d2d_color(col))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(
                    ctx,
                    to_d2d_rect(RectF::new(
                        cr.left + 8.0,
                        cr.top + 8.0,
                        cr.left + 18.0,
                        cr.bottom - 8.0,
                    )),
                    &sw,
                    2.0,
                );
            }
            let lbl = format!(
                "{} {:.0}%",
                self.category_ruleset.category_label(seg.category_index),
                seg.percent
            );
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(ctx, &cap_fmt, &lbl, cr.left + 24.0, cr.top, cr.bottom, &tb);
            }
        }
    }

    fn render_leaderboard_section(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        scroll_y: f32,
    ) {
        let Some(cap_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        let Some(body_fmt) = renderer.get_text_format(TextStyle::Body).cloned() else {
            return;
        };
        let tab_names = [
            format!("Largest Files ({})", self.tab_counts[0]),
            format!("Largest Folders ({})", self.tab_counts[1]),
            format!("Recent Large ({})", self.tab_counts[2]),
            format!("File Extensions ({})", self.tab_counts[3]),
        ];
        for (i, tr) in self.tab_rects.iter().enumerate() {
            let sr = Self::shift_y(*tr, scroll_y);
            let active = self.active_tab as usize == i;
            if let Some(bg) = renderer
                .solid_brush(to_d2d_color(if active {
                    theme.selection_soft
                } else {
                    theme.surface_elevated
                }))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(sr), &bg, 4.0);
            }
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(if active { theme.accent } else { theme.text }))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_centered(ctx, &cap_fmt, &tab_names[i], to_d2d_rect(sr), &tb);
            }
        }

        if self.leaderboard_rows.is_empty() {
            let msg = if self.scanning {
                "Scanning storage\u{2026}"
            } else if self.has_ranking_failed() {
                "Rankings could not be updated. Click here or press Enter to try again."
            } else if self.ranking_pending {
                "Updating rankings\u{2026}"
            } else if self.tree.is_none() {
                "Select a drive above and click Analyze to inspect storage usage."
            } else {
                "No items in this view."
            };
            let empty_r = RectF::new(
                self.content_left,
                self.leaderboard_rows_top_y + 12.0 - scroll_y,
                self.content_right,
                self.leaderboard_rows_top_y + 64.0 - scroll_y,
            );
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text_secondary))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_centered(ctx, &body_fmt, msg, to_d2d_rect(empty_r), &tb);
            }
            return;
        }

        for (idx, row) in self.leaderboard_rows.iter().enumerate() {
            let top = self.leaderboard_rows_top_y + idx as f32 * K_ROW_HEIGHT - scroll_y;
            let bot = top + K_ROW_HEIGHT;
            if bot < self.bounds.top || top > self.bounds.bottom {
                continue;
            }
            let rr = RectF::new(self.content_left, top, self.content_right, bot);
            let is_sel = self.selected_row == Some(idx);
            let is_hov =
                self.hovered.kind == HitKind::LeaderboardRow && self.hovered.index == idx as i32;
            if (is_sel || is_hov)
                && let Some(bg) = renderer
                    .solid_brush(to_d2d_color(if is_sel {
                        theme.selection_fill
                    } else {
                        theme.hover_overlay
                    }))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(rr), &bg, 4.0);
            }

            // Inline proportional bar.
            let bar_w = (rr.width() * 0.22 * row.bar_ratio).max(2.0);
            let bar_r = RectF::new(rr.left + 8.0, bot - 6.0, rr.left + 8.0 + bar_w, bot - 3.0);
            if let Some(bb) = renderer
                .solid_brush(to_d2d_color(theme.accent))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(bar_r), &bb, 1.5);
            }

            let mut label = row.name.clone();
            if row.is_cloud_placeholder {
                label.push_str("  [Cloud-only]");
            } else if row.is_sparse_or_compressed {
                label.push_str("  [Compressed]");
            }
            if !row.is_dir && row.is_hard_link_alias {
                label.push_str("  [Shared link]");
            }
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(ctx, &body_fmt, &label, rr.left + 8.0, top, bot - 4.0, &tb);
            }
            let sz_str = row.format_size_label(self.use_allocated);
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text_secondary))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(
                    ctx,
                    &cap_fmt,
                    &sz_str,
                    (rr.right - 220.0).max(rr.left + 200.0),
                    top,
                    bot,
                    &tb,
                );
            }
        }
    }
}

impl StorageAnalysisHost for StorageAnalysisView {
    fn set_callbacks(&mut self, callbacks: StorageAnalysisCallbacks) {
        let cb = Arc::new(callbacks);
        self.callbacks = Some(Arc::clone(&cb));
        let (lock, _) = &*self.ranking_sync;
        lock.lock().callbacks = Some(cb);
    }

    fn set_owner_hwnd(&mut self, hwnd: BridgeHwnd) {
        self.owner_hwnd = hwnd;
        self.owner_hwnd_raw.store(hwnd.0, Ordering::Release);
    }

    fn refresh_drives(&mut self) {
        self.drives = query_all_drive_metadata();
        self.layout_dirty = true;
        self.notify_repaint();
    }

    fn set_drives(&mut self, drives: Vec<BridgeDriveMetadata>) {
        self.drives = drives
            .into_iter()
            .map(|d| DriveMetadata {
                root_path: d.root_path,
                volume_label: d.volume_label,
                file_system: d.file_system,
                drive_type: d.drive_type,
                total_bytes: d.total_bytes,
                free_bytes: d.free_bytes,
                used_bytes: d.used_bytes,
                space_known: d.is_ready && d.total_bytes > 0,
            })
            .collect();
        self.layout_dirty = true;
        self.notify_repaint();
    }

    fn set_scope_path(&mut self, scope_path: &str) {
        if !windows_path_equal(&self.scope_path, scope_path) {
            self.scope_path = scope_path.to_owned();
            self.notify_repaint();
        }
    }

    fn scope_path(&self) -> &str {
        &self.scope_path
    }

    fn set_scan_progress(&mut self, scanning: bool, files: u64, folders: u64, bytes: u64) {
        self.scanning = scanning;
        self.scan_files = files;
        self.scan_folders = folders;
        self.scan_bytes = bytes;
        self.notify_repaint();
    }

    fn is_scanning(&self) -> bool {
        self.scanning
    }

    fn set_use_allocated(&mut self, use_allocated: bool) {
        if self.use_allocated != use_allocated {
            self.use_allocated = use_allocated;
            self.request_or_apply_ranking();
            self.layout_dirty = true;
            self.notify_repaint();
        }
    }

    fn use_allocated(&self) -> bool {
        self.use_allocated
    }

    fn selected_item(&self) -> Option<BridgeFileItem> {
        self.selected_row
            .and_then(|r| self.build_file_item_for_row(r))
    }

    fn selected_path(&self) -> String {
        self.selected_item()
            .map(|i| i.full_path)
            .unwrap_or_default()
    }

    fn clear_device_resources(&mut self) {}

    fn set_bounds(&mut self, bounds: BridgeRectF) {
        let next = RectF::new(bounds.left, bounds.top, bounds.right, bounds.bottom);
        if next != self.bounds {
            self.bounds = next;
            self.layout_dirty = true;
        }
    }

    fn on_mouse_move(&mut self, x_dip: f32, y_dip: f32) -> bool {
        if self.scrollbar.on_mouse_move(x_dip, y_dip) {
            return true;
        }
        let next = self.hit_test(x_dip, y_dip);
        if next != self.hovered {
            self.hovered = next;
            return true;
        }
        false
    }

    fn on_mouse_leave(&mut self) -> bool {
        let changed = self.hovered != HitTarget::default();
        self.hovered = HitTarget::default();
        changed
    }

    fn on_lbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool {
        if self.scrollbar.on_lbutton_down(x_dip, y_dip) {
            return true;
        }
        let hit = self.hit_test(x_dip, y_dip);
        if hit.kind != HitKind::None {
            self.pressed = hit;
            self.activate_hit(hit);
            return true;
        }
        false
    }

    fn on_lbutton_up(&mut self, _x_dip: f32, _y_dip: f32) -> bool {
        self.pressed = HitTarget::default();
        self.scrollbar.on_lbutton_up()
    }

    fn on_lbutton_dblclk(&mut self, x_dip: f32, y_dip: f32) -> bool {
        let hit = self.hit_test(x_dip, y_dip);
        if matches!(hit.kind, HitKind::ScanOrCancel | HitKind::DriveCardAnalyze) {
            // The first press started the scan. The second must neither cancel nor restart it.
            return true;
        }
        if hit.kind == HitKind::LeaderboardRow {
            let idx = hit.index as usize;
            // A new ranking between the two clicks may have put another row here.
            if self.selected_row == Some(idx)
                && let Some(row) = self.leaderboard_rows.get(idx).cloned()
            {
                if self.active_tab == LeaderboardTab::FileExtensions {
                    let scope = self.scope_path.clone();
                    if let Some(cb) = self.callbacks.as_ref() {
                        (cb.on_open_disk_map_extension)(&scope, row.ext_id);
                    }
                    return true;
                }
                if let Some(tree) = self.tree.as_ref()
                    && (row.node_idx as usize) < tree.nodes.len()
                    && let Some(cb) = self.callbacks.as_ref()
                {
                    (cb.on_open_path)(&tree.full_path_of(row.node_idx), row.is_dir);
                    return true;
                }
            }
        }
        false
    }

    fn on_rbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool {
        let hit = self.hit_test(x_dip, y_dip);
        if hit.kind == HitKind::LeaderboardRow {
            self.select_leaderboard_row(hit.index as usize, false);
            return true;
        }
        false
    }

    fn on_rbutton_up(&mut self, x_dip: f32, y_dip: f32, screen_pt: BridgePoint) -> bool {
        let hit = self.hit_test(x_dip, y_dip);
        if hit.kind == HitKind::LeaderboardRow
            && let Some(row) = self.leaderboard_rows.get(hit.index as usize)
            && row.node_idx != u32::MAX
            && let Some(tree) = self.tree.as_ref()
            && let Some(cb) = self.callbacks.as_ref()
        {
            (cb.on_context_menu)(&tree.full_path_of(row.node_idx), row.is_dir, screen_pt);
            return true;
        }
        false
    }

    fn on_mouse_wheel(&mut self, x_dip: f32, y_dip: f32, wheel_delta: i32) -> bool {
        if self.bounds.contains(x_dip, y_dip) {
            return self.scrollbar.scroll_by_wheel(wheel_delta, 64.0);
        }
        false
    }

    fn on_key_down(&mut self, vk: u16, _ctrl: bool, _shift: bool) -> bool {
        if vk == 0x0D && self.has_ranking_failed() {
            self.retry_ranking();
            return true;
        }
        if self.leaderboard_rows.is_empty() {
            return false;
        }
        match vk {
            0x26 => {
                // Up
                let next = self.selected_row.map_or(0, |r| r.saturating_sub(1));
                self.select_leaderboard_row(next, true);
                true
            }
            0x28 => {
                // Down
                let next = self
                    .selected_row
                    .map_or(0, |r| (r + 1).min(self.leaderboard_rows.len() - 1));
                self.select_leaderboard_row(next, true);
                true
            }
            _ => false,
        }
    }

    fn is_capturing_pointer(&self) -> bool {
        self.scrollbar.dragging
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_ui_core::storage::{
        K_STORAGE_CATEGORY_CODE, K_STORAGE_CATEGORY_VIDEOS, K_STORAGE_FLAG_ALLOCATED_KNOWN,
        K_STORAGE_FLAG_DIR, StorageNode, compute_storage_ranking_snapshot,
    };

    #[test]
    fn scrollbar_thumb_fits_a_very_short_view() {
        for height in 0..60 {
            let mut bar = ScrollbarState::default();
            bar.set_metrics(RectF::new(0.0, 0.0, 300.0, height as f32), 5000.0);
            let thumb = bar.thumb_rect();
            assert!(thumb.top >= 0.0 && thumb.bottom <= (height as f32).max(1.0) + 0.01);
        }
    }

    #[test]
    fn controls_fit_and_never_overlap_at_any_width() {
        let mut view = StorageAnalysisView::new();
        for width in (420..1800).step_by(13) {
            view.set_bounds(BridgeRectF {
                left: 300.0,
                top: 100.0,
                right: 300.0 + width as f32,
                bottom: 900.0,
            });
            view.rebuild_layout();
            let mut rects = vec![
                view.scope_picker_rect,
                view.metric_logical_rect,
                view.metric_allocated_rect,
                view.scan_button_rect,
                view.open_disk_map_rect,
            ];
            rects.extend(view.kpi_rects);
            rects.extend(view.tab_rects);
            for (i, a) in rects.iter().enumerate() {
                assert!(a.width() >= 64.0, "{width}: {a:?}");
                assert!(
                    a.left >= view.content_left - 0.1 && a.right <= view.content_right + 0.1,
                    "{width}: {a:?}"
                );
                for b in &rects[i + 1..] {
                    let apart = a.right <= b.left + 0.1
                        || b.right <= a.left + 0.1
                        || a.bottom <= b.top + 0.1
                        || b.bottom <= a.top + 0.1;
                    assert!(apart, "{width}: {a:?} overlaps {b:?}");
                }
            }
        }
    }

    #[test]
    fn compute_top_category_folders_ranks_and_breaks_ties_identically() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\".to_owned();
        let (o0, l0) = tree.append_name("C:");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 3,
            name_offset: o0,
            name_len: l0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        for d in 0..3u32 {
            let (off, len) = tree.append_name(&format!("d{d}"));
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                first_child_idx: 4 + d * 2,
                child_count: 2,
                name_offset: off,
                name_len: len,
                flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                ..Default::default()
            });
        }
        // d0: 500 code, 900 video
        // d1: 500 code, 100 video
        // d2: 0 code, 2000 video
        let specs = [
            (1u32, K_STORAGE_CATEGORY_CODE, 500u64),
            (1, K_STORAGE_CATEGORY_VIDEOS, 900),
            (2, K_STORAGE_CATEGORY_CODE, 500),
            (2, K_STORAGE_CATEGORY_VIDEOS, 100),
            (3, K_STORAGE_CATEGORY_VIDEOS, 2000),
            (3, K_STORAGE_CATEGORY_VIDEOS, 0),
        ];
        for (i, (parent, cat, bytes)) in specs.into_iter().enumerate() {
            let (off, len) = tree.append_name(&format!("f{i}.dat"));
            tree.nodes.push(StorageNode {
                parent_idx: parent,
                name_offset: off,
                name_len: len,
                category_index: cat,
                logical_bytes: bytes,
                allocated_bytes: bytes,
                estimated_allocated_bytes: bytes,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                file_count: 1,
                ..Default::default()
            });
        }
        let ruleset = StorageCategoryRuleset::from_defaults(0);
        let code_snap = compute_storage_ranking_snapshot(
            &tree,
            &ruleset,
            K_STORAGE_CATEGORY_CODE as i8,
            false,
            K_MAX_LEADERBOARD_ROWS,
        );
        let code_top: Vec<(u32, u64)> = code_snap
            .largest_folders
            .iter()
            .map(|f| (f.node_idx, f.logical_bytes))
            .collect();
        assert_eq!(code_top, vec![(1, 500), (2, 500)]);

        let video_snap = compute_storage_ranking_snapshot(
            &tree,
            &ruleset,
            K_STORAGE_CATEGORY_VIDEOS as i8,
            false,
            K_MAX_LEADERBOARD_ROWS,
        );
        let video_top: Vec<(u32, u64)> = video_snap
            .largest_folders
            .iter()
            .map(|f| (f.node_idx, f.logical_bytes))
            .collect();
        assert_eq!(video_top, vec![(3, 2000), (1, 900), (2, 100)]);
    }

    #[test]
    fn release_backing_buffers_drops_tree_and_shrinks_leaderboard_and_category_caches() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\".to_owned();
        let (o0, l0) = tree.append_name("C:");
        let (o1, l1) = tree.append_name("movie.mp4");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 1,
            name_offset: o0,
            name_len: l0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: o1,
            name_len: l1,
            category_index: K_STORAGE_CATEGORY_VIDEOS,
            logical_bytes: 1_048_576,
            allocated_bytes: 1_048_576,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            file_count: 1,
            ..Default::default()
        });
        tree.finalize_rollups_at(false, 1);

        let arc_tree = Arc::new(tree);
        let weak_tree = Arc::downgrade(&arc_tree);
        let mut view = StorageAnalysisView::new();
        view.set_tree(Some(arc_tree));
        assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
        assert!(!view.leaderboard_rows.is_empty());
        assert!(!view.ranking_cache.is_empty());

        view.release_backing_buffers();
        assert!(view.tree().is_none());
        assert!(
            weak_tree.upgrade().is_none(),
            "StorageAnalysisView must drop its Arc<StorageTree>"
        );
        assert_eq!(view.leaderboard_rows.capacity(), 0);
        assert_eq!(view.ranking_cache.capacity(), 0);
        assert_eq!(view.category_layouts.capacity(), 0);
    }

    #[test]
    fn s4_s5_s6_s7_view_oracle_tab_reuse_cache_bounds_and_stale_rejection() {
        use ff_ui_core::storage::{
            K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_FLAG_PARTIAL,
            K_STORAGE_FLAG_SPARSE_OR_COMPRESSED, K_THIRTY_DAYS_FILETIME,
        };

        let now_ft = 134_100_000_000_000_000u64;
        let cutoff = now_ft - K_THIRTY_DAYS_FILETIME;

        let mut tree = StorageTree::new();
        tree.root_path = r"C:\ViewOracle".to_owned();
        let (r0, rl0) = tree.append_name("ViewOracle");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 3,
            name_offset: r0,
            name_len: rl0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        let ext_mp4 = tree.intern_extension(".mp4");
        let ext_pdf = tree.intern_extension(".pdf");
        let ext_bin = tree.intern_extension(".bin");
        let ext_rs = tree.intern_extension(".rs");

        // 3 folders: VideosDir (505 videos), DocsDir (1 doc + 1 unknown-alloc doc), MixedDir (sparse + phys)
        for (name, start, count, extra) in [
            ("VideosDir", 4u32, 505u32, 0u8),
            ("DocsDir", 509, 2, K_STORAGE_FLAG_PARTIAL),
            ("MixedDir", 511, 2, 0),
        ] {
            let (o, l) = tree.append_name(name);
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                first_child_idx: start,
                child_count: count,
                name_offset: o,
                name_len: l,
                flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN | extra,
                ..Default::default()
            });
        }
        for i in 0..505u64 {
            let (o, l) = tree.append_name(&format!("vid_{i:04}.mp4"));
            let sz = 30_000_000 + i * 4096;
            tree.nodes.push(StorageNode {
                parent_idx: 1,
                name_offset: o,
                name_len: l,
                ext_id: ext_mp4,
                category_index: K_STORAGE_CATEGORY_VIDEOS,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: sz,
                allocated_bytes: sz,
                estimated_allocated_bytes: sz,
                modified_time: now_ft,
                ..Default::default()
            });
        }
        // DocsDir files
        let (o, l) = tree.append_name("report.pdf");
        tree.nodes.push(StorageNode {
            parent_idx: 2,
            name_offset: o,
            name_len: l,
            ext_id: ext_pdf,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 14_000_000,
            allocated_bytes: 14_000_000,
            estimated_allocated_bytes: 14_000_000,
            modified_time: cutoff,
            ..Default::default()
        });
        let (o, l) = tree.append_name("old_unknown.pdf");
        tree.nodes.push(StorageNode {
            parent_idx: 2,
            name_offset: o,
            name_len: l,
            ext_id: ext_pdf,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: 0, // unknown allocation
            logical_bytes: 12_000_000,
            allocated_bytes: 0,
            estimated_allocated_bytes: 12_000_000,
            modified_time: cutoff - 1,
            ..Default::default()
        });
        // MixedDir: sparse logical leader vs physical leader
        let (o, l) = tree.append_name("sparse_leader.bin");
        tree.nodes.push(StorageNode {
            parent_idx: 3,
            name_offset: o,
            name_len: l,
            ext_id: ext_bin,
            category_index: K_STORAGE_CATEGORY_CODE,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN | K_STORAGE_FLAG_SPARSE_OR_COMPRESSED,
            logical_bytes: 200_000_000,
            allocated_bytes: 4_096,
            estimated_allocated_bytes: 4_096,
            modified_time: now_ft,
            ..Default::default()
        });
        let (o, l) = tree.append_name("physical_leader.rs");
        tree.nodes.push(StorageNode {
            parent_idx: 3,
            name_offset: o,
            name_len: l,
            ext_id: ext_rs,
            category_index: K_STORAGE_CATEGORY_CODE,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 80_000_000,
            allocated_bytes: 80_000_000,
            estimated_allocated_bytes: 80_000_000,
            modified_time: now_ft,
            ..Default::default()
        });
        tree.finalize_rollups_at(false, now_ft);
        let arc_tree = Arc::new(tree);

        let mut view = StorageAnalysisView::new();
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 1200.0,
            bottom: 800.0,
        });
        view.set_tree(Some(Arc::clone(&arc_tree)));
        assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));

        // S4: Documents filter finds both PDFs even though 505 larger videos exist.
        view.set_active_category_filter(K_STORAGE_CATEGORY_DOCUMENTS as i8);
        assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
        assert_eq!(view.tab_counts(), [2, 1, 1, 1]);
        assert_eq!(view.leaderboard_row_summary(0).unwrap().name, "report.pdf");
        assert!((view.leaderboard_row_summary(0).unwrap().bar_ratio - 1.0).abs() < 1e-4);

        // S7: Switching through all 4 tabs reuses the cached snapshot with zero new worker jobs!
        let jobs_before_tabs = view.ranking_stats().completed_jobs;
        for tab in [
            LeaderboardTab::LargestFolders,
            LeaderboardTab::RecentLarge,
            LeaderboardTab::FileExtensions,
            LeaderboardTab::LargestFiles,
        ] {
            view.set_active_tab(tab);
        }
        assert_eq!(
            view.ranking_stats().completed_jobs,
            jobs_before_tabs,
            "tab switches must reuse cached snapshot without full-tree recomputation"
        );

        // S5: Category folder preserves independent logical vs measured vs estimated fields!
        view.set_active_tab(LeaderboardTab::LargestFolders);
        let folder_row = view.leaderboard_row_summary(0).unwrap();
        assert_eq!(folder_row.name, "DocsDir");
        assert_eq!(folder_row.logical_bytes, 26_000_000);
        assert_eq!(folder_row.allocated_bytes, 14_000_000);
        assert_eq!(folder_row.estimated_allocated_bytes, 26_000_000);
        assert_eq!(folder_row.allocation_coverage, AllocationCoverage::Partial);

        // S5: Metric toggle swaps sparse_leader.bin and physical_leader.rs in Code filter!
        view.set_active_tab(LeaderboardTab::LargestFiles);
        view.set_active_category_filter(K_STORAGE_CATEGORY_CODE as i8);
        assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
        assert_eq!(
            view.leaderboard_row_summary(0).unwrap().name,
            "sparse_leader.bin"
        );
        view.set_use_allocated(true);
        assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
        assert_eq!(
            view.leaderboard_row_summary(0).unwrap().name,
            "physical_leader.rs"
        );

        // S6: Committed custom ruleset moves .pdf to "Research" without rescanning.
        let custom_rs = Arc::new(StorageCategoryRuleset::from_settings(
            &[
                ("Videos".to_owned(), ".mp4".to_owned()),
                ("Research".to_owned(), ".pdf".to_owned()),
                ("Code".to_owned(), ".rs;.bin".to_owned()),
            ],
            1,
        ));
        let research_idx = custom_rs.find_category_index("Research").unwrap();
        view.set_category_ruleset(Arc::clone(&custom_rs));
        view.set_active_category_filter(research_idx as i8);
        view.set_active_tab(LeaderboardTab::FileExtensions);
        assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
        assert_eq!(view.leaderboard_row_summary(0).unwrap().name, ".pdf");
        assert_eq!(
            view.leaderboard_row_summary(0).unwrap().secondary_text,
            "Research"
        );

        // S7: Unchanged repaints perform zero full-tree passes and zero new worker jobs!
        let jobs_before_paint = view.ranking_stats().completed_jobs;
        let mut renderer = D2DRenderer::new();
        let theme = UiTheme::default();
        for _ in 0..10 {
            view.render(&mut renderer, &theme, true);
        }
        assert_eq!(view.ranking_stats().full_tree_passes_on_paint, 0);
        assert_eq!(view.ranking_stats().completed_jobs, jobs_before_paint);

        // S7: LRU cache stays strictly bounded to K_MAX_RANKING_CACHE_VARIANTS (8).
        for cat in -1..=3i8 {
            for alloc in [false, true] {
                view.set_use_allocated(alloc);
                view.set_active_category_filter(cat);
                assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
                assert!(
                    view.ranking_stats().cached_variants <= K_MAX_RANKING_CACHE_VARIANTS,
                    "cache exceeded bound"
                );
            }
        }

        // S7: Concurrent tree replacement rejects stale results and displays only the final tree.
        let mut tree2 = StorageTree::new();
        tree2.root_path = r"C:\Replacement".to_owned();
        let (r2, rl2) = tree2.append_name("Replacement");
        tree2.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 1,
            name_offset: r2,
            name_len: rl2,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        let e2 = tree2.intern_extension(".pdf");
        let (f2, fl2) = tree2.append_name("final_doc.pdf");
        tree2.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: f2,
            name_len: fl2,
            ext_id: e2,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 5_000_000,
            allocated_bytes: 5_000_000,
            estimated_allocated_bytes: 5_000_000,
            modified_time: now_ft,
            ..Default::default()
        });
        tree2.finalize_rollups_at(false, now_ft);
        let arc_tree2 = Arc::new(tree2);

        // Fire rapid filter/metric changes then replace the tree immediately.
        view.set_active_tab(LeaderboardTab::LargestFiles);
        view.set_use_allocated(false);
        view.set_active_category_filter(1);
        view.set_active_category_filter(2);
        view.set_tree(Some(arc_tree2));
        view.set_active_category_filter(research_idx as i8);
        assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
        assert_eq!(view.leaderboard_row_count(), 1);
        assert_eq!(
            view.leaderboard_row_summary(0).unwrap().name,
            "final_doc.pdf"
        );
    }

    fn small_tree() -> Arc<StorageTree> {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Small".to_owned();
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 2,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        for (name, bytes) in [("a.pdf", 300), ("b.rs", 200)] {
            let (name_offset, name_len) = tree.append_name(name);
            let (ext_id, category_index) = tree.intern_extension_for_name(name);
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                name_offset,
                name_len,
                ext_id,
                category_index,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: bytes,
                allocated_bytes: bytes,
                ..Default::default()
            });
        }
        tree.finalize_rollups_at(false, 134_100_000_000_000_000);
        Arc::new(tree)
    }

    const SETTLE: Duration = Duration::from_secs(10);

    #[test]
    fn s10_failed_worker_start_settles_and_the_same_request_can_be_retried() {
        use crate::worker_lane::test_support::lifetime_with_failures;
        use std::sync::atomic::AtomicUsize;

        let failing = Arc::new(AtomicUsize::new(3));
        let mut view = StorageAnalysisView::new();
        view.ranking_spawner = lifetime_with_failures(4, &failing).spawner;
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 1200.0,
            bottom: 2000.0,
        });
        view.set_tree(Some(small_tree()));
        let generation = view.tree_generation;
        assert!(view.has_ranking_failed() && !view.is_ranking_pending());
        assert_eq!(view.leaderboard_row_count(), 0);

        // Painting and polling never start a worker again.
        for _ in 0..100 {
            let _ = view.poll_and_apply_ranking();
        }
        assert_eq!(failing.load(Ordering::SeqCst), 2);

        // Selecting the same tab again retries, and so does the key.
        view.set_active_tab(LeaderboardTab::LargestFiles);
        assert_eq!(failing.load(Ordering::SeqCst), 1);
        assert!(view.on_key_down(0x0D, false, false));
        assert_eq!(failing.load(Ordering::SeqCst), 0);
        assert!(view.has_ranking_failed());

        // Clicking the message succeeds without a new tree or a different selection.
        view.rebuild_layout();
        let (x, y) = (view.content_left + 40.0, view.leaderboard_rows_top_y + 20.0);
        assert!(view.on_lbutton_down(x, y));
        assert!(view.wait_for_ranking_ready(SETTLE));
        assert!(!view.has_ranking_failed());
        assert_eq!(view.leaderboard_row_count(), 2);
        assert_eq!(view.tree_generation, generation);
        assert_eq!(view.ranking_stats().failed_jobs, 3);
    }

    #[test]
    fn s10_worker_crash_fails_its_own_request_and_retries_recover() {
        let mut view = StorageAnalysisView::new();
        let crash = Arc::new(AtomicBool::new(true));
        let left = Arc::clone(&crash);
        view.before_ranking = Some(Arc::new(move |_| {
            assert!(!left.swap(false, Ordering::SeqCst), "injected crash");
        }));
        view.set_tree(Some(small_tree()));
        assert!(view.wait_for_ranking_ready(SETTLE));
        assert!(view.has_ranking_failed());
        view.retry_ranking();
        assert!(view.wait_for_ranking_ready(SETTLE));
        assert!(!view.has_ranking_failed());
        assert_eq!(view.leaderboard_row_count(), 2);
    }

    #[test]
    fn s10_crash_on_a_superseded_request_leaves_the_newer_one_alone() {
        use crate::worker_lane::test_support::{Gate, OpenOnDrop, wait_for};
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(Arc::clone(&gate));
        let mut view = StorageAnalysisView::new();
        let hold = Arc::clone(&gate);
        view.before_ranking = Some(Arc::new(move |key| {
            if key.category_filter < 0 {
                hold.pass();
                panic!("injected crash");
            }
        }));
        view.set_tree(Some(small_tree()));
        wait_for("the first request to run", || gate.entered() == 1);
        let documents = ff_ui_core::storage::K_STORAGE_CATEGORY_DOCUMENTS as i8;
        view.set_active_category_filter(documents);
        gate.open();
        assert!(view.wait_for_ranking_ready(SETTLE));
        assert!(
            !view.has_ranking_failed(),
            "the stale crash reached a newer request"
        );
        assert_eq!(view.leaderboard_row_count(), 1);
        assert_eq!(view.leaderboard_row_summary(0).unwrap().name, "a.pdf");
    }

    #[test]
    fn s10_returning_to_an_abandoned_request_computes_it_again() {
        let mut view = StorageAnalysisView::new();
        view.set_tree(Some(small_tree()));
        assert!(view.wait_for_ranking_ready(SETTLE));
        let documents = ff_ui_core::storage::K_STORAGE_CATEGORY_DOCUMENTS as i8;
        view.set_active_category_filter(documents);
        view.set_active_category_filter(-1);
        assert_eq!(view.leaderboard_row_count(), 2);
        std::thread::sleep(Duration::from_millis(50));
        let _ = view.poll_and_apply_ranking();
        view.set_active_category_filter(documents);
        assert!(view.wait_for_ranking_ready(SETTLE));
        assert_eq!(view.leaderboard_row_count(), 1);
    }

    #[test]
    fn s10_switching_tabs_while_a_filter_is_pending_shows_no_rows_of_the_old_filter() {
        use crate::worker_lane::test_support::{Gate, OpenOnDrop};
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(Arc::clone(&gate));
        let mut view = StorageAnalysisView::new();
        view.set_tree(Some(small_tree()));
        assert!(view.wait_for_ranking_ready(SETTLE));
        let hold = Arc::clone(&gate);
        view.before_ranking = Some(Arc::new(move |_| hold.pass()));
        view.set_active_category_filter(ff_ui_core::storage::K_STORAGE_CATEGORY_DOCUMENTS as i8);
        view.set_active_tab(LeaderboardTab::FileExtensions);
        view.mark_incomplete(ScanCoverageStatus::Cancelled);
        assert_eq!(view.leaderboard_row_count(), 0);
        gate.open();
        assert!(view.wait_for_ranking_ready(SETTLE));
        assert_eq!(view.leaderboard_row_count(), 1);
    }
}
