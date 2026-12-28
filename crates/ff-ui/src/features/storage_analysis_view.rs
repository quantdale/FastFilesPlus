//! Fluent 2 Storage Analytics Dashboard (`StorageAnalysisView.*`), implementing
//! [`StorageAnalysisHost`] with drive health cards, 5-column KPI strip,
//! interactive category proportion bar + chips, and virtualized leaderboards
//! with recursive per-category cross-filtering.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ffi::c_void;
use std::sync::Arc;

use ff_protocol::windows_path::windows_path_equal;
use ff_ui_core::seams::treemap_semantics::treemap_format_size;
use ff_ui_core::storage::{
    AllocationCoverage, CushionTreemap, ScanCoverageStatus, StorageTree,
    format_node_allocated_label, format_summary_allocated_label,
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
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct2D::{ID2D1Brush, ID2D1DeviceContext};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows_core::Interface;

use crate::shell_bridge::{
    BridgeDriveMetadata, BridgeFileItem, BridgeHwnd, BridgePoint, BridgeRectF,
    StorageAnalysisCallbacks, StorageAnalysisHost,
};

const K_MAX_LEADERBOARD_ROWS: usize = 200;
const K_ROW_HEIGHT: f32 = 34.0;
const K_HEADER_HEIGHT: f32 = 52.0;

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
        let thumb_h = ((vp_h / self.content_height.max(1.0)) * tr_h).clamp(24.0, tr_h);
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

/// Fluent 2 Storage Analytics dashboard view.
pub struct StorageAnalysisView {
    callbacks: Option<StorageAnalysisCallbacks>,
    owner_hwnd: BridgeHwnd,
    last_dpi_scale: f32,

    drives: Vec<DriveMetadata>,
    scope_path: String,
    tree: Option<Arc<StorageTree>>,
    tree_generation: u64,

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
    cached_cat_folders_key: (u64, i8, bool),
    cached_cat_folders: Vec<(u32, u64)>,
    data_dirty: bool,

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
    kpi_largest_folder_rect: RectF,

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
            last_dpi_scale: 1.0,
            drives: Vec::new(),
            scope_path: String::new(),
            tree: None,
            tree_generation: 0,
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
            cached_cat_folders_key: (0, -1, false),
            cached_cat_folders: Vec::new(),
            data_dirty: true,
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
            kpi_largest_folder_rect: RectF::default(),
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

    pub fn set_tree(&mut self, tree: Option<Arc<StorageTree>>) {
        if tree.is_none() {
            self.release_backing_buffers();
            self.notify_repaint();
            return;
        }
        self.tree = tree;
        self.tree_generation = self.tree_generation.wrapping_add(1).max(1);
        self.selected_row = None;
        self.data_dirty = true;
        self.layout_dirty = true;
        self.notify_repaint();
    }

    /// Drops the attached `StorageTree` and shrinks cached leaderboard/category buffers
    /// back to zero capacity when navigating away from Storage Analysis.
    pub fn release_backing_buffers(&mut self) {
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
        self.cached_cat_folders_key = (0, -1, false);
        self.cached_cat_folders.clear();
        self.cached_cat_folders.shrink_to_fit();
        self.category_layouts.clear();
        self.category_layouts.shrink_to_fit();
        self.data_dirty = true;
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

    /// Marks any displayed tree visibly incomplete when a scan is cancelled or fails
    /// after an intermediate snapshot was already shown.
    pub fn mark_incomplete(&mut self, status: ScanCoverageStatus) {
        self.scanning = false;
        if let Some(existing) = self.tree.as_ref() {
            let mut updated = (**existing).clone();
            updated.mark_coverage_status(status);
            self.tree = Some(Arc::new(updated));
        }
        self.data_dirty = true;
        self.layout_dirty = true;
        self.notify_repaint();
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
            self.data_dirty = true;
            self.layout_dirty = true;
            self.notify_repaint();
        }
    }

    pub fn set_active_tab(&mut self, tab: LeaderboardTab) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.selected_row = None;
            self.data_dirty = true;
            self.layout_dirty = true;
            self.notify_repaint();
        }
    }

    pub fn render(&mut self, renderer: &mut D2DRenderer, theme: &UiTheme, dark_theme: bool) {
        self.last_dpi_scale = renderer.dpi_scale().max(0.5);
        if self.data_dirty {
            self.rebuild_leaderboard_data();
        }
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
        self.scope_path.clone()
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

    fn rebuild_leaderboard_data(&mut self) {
        self.data_dirty = false;
        self.leaderboard_rows.clear();
        self.tab_counts = [0; 4];
        self.largest_folder_node_idx = u32::MAX;

        let Some(tree) = self.tree.as_ref() else {
            return;
        };
        if tree.nodes.is_empty() {
            return;
        }
        self.largest_folder_node_idx = tree
            .top_largest_folders
            .first()
            .copied()
            .unwrap_or(u32::MAX);

        let cat_filter = self.active_category_filter;
        let use_alloc = self.use_allocated;

        let files_filtered: Vec<u32> = tree
            .top_largest_files
            .iter()
            .copied()
            .filter(|&idx| {
                cat_filter < 0
                    || tree
                        .nodes
                        .get(idx as usize)
                        .is_some_and(|n| n.category_index == cat_filter as u8)
            })
            .take(K_MAX_LEADERBOARD_ROWS)
            .collect();

        // Compute top-K per-category folder sums lazily via dir-only BFS + top-200 min-heap,
        // and cache per `(tree_generation, cat_filter, use_alloc)` so tab switches skip BFS.
        let folders_filtered: Vec<(u32, u64)> = if cat_filter >= 0 {
            let cache_key = (self.tree_generation, cat_filter, use_alloc);
            if self.cached_cat_folders_key != cache_key {
                self.cached_cat_folders =
                    compute_top_category_folders(tree, cat_filter as u8, use_alloc);
                self.cached_cat_folders_key = cache_key;
            }
            self.cached_cat_folders.clone()
        } else {
            tree.top_largest_folders
                .iter()
                .copied()
                .take(K_MAX_LEADERBOARD_ROWS)
                .map(|idx| (idx, tree.metric_bytes(idx, use_alloc)))
                .collect()
        };

        let recent_filtered: Vec<u32> = tree
            .recent_large_files
            .iter()
            .copied()
            .filter(|&idx| {
                cat_filter < 0
                    || tree
                        .nodes
                        .get(idx as usize)
                        .is_some_and(|n| n.category_index == cat_filter as u8)
            })
            .take(K_MAX_LEADERBOARD_ROWS)
            .collect();

        let mut ext_filtered: Vec<_> = tree
            .extension_breakdown
            .iter()
            .filter(|e| cat_filter < 0 || e.category_index == cat_filter as u8)
            .cloned()
            .collect();
        if use_alloc {
            ext_filtered.sort_by_key(|e| std::cmp::Reverse(e.effective_allocated_bytes()));
        }
        ext_filtered.truncate(K_MAX_LEADERBOARD_ROWS);

        self.tab_counts = [
            files_filtered.len(),
            folders_filtered.len(),
            recent_filtered.len(),
            ext_filtered.len(),
        ];

        match self.active_tab {
            LeaderboardTab::LargestFiles | LeaderboardTab::RecentLarge => {
                let list = if self.active_tab == LeaderboardTab::LargestFiles {
                    &files_filtered
                } else {
                    &recent_filtered
                };
                let max_b = list
                    .first()
                    .map_or(1, |&idx| tree.metric_bytes(idx, use_alloc).max(1));
                for &idx in list {
                    let node = &tree.nodes[idx as usize];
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
                        name: tree.name_of(idx).to_owned(),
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
                let max_b = folders_filtered.first().map_or(1, |&(_, b)| b.max(1));
                for (idx, bytes) in folders_filtered {
                    let node = &tree.nodes[idx as usize];
                    let parent_path = if node.parent_idx != u32::MAX {
                        tree.full_path_of(node.parent_idx)
                    } else {
                        String::new()
                    };
                    self.leaderboard_rows.push(LeaderboardRow {
                        node_idx: idx,
                        ext_id: 0,
                        is_dir: true,
                        is_cloud_placeholder: node.is_cloud_placeholder(),
                        is_sparse_or_compressed: node.is_sparse_or_compressed(),
                        is_partial: node.is_partial(),
                        is_hard_link_alias: false,
                        is_identity_uncertain: node.is_identity_uncertain(),
                        name: tree.name_of(idx).to_owned(),
                        secondary_text: parent_path,
                        logical_bytes: if cat_filter >= 0 {
                            bytes
                        } else {
                            node.logical_bytes
                        },
                        allocated_bytes: if cat_filter >= 0 {
                            bytes
                        } else {
                            node.allocated_bytes
                        },
                        estimated_allocated_bytes: if cat_filter >= 0 {
                            bytes
                        } else {
                            node.effective_allocated_bytes()
                        },
                        allocated_known: node.is_allocated_known(),
                        allocation_coverage: node.allocation_coverage(),
                        modified_time: node.modified_time,
                        bar_ratio: (bytes as f32 / max_b as f32).clamp(0.0, 1.0),
                    });
                }
            }
            LeaderboardTab::FileExtensions => {
                let max_b = ext_filtered.first().map_or(1, |e| {
                    (if use_alloc {
                        e.effective_allocated_bytes()
                    } else {
                        e.logical_bytes
                    })
                    .max(1)
                });
                for ext in ext_filtered {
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
                        secondary_text: StorageTree::category_label(ext.category_index).to_owned(),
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
        self.scope_picker_rect = RectF::new(hx, y, hx + 190.0, y + 32.0);
        hx += 198.0;
        self.metric_logical_rect = RectF::new(hx, y, hx + 64.0, y + 32.0);
        hx += 66.0;
        self.metric_allocated_rect = RectF::new(hx, y, hx + 74.0, y + 32.0);
        hx += 82.0;
        self.scan_button_rect = RectF::new(hx, y, hx + 92.0, y + 32.0);
        self.open_disk_map_rect = RectF::new((right - 146.0).max(hx + 100.0), y, right, y + 32.0);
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

        // 3. 5-column KPI strip.
        self.kpi_strip_rect = RectF::new(left, y, right, y + 66.0);
        let kpi_w = width / 5.0;
        self.kpi_largest_folder_rect = RectF::new(left + 4.0 * kpi_w, y, right, y + 66.0);
        y += 84.0;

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
        if let Some(tree) = self.tree.as_ref() {
            let total_bytes: u64 = tree
                .category_breakdown
                .iter()
                .map(|c| {
                    if self.use_allocated {
                        c.effective_allocated_bytes()
                    } else {
                        c.logical_bytes
                    }
                })
                .sum();
            for cat in &tree.category_breakdown {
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
        let mut tx = left;
        for i in 0..4 {
            let tw = 148.0;
            self.tab_rects[i] = RectF::new(tx, y, (tx + tw).min(right), y + 28.0);
            tx += tw + 8.0;
        }
        y += 36.0;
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
        if self.largest_folder_node_idx != u32::MAX
            && self.kpi_largest_folder_rect.contains(x_dip, cy)
        {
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
        let col_w = sr.width() / 5.0;
        for (i, (title, val)) in items.iter().enumerate() {
            let x = sr.left + i as f32 * col_w + 14.0;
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
                StorageTree::category_label(seg.category_index),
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
        self.callbacks = Some(callbacks);
    }

    fn set_owner_hwnd(&mut self, hwnd: BridgeHwnd) {
        self.owner_hwnd = hwnd;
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
            self.data_dirty = true;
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
        if hit.kind == HitKind::LeaderboardRow {
            let idx = hit.index as usize;
            if let Some(row) = self.leaderboard_rows.get(idx).cloned() {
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

/// Computes the top `K_MAX_LEADERBOARD_ROWS` folders with non-zero bytes in `target_cat`
/// using a directory-only BFS and a bounded min-heap (avoiding full O(D log D) sort).
fn compute_top_category_folders(
    tree: &StorageTree,
    target_cat: u8,
    use_alloc: bool,
) -> Vec<(u32, u64)> {
    let node_count = tree.nodes.len();
    if node_count <= 1 || !tree.nodes[0].is_dir() {
        return Vec::new();
    }
    let mut bfs_dirs = Vec::with_capacity((node_count / 8).max(16));
    bfs_dirs.push(0u32);
    let mut cursor = 0usize;
    while cursor < bfs_dirs.len() {
        let u = bfs_dirs[cursor] as usize;
        cursor += 1;
        let node = &tree.nodes[u];
        if node.child_count == 0 {
            continue;
        }
        let s = node.first_child_idx as usize;
        let e = s.saturating_add(node.child_count as usize).min(node_count);
        for c in s..e {
            if tree.nodes[c].is_dir() {
                bfs_dirs.push(c as u32);
            }
        }
    }

    let mut dir_sums = vec![0u64; node_count];
    // Min-heap keeping top K by (bytes desc, node_idx asc):
    // BinaryHeap is a max-heap, so `(Reverse(bytes), node_idx)` pops smallest bytes / largest idx first.
    let mut heap: BinaryHeap<(Reverse<u64>, u32)> =
        BinaryHeap::with_capacity(K_MAX_LEADERBOARD_ROWS + 1);
    let mut min_top_bytes = 0u64;

    for &idx in bfs_dirs.iter().rev() {
        let node = &tree.nodes[idx as usize];
        let mut total = 0u64;
        if node.child_count > 0 {
            let s = node.first_child_idx as usize;
            let e = s.saturating_add(node.child_count as usize).min(node_count);
            for (c, &child_dir_sum) in dir_sums.iter().enumerate().take(e).skip(s) {
                let child = &tree.nodes[c];
                if child.is_dir() {
                    total = total.saturating_add(child_dir_sum);
                } else if child.category_index == target_cat {
                    total = total.saturating_add(tree.metric_bytes(c as u32, use_alloc));
                }
            }
        }
        dir_sums[idx as usize] = total;
        if idx != 0 && total > 0 {
            if heap.len() < K_MAX_LEADERBOARD_ROWS {
                heap.push((Reverse(total), idx));
                if heap.len() == K_MAX_LEADERBOARD_ROWS
                    && let Some(&(Reverse(b), _)) = heap.peek()
                {
                    min_top_bytes = b;
                }
            } else if total >= min_top_bytes {
                let candidate = (Reverse(total), idx);
                let mut replaced = false;
                if let Some(mut top) = heap.peek_mut()
                    && candidate < *top
                {
                    *top = candidate;
                    replaced = true;
                }
                if replaced && let Some(&(Reverse(b), _)) = heap.peek() {
                    min_top_bytes = b;
                }
            }
        }
    }

    let mut out: Vec<(u32, u64)> = heap.into_iter().map(|(Reverse(b), idx)| (idx, b)).collect();
    out.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_ui_core::storage::{
        K_STORAGE_CATEGORY_CODE, K_STORAGE_CATEGORY_VIDEOS, K_STORAGE_FLAG_ALLOCATED_KNOWN,
        K_STORAGE_FLAG_DIR, StorageNode,
    };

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
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                file_count: 1,
                ..Default::default()
            });
        }
        let code_top = compute_top_category_folders(&tree, K_STORAGE_CATEGORY_CODE, false);
        assert_eq!(code_top, vec![(1, 500), (2, 500)]);
        let video_top = compute_top_category_folders(&tree, K_STORAGE_CATEGORY_VIDEOS, false);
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
        view.rebuild_leaderboard_data();
        view.cached_cat_folders = vec![(0, 1_048_576)];
        assert!(!view.leaderboard_rows.is_empty());

        view.release_backing_buffers();
        assert!(view.tree().is_none());
        assert!(
            weak_tree.upgrade().is_none(),
            "StorageAnalysisView must drop its Arc<StorageTree>"
        );
        assert_eq!(view.leaderboard_rows.capacity(), 0);
        assert_eq!(view.cached_cat_folders.capacity(), 0);
        assert_eq!(view.category_layouts.capacity(), 0);
    }
}
