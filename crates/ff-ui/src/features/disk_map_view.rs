//! Synchronized Folder Tree + File Types Legend + 120 FPS Cushion Squarified
//! Treemap (`DiskMapView.*`), implementing [`DiskMapHost`].

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ff_protocol::windows_path::windows_path_equal;
use ff_ui_core::seams::display_path::compact_path_label;
use ff_ui_core::seams::storage_percentage::compute_storage_percentage;
use ff_ui_core::seams::treemap_semantics::treemap_format_size;
use ff_ui_core::storage::{
    CushionTreemap, ExtensionSummary, K_TREEMAP_MAX_DIMENSION, K_TREEMAP_MAX_PIXELS,
    ScanCoverageStatus, StorageCategoryRuleset, StorageTree, TreemapHitResult,
    TreemapLayoutOptions, clamp_treemap_dimensions_to_budget, format_node_allocated_label,
    format_summary_allocated_label,
};
use ff_ui_core::ui_theme::{ColorF, RectF, UiTheme};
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
use windows::Win32::Graphics::Direct2D::{
    D2D1_CAP_STYLE_FLAT, D2D1_DASH_STYLE_DASH, D2D1_INTERPOLATION_MODE_LINEAR,
    D2D1_STROKE_STYLE_PROPERTIES, ID2D1Bitmap1, ID2D1Brush, ID2D1DeviceContext, ID2D1Factory,
    ID2D1Factory1, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::Gdi::{ClientToScreen, InvalidateRect};
use windows_core::Interface;

use crate::features::storage_classifier::{ClassificationWake, StorageClassifier};
use crate::shell_bridge::{
    BridgeFileItem, BridgeHwnd, BridgePoint, BridgeRectF, DiskMapCallbacks, DiskMapHost,
};

const K_HEADER_HEIGHT: f32 = 44.0;
const K_BREADCRUMB_HEIGHT: f32 = 28.0;
const K_SPLITTER_HEIGHT: f32 = 6.0;
const K_TREE_HEADER_HEIGHT: f32 = 26.0;
const K_TREE_ROW_HEIGHT: f32 = 28.0;
const K_LEGEND_WIDTH: f32 = 240.0;
const K_MAX_VISIBLE_TREE_ROWS: usize = 250_000;
const K_RESIZE_DEBOUNCE_MS: u128 = 100;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeSortColumn {
    Name = 0,
    PercentOfParent = 1,
    Size = 2,
    OnDisk = 3,
    Items = 4,
    Files = 5,
    Folders = 6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderBtnId {
    DrivePicker,
    ScanOrCancel,
    MetricLogical,
    MetricAllocated,
    ColorCategory,
    ColorExtension,
    ToggleLegend,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ClearExtFilter,
}

#[derive(Debug, Clone, Copy)]
struct HeaderButton {
    id: HeaderBtnId,
    rect: RectF,
    enabled: bool,
    active: bool,
}

#[derive(Debug, Clone)]
struct BreadcrumbSegment {
    node_idx: u32,
    label: String,
    rect: RectF,
}

#[derive(Debug, Clone, Copy)]
struct VisibleTreeRow {
    node_idx: u32,
    depth: u16,
    percent_of_parent: f32,
    is_dir: bool,
    has_children: bool,
    is_expanded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TreemapBakeKey {
    scope_generation: u64,
    tree_generation: u64,
    device_generation: u64,
    zoom_root_idx: u32,
    pixel_width: u32,
    pixel_height: u32,
    use_allocated: bool,
    color_by_extension: bool,
    colorblind_safe: bool,
    highlight_ext_id: u16,
    dark_theme: bool,
}

impl TreemapBakeKey {
    const fn matches_revision_ignoring_size(&self, other: &Self) -> bool {
        self.scope_generation == other.scope_generation
            && self.tree_generation == other.tree_generation
            && self.device_generation == other.device_generation
            && self.zoom_root_idx == other.zoom_root_idx
            && self.use_allocated == other.use_allocated
            && self.color_by_extension == other.color_by_extension
            && self.colorblind_safe == other.colorblind_safe
            && self.highlight_ext_id == other.highlight_ext_id
            && self.dark_theme == other.dark_theme
    }
}

struct TreemapBakeRequest {
    key: TreemapBakeKey,
    tree: Arc<StorageTree>,
    options: TreemapLayoutOptions,
    cancel: Arc<AtomicBool>,
}

struct BakedTreemapFrame {
    key: TreemapBakeKey,
    treemap: CushionTreemap,
    bgra: Vec<u8>,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct TreemapBakeShared {
    pending_request: Option<TreemapBakeRequest>,
    active_cancel: Option<Arc<AtomicBool>>,
    ready_frame: Option<BakedTreemapFrame>,
    callbacks: Option<Arc<DiskMapCallbacks>>,
    stop: bool,
    completed_bakes: u64,
    cancelled_bakes: u64,
    peak_scratch_bytes: usize,
}

/// Diagnostic snapshot of off-thread treemap baking and memory budget state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskMapBakeStats {
    pub completed_bakes: u64,
    pub cancelled_bakes: u64,
    pub peak_scratch_bytes: usize,
    pub retained_treemap_bytes: usize,
    pub baked_texture_bytes: usize,
    pub failed_upload_attempts: u8,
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

    /// The rows in view, always within `row_count`, also when the list has just become shorter.
    fn shown_rows(&self, row_height: f32, row_count: usize) -> std::ops::Range<usize> {
        let first = ((self.scroll_y / row_height).floor().max(0.0) as usize).min(row_count);
        let viewport_height = self.viewport.bottom - self.viewport.top;
        let rows = (viewport_height / row_height).ceil().max(0.0) as usize + 2;
        first..(first + rows).min(row_count)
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

#[derive(Debug, Clone, Copy)]
struct TreeColLayout {
    show_on_disk: bool,
    name: RectF,
    percent: RectF,
    size: RectF,
    on_disk: RectF,
}

struct DebounceState {
    deadline: Option<Instant>,
    stop: bool,
    callbacks: Option<Arc<DiskMapCallbacks>>,
}

/// Narrows the toolbar to end at `right`: first the drive picker, then every button alike.
fn fit_header_buttons(buttons: &mut [HeaderButton], left: f32, right: f32) {
    const K_MIN_PICKER_WIDTH: f32 = 80.0;
    let end = |b: &[HeaderButton]| b.last().map_or(left, |last| last.rect.right);
    let overflow = end(buttons) - right;
    if overflow <= 0.0 {
        return;
    }
    if let Some((picker, rest)) = buttons.split_first_mut() {
        let cut = overflow.min((picker.rect.width() - K_MIN_PICKER_WIDTH).max(0.0));
        picker.rect.right -= cut;
        for b in rest {
            b.rect.left -= cut;
            b.rect.right -= cut;
        }
    }
    let used = end(buttons) - left;
    let room = (right - left).max(0.0);
    if used > room {
        let scale = room / used;
        for b in buttons {
            b.rect.left = left + (b.rect.left - left) * scale;
            b.rect.right = left + (b.rect.right - left) * scale;
        }
    }
}

/// Direct2D Cushion Treemap + synchronized Folder Tree + File Types Legend view.
pub struct DiskMapView {
    callbacks: Option<Arc<DiskMapCallbacks>>,
    owner_hwnd: BridgeHwnd,
    owner_hwnd_raw: Arc<AtomicIsize>,
    debounce_sync: Arc<(Mutex<DebounceState>, Condvar)>,
    debounce_worker: Option<JoinHandle<()>>,
    last_dpi_scale: f32,
    last_dark_theme: bool,

    scope_path: String,
    scope_generation: u64,
    device_generation: u64,
    cached_drives: Vec<DriveMetadata>,
    tree: Option<Arc<StorageTree>>,
    tree_generation: u64,
    category_ruleset: Arc<StorageCategoryRuleset>,
    classifier: StorageClassifier,
    scanning: bool,
    scan_files: u64,
    scan_folders: u64,
    scan_bytes: u64,

    use_allocated: bool,
    color_by_extension: bool,
    colorblind_safe: bool,
    show_legend: bool,
    highlight_ext_id: u16,
    zoom_root_idx: u32,
    zoom_stack: Vec<u32>,
    selected_node_idx: u32,

    sort_col: TreeSortColumn,
    sort_asc: bool,
    expanded_nodes: HashSet<u32>,
    visible_rows: Vec<VisibleTreeRow>,
    tree_rows_dirty: bool,
    tree_scrollbar: ScrollbarState,
    hovered_tree_row: Option<usize>,

    sorted_extensions: Vec<ExtensionSummary>,
    ext_rows_dirty: bool,
    ext_scrollbar: ScrollbarState,
    hovered_ext_row: Option<usize>,

    bounds: RectF,
    header_rect: RectF,
    breadcrumb_rect: RectF,
    top_pane_rect: RectF,
    tree_pane_rect: RectF,
    tree_header_rect: RectF,
    tree_viewport_rect: RectF,
    legend_pane_rect: RectF,
    legend_header_rect: RectF,
    legend_viewport_rect: RectF,
    splitter_rect: RectF,
    treemap_rect: RectF,

    split_ratio: f32,
    splitter_hovered: bool,
    splitter_dragging: bool,

    header_buttons: Vec<HeaderButton>,
    hovered_header_btn: Option<HeaderBtnId>,
    pressed_header_btn: Option<HeaderBtnId>,

    breadcrumbs: Vec<BreadcrumbSegment>,
    hovered_breadcrumb: Option<usize>,

    treemap: CushionTreemap,
    treemap_bitmap: Option<ID2D1Bitmap1>,
    baked_key: TreemapBakeKey,
    baked_texture_bytes: usize,
    in_flight_bake_key: Option<TreemapBakeKey>,
    upload_backoff_scale: f32,
    failed_upload_attempts: u8,
    failed_upload_key: Option<TreemapBakeKey>,
    bake_sync: Arc<(Mutex<TreemapBakeShared>, Condvar)>,
    bake_worker: Option<JoinHandle<()>>,
    selected_tile_rect: Option<RectF>,
    pending_resize_dim: Option<(u32, u32)>,
    last_resize_at: Option<Instant>,

    hovered_hit: TreemapHitResult,
    hover_mouse_x: f32,
    hover_mouse_y: f32,
    pointer_in_treemap: bool,

    dashed_stroke: Option<ID2D1StrokeStyle>,
}

impl Default for DiskMapView {
    fn default() -> Self {
        Self::new()
    }
}

impl DiskMapView {
    #[must_use]
    pub fn new() -> Self {
        Self {
            callbacks: None,
            owner_hwnd: BridgeHwnd(0),
            owner_hwnd_raw: Arc::new(AtomicIsize::new(0)),
            debounce_sync: Arc::new((
                Mutex::new(DebounceState {
                    deadline: None,
                    stop: false,
                    callbacks: None,
                }),
                Condvar::new(),
            )),
            debounce_worker: None,
            last_dpi_scale: 1.0,
            last_dark_theme: true,
            scope_path: String::new(),
            scope_generation: 1,
            device_generation: 1,
            cached_drives: Vec::new(),
            tree: None,
            tree_generation: 0,
            category_ruleset: Arc::new(StorageCategoryRuleset::from_defaults(0)),
            classifier: StorageClassifier::default(),
            scanning: false,
            scan_files: 0,
            scan_folders: 0,
            scan_bytes: 0,
            use_allocated: false,
            color_by_extension: false,
            colorblind_safe: false,
            show_legend: true,
            highlight_ext_id: 0,
            zoom_root_idx: 0,
            zoom_stack: Vec::new(),
            selected_node_idx: u32::MAX,
            sort_col: TreeSortColumn::Size,
            sort_asc: false,
            expanded_nodes: HashSet::new(),
            visible_rows: Vec::new(),
            tree_rows_dirty: true,
            tree_scrollbar: ScrollbarState::default(),
            hovered_tree_row: None,
            sorted_extensions: Vec::new(),
            ext_rows_dirty: true,
            ext_scrollbar: ScrollbarState::default(),
            hovered_ext_row: None,
            bounds: RectF::default(),
            header_rect: RectF::default(),
            breadcrumb_rect: RectF::default(),
            top_pane_rect: RectF::default(),
            tree_pane_rect: RectF::default(),
            tree_header_rect: RectF::default(),
            tree_viewport_rect: RectF::default(),
            legend_pane_rect: RectF::default(),
            legend_header_rect: RectF::default(),
            legend_viewport_rect: RectF::default(),
            splitter_rect: RectF::default(),
            treemap_rect: RectF::default(),
            split_ratio: 0.50,
            splitter_hovered: false,
            splitter_dragging: false,
            header_buttons: Vec::new(),
            hovered_header_btn: None,
            pressed_header_btn: None,
            breadcrumbs: Vec::new(),
            hovered_breadcrumb: None,
            treemap: CushionTreemap::new(),
            treemap_bitmap: None,
            baked_key: TreemapBakeKey::default(),
            baked_texture_bytes: 0,
            in_flight_bake_key: None,
            upload_backoff_scale: 1.0,
            failed_upload_attempts: 0,
            failed_upload_key: None,
            bake_sync: Arc::new((Mutex::new(TreemapBakeShared::default()), Condvar::new())),
            bake_worker: None,
            selected_tile_rect: None,
            pending_resize_dim: None,
            last_resize_at: None,
            hovered_hit: TreemapHitResult::default(),
            hover_mouse_x: 0.0,
            hover_mouse_y: 0.0,
            pointer_in_treemap: false,
            dashed_stroke: None,
        }
    }

    /// Updates the committed storage category ruleset and has any attached tree reclassified
    /// off the UI thread, without a filesystem rescan (S6, S9). Until
    /// [`Self::adopt_ready_classification`] installs the result, the legend is empty and no
    /// new treemap is baked, so colors of the previous rules are never presented as current.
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
        if self.tree.is_some() {
            self.tree_generation = self.tree_generation.wrapping_add(1).max(1);
            self.cancel_pending_bakes();
            self.baked_key = TreemapBakeKey::default();
            self.failed_upload_key = None;
            self.rebuild_extension_list();
            let _ = self.adopt_ready_classification();
            self.notify_repaint();
        }
    }

    /// Whether the attached tree still waits to be classified under the committed rules.
    #[must_use]
    pub fn is_classification_pending(&self) -> bool {
        self.tree
            .as_ref()
            .is_some_and(|t| !t.is_classified_by(&self.category_ruleset))
    }

    /// Installs the classification of the attached tree under the committed rules once it is
    /// ready. While it is not, makes sure it is being derived. Returns `true` when the
    /// attached tree became current on this call.
    pub fn adopt_ready_classification(&mut self) -> bool {
        if !self.is_classification_pending() {
            return false;
        }
        let Some(tree) = self.tree.as_mut() else {
            return false;
        };
        let Some(found) = self
            .classifier
            .request(tree, &self.category_ruleset, self.use_allocated)
        else {
            return false;
        };
        Arc::make_mut(tree).apply_classification(&found);
        self.ext_rows_dirty = true;
        self.notify_repaint();
        true
    }

    /// Waits up to `timeout` for the attached tree to be classified under the committed
    /// rules. Intended for deterministic tests and benchmarks.
    pub fn wait_for_classification(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let _ = self.adopt_ready_classification();
            if !self.is_classification_pending() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_micros(200));
        }
    }

    /// Called from the worker whenever [`Self::adopt_ready_classification`] is worth calling.
    pub(crate) fn set_classification_wake(&self, wake: ClassificationWake) {
        self.classifier.set_wake(wake);
    }

    /// Classifications derived for this view so far.
    #[must_use]
    pub fn completed_classifications(&self) -> u64 {
        self.classifier.completed()
    }

    #[cfg(test)]
    pub(crate) fn legend_row_count(&mut self) -> usize {
        if self.ext_rows_dirty {
            self.rebuild_extension_list();
        }
        self.sorted_extensions.len()
    }

    #[cfg(test)]
    pub(crate) fn set_classifier(&mut self, classifier: StorageClassifier) {
        self.classifier = classifier;
    }

    #[must_use]
    pub fn category_ruleset(&self) -> &Arc<StorageCategoryRuleset> {
        &self.category_ruleset
    }

    /// Attaches a new [`StorageTree`] revision.
    ///
    /// - On **same-scope** updates (progressive snapshots or refreshes of the same root path),
    ///   restores zoom root, zoom stack, selection, expanded folders, and highlighted extension
    ///   by normalized path/extension identity, falling back to the deepest surviving ancestor
    ///   if a zoomed folder disappears and invalidating removed selections (U7).
    /// - On **explicit scope changes** (different root path or `None`), bumps `scope_generation`,
    ///   cancels obsolete background bakes, and resets interaction context cleanly.
    pub fn set_tree(&mut self, tree: Option<Arc<StorageTree>>) {
        let Some(new_tree) = tree else {
            self.release_backing_buffers();
            self.rebuild_breadcrumb_layout();
            self.rebuild_header_layout();
            self.notify_repaint();
            return;
        };

        let same_scope = self.tree.as_ref().is_some_and(|old| {
            !old.root_path.is_empty() && windows_path_equal(&old.root_path, &new_tree.root_path)
        });

        let prev_zoom_root = self.zoom_root_idx;
        if same_scope {
            let old_tree = Arc::clone(self.tree.as_ref().expect("checked above"));
            let old_zoom_path = if (self.zoom_root_idx as usize) < old_tree.nodes.len() {
                Some(old_tree.full_path_of(self.zoom_root_idx))
            } else {
                None
            };
            let old_zoom_stack_paths: Vec<String> = self
                .zoom_stack
                .iter()
                .copied()
                .filter(|&idx| (idx as usize) < old_tree.nodes.len())
                .map(|idx| old_tree.full_path_of(idx))
                .collect();
            let old_selected = if (self.selected_node_idx as usize) < old_tree.nodes.len() {
                Some((
                    old_tree.full_path_of(self.selected_node_idx),
                    old_tree.nodes[self.selected_node_idx as usize].is_dir(),
                ))
            } else {
                None
            };
            let old_expanded_paths: Vec<String> = self
                .expanded_nodes
                .iter()
                .copied()
                .filter(|&idx| (idx as usize) < old_tree.nodes.len())
                .map(|idx| old_tree.full_path_of(idx))
                .collect();
            let old_highlight_ext = if self.highlight_ext_id != 0 {
                let s = old_tree.extension_of(self.highlight_ext_id);
                (!s.is_empty()).then(|| s.to_owned())
            } else {
                None
            };

            self.tree = Some(Arc::clone(&new_tree));
            self.tree_generation = self.tree_generation.wrapping_add(1).max(1);

            // 1. Restore zoom root by path, falling back to deepest surviving ancestor or root 0.
            let resolved_zoom = old_zoom_path
                .as_deref()
                .and_then(|p| resolve_dir_or_ancestor_by_path(&new_tree, p))
                .unwrap_or(0);
            self.zoom_root_idx = resolved_zoom;

            // 2. Restore surviving strict ancestors in zoom stack.
            self.zoom_stack.clear();
            for p in &old_zoom_stack_paths {
                if let Some(idx) = find_dir_node_by_path(&new_tree, p)
                    && idx != resolved_zoom
                    && is_descendant_or_self(&new_tree, resolved_zoom, idx)
                    && !self.zoom_stack.contains(&idx)
                {
                    self.zoom_stack.push(idx);
                }
            }

            // 3. Restore selection only if the exact identity (path + kind) survived within
            //    the resolved zoom root; otherwise invalidate instead of retargeting another node.
            self.selected_node_idx = old_selected
                .and_then(|(path, was_dir)| {
                    let idx = find_node_by_path(&new_tree, &path, Some(was_dir))?;
                    is_descendant_or_self(&new_tree, idx, resolved_zoom).then_some(idx)
                })
                .unwrap_or(u32::MAX);

            // 4. Restore surviving expanded directories and keep zoom root expanded.
            self.expanded_nodes.clear();
            for p in &old_expanded_paths {
                if let Some(idx) = find_dir_node_by_path(&new_tree, p) {
                    self.expanded_nodes.insert(idx);
                }
            }
            if !new_tree.nodes.is_empty() {
                self.expanded_nodes.insert(resolved_zoom);
            }

            // 5. Remap highlight extension ID by extension string.
            self.highlight_ext_id = old_highlight_ext
                .as_deref()
                .and_then(|ext| {
                    new_tree
                        .extensions
                        .iter()
                        .enumerate()
                        .skip(1)
                        .find(|(_, e)| e.eq_ignore_ascii_case(ext))
                        .map(|(i, _)| i as u16)
                })
                .unwrap_or(0);

            // If the zoomed target disappeared or moved, cancel obsolete bakes and drop stale
            // geometry/bitmap immediately so late images cannot retarget clicks (U7).
            let zoom_target_removed = old_zoom_path
                .as_deref()
                .is_some_and(|p| find_dir_node_by_path(&new_tree, p).is_none());
            if zoom_target_removed || resolved_zoom != prev_zoom_root {
                self.cancel_pending_bakes();
                self.treemap.clear_and_shrink();
                self.treemap_bitmap = None;
                self.baked_texture_bytes = 0;
                self.baked_key = TreemapBakeKey::default();
            } else {
                // Cancel any obsolete bake for the previous tree revision; keep current displayed
                // bitmap + matching hit geometry until the new revision finishes baking atomically.
                self.cancel_pending_bakes();
            }
        } else {
            self.scope_generation = self.scope_generation.wrapping_add(1).max(1);
            self.cancel_pending_bakes();
            self.treemap.clear_and_shrink();
            self.treemap_bitmap = None;
            self.baked_texture_bytes = 0;
            self.baked_key = TreemapBakeKey::default();
            self.upload_backoff_scale = 1.0;
            self.failed_upload_attempts = 0;
            self.failed_upload_key = None;

            self.tree = Some(new_tree);
            self.tree_generation = self.tree_generation.wrapping_add(1).max(1);
            self.zoom_root_idx = 0;
            self.zoom_stack.clear();
            self.selected_node_idx = if self.tree.as_ref().is_some_and(|t| !t.nodes.is_empty()) {
                0
            } else {
                u32::MAX
            };
            self.expanded_nodes.clear();
            self.expanded_nodes.insert(0);
        }

        self.failed_upload_key = None;
        self.tree_rows_dirty = true;
        self.ext_rows_dirty = true;
        self.hovered_hit = TreemapHitResult::default();
        self.selected_tile_rect = None;
        // A scan that started before a settings commit delivers trees with older rules (S6).
        if !self.adopt_ready_classification() && self.is_classification_pending() {
            self.rebuild_extension_list();
        }
        self.rebuild_breadcrumb_layout();
        self.rebuild_header_layout();
        self.notify_repaint();
    }

    /// Drops the attached `StorageTree`, GPU treemap bitmap, off-thread bake requests/frames,
    /// treemap layout geometry, and virtualized row caches so navigating away from Disk Map
    /// reclaims memory cleanly.
    pub fn release_backing_buffers(&mut self) {
        self.scope_generation = self.scope_generation.wrapping_add(1).max(1);
        self.cancel_pending_bakes();
        self.classifier.cancel_pending();
        self.tree = None;
        self.tree_generation = self.tree_generation.wrapping_add(1).max(1);
        self.scanning = false;
        self.scan_files = 0;
        self.scan_folders = 0;
        self.scan_bytes = 0;
        self.zoom_root_idx = 0;
        self.zoom_stack.clear();
        self.zoom_stack.shrink_to_fit();
        self.selected_node_idx = u32::MAX;
        self.expanded_nodes.clear();
        self.expanded_nodes.shrink_to_fit();
        self.visible_rows.clear();
        self.visible_rows.shrink_to_fit();
        self.sorted_extensions.clear();
        self.sorted_extensions.shrink_to_fit();
        self.tree_rows_dirty = true;
        self.ext_rows_dirty = true;
        self.hovered_tree_row = None;
        self.hovered_ext_row = None;
        self.treemap.clear_and_shrink();
        self.treemap_bitmap = None;
        self.baked_texture_bytes = 0;
        self.baked_key = TreemapBakeKey::default();
        self.in_flight_bake_key = None;
        self.upload_backoff_scale = 1.0;
        self.failed_upload_attempts = 0;
        self.failed_upload_key = None;
        self.selected_tile_rect = None;
        self.pending_resize_dim = None;
        self.last_resize_at = None;
        self.clear_resize_debounce_wake();
        self.hovered_hit = TreemapHitResult::default();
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
        if let Some(existing) = self.tree.as_mut() {
            Arc::make_mut(existing).mark_coverage_status(status);
        }
        self.rebuild_header_layout();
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

    /// Truthful formatted "On Disk" label for `node_idx` in the folder tree.
    #[must_use]
    pub fn format_row_on_disk_label(&self, node_idx: u32) -> Option<String> {
        let tree = self.tree.as_ref()?;
        let node = tree.nodes.get(node_idx as usize)?;
        Some(format_node_allocated_label(node))
    }

    /// Diagnostic metrics for off-thread treemap baking and memory budget verification.
    #[must_use]
    pub fn bake_stats(&self) -> DiskMapBakeStats {
        let (lock, _) = &*self.bake_sync;
        let st = lock.lock();
        DiskMapBakeStats {
            completed_bakes: st.completed_bakes,
            cancelled_bakes: st.cancelled_bakes,
            peak_scratch_bytes: st.peak_scratch_bytes,
            retained_treemap_bytes: self.treemap.retained_buffer_bytes(),
            baked_texture_bytes: self.baked_texture_bytes,
            failed_upload_attempts: self.failed_upload_attempts,
        }
    }

    /// Current zoomed folder path (or empty string if no tree is attached).
    #[must_use]
    pub fn zoom_root_path(&self) -> String {
        let Some(tree) = self.tree.as_ref() else {
            return String::new();
        };
        if (self.zoom_root_idx as usize) < tree.nodes.len() {
            tree.full_path_of(self.zoom_root_idx)
        } else {
            String::new()
        }
    }

    /// Computes budgeted treemap raster dimensions honoring both `K_TREEMAP_MAX_DIMENSION`
    /// and the combined `K_TREEMAP_MAX_PIXELS` area budget as well as upload backoff scale.
    fn compute_budgeted_dimensions(&self, dpi_scale: f32) -> Option<(u32, u32)> {
        let tm_w = (self.treemap_rect.right - self.treemap_rect.left).max(0.0);
        let tm_h = (self.treemap_rect.bottom - self.treemap_rect.top).max(0.0);
        if tm_w < 2.0 || tm_h < 2.0 {
            return None;
        }
        let eff_scale = dpi_scale.max(0.5) * self.upload_backoff_scale.clamp(0.125, 1.0);
        let raw_w = ((tm_w * eff_scale + 0.5) as u32).max(2);
        let raw_h = ((tm_h * eff_scale + 0.5) as u32).max(2);
        let (bw, bh) = clamp_treemap_dimensions_to_budget(
            raw_w,
            raw_h,
            K_TREEMAP_MAX_PIXELS,
            K_TREEMAP_MAX_DIMENSION,
        );
        if bw < 2 || bh < 2 {
            None
        } else {
            Some((bw, bh))
        }
    }

    fn cancel_pending_bakes(&mut self) {
        self.in_flight_bake_key = None;
        let (lock, _) = &*self.bake_sync;
        let dropped_req;
        let dropped_frame;
        {
            let mut st = lock.lock();
            if let Some(cancel) = st.active_cancel.as_ref() {
                cancel.store(true, Ordering::Release);
            }
            dropped_req = st.pending_request.take();
            dropped_frame = st.ready_frame.take();
        }
        drop(dropped_req);
        drop(dropped_frame);
    }

    fn ensure_bake_worker(&mut self) {
        if self.bake_worker.is_some() {
            return;
        }
        let sync = Arc::clone(&self.bake_sync);
        let hwnd_raw = Arc::clone(&self.owner_hwnd_raw);
        self.bake_worker = Some(thread::spawn(move || {
            let (lock, cv) = &*sync;
            loop {
                let req = {
                    let mut st = lock.lock();
                    while st.pending_request.is_none() && !st.stop {
                        cv.wait(&mut st);
                    }
                    if st.stop {
                        return;
                    }
                    let Some(r) = st.pending_request.take() else {
                        continue;
                    };
                    st.active_cancel = Some(Arc::clone(&r.cancel));
                    r
                };

                let cancel = Arc::clone(&req.cancel);
                let mut treemap = CushionTreemap::new();
                let mut bgra = Vec::new();
                let layout_ok = !cancel.load(Ordering::Relaxed)
                    && treemap.build_layout_cancellable(&req.tree, &req.options, || {
                        cancel.load(Ordering::Relaxed)
                    });
                let rendered = if layout_ok {
                    ff_ui_win32::treemap_simd::render_treemap_into_bgra_bytes_cancellable(
                        &treemap,
                        &req.tree,
                        &req.options,
                        &mut bgra,
                        &cancel,
                    )
                } else {
                    None
                };

                // Drop `Arc<StorageTree>` IMMEDIATELY after CPU rasterization finishes so
                // completed frames never retain abandoned tree generations (U6).
                let req_key = req.key;
                drop(req);

                let (notify_cb, should_notify) = {
                    let mut st = lock.lock();
                    st.active_cancel = None;
                    if let Some((bw, bh)) = rendered
                        && !cancel.load(Ordering::Acquire)
                        && !st.stop
                        && st.pending_request.is_none()
                    {
                        st.completed_bakes = st.completed_bakes.saturating_add(1);
                        st.peak_scratch_bytes = st.peak_scratch_bytes.max(bgra.capacity());
                        st.ready_frame = Some(BakedTreemapFrame {
                            key: req_key,
                            treemap,
                            bgra,
                            width: bw,
                            height: bh,
                        });
                        (st.callbacks.clone(), true)
                    } else {
                        st.cancelled_bakes = st.cancelled_bakes.saturating_add(1);
                        drop(treemap);
                        drop(bgra);
                        (None, false)
                    }
                };

                if should_notify {
                    if let Some(cb) = notify_cb {
                        (cb.on_request_repaint)();
                    }
                    let raw = hwnd_raw.load(Ordering::Acquire);
                    if raw != 0 {
                        let hwnd = HWND(raw as *mut c_void);
                        // SAFETY: `InvalidateRect` posts a real `WM_PAINT` wake to `owner_hwnd`
                        // even when `on_request_repaint` only queues a shell action.
                        unsafe {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
            }
        }));
    }

    fn desired_bake_key(&self, px_w: u32, px_h: u32, dark_theme: bool) -> TreemapBakeKey {
        TreemapBakeKey {
            scope_generation: self.scope_generation,
            tree_generation: self.tree_generation,
            device_generation: self.device_generation,
            zoom_root_idx: self.zoom_root_idx,
            pixel_width: px_w,
            pixel_height: px_h,
            use_allocated: self.use_allocated,
            color_by_extension: self.color_by_extension,
            colorblind_safe: self.colorblind_safe,
            highlight_ext_id: self.highlight_ext_id,
            dark_theme,
        }
    }

    /// Commits any ready off-thread CPU bake whose key matches the current revision and
    /// schedules a latest-only background bake when needed without blocking paint (U6).
    ///
    /// Returns `true` if a new bitmap + hit geometry pair was installed on this call.
    pub fn rebake_if_needed(
        &mut self,
        renderer: &D2DRenderer,
        dpi_scale: f32,
        dark_theme: bool,
    ) -> bool {
        self.rebake_with_uploader(dpi_scale, dark_theme, |w, h, bgra| {
            renderer.create_bitmap_from_bgra(w, h, bgra)
        })
    }

    fn rebake_with_uploader<F>(&mut self, dpi_scale: f32, dark_theme: bool, mut upload: F) -> bool
    where
        F: FnMut(u32, u32, &[u8]) -> Option<ID2D1Bitmap1>,
    {
        self.last_dpi_scale = dpi_scale.max(0.5);
        self.last_dark_theme = dark_theme;

        let _ = self.adopt_ready_classification();
        if self.is_classification_pending() {
            return false;
        }
        let Some(tree) = self.tree.as_ref().cloned() else {
            return false;
        };
        if tree.nodes.is_empty() {
            return false;
        }
        let Some((px_w, px_h)) = self.compute_budgeted_dimensions(self.last_dpi_scale) else {
            return false;
        };

        let mut desired = self.desired_bake_key(px_w, px_h, dark_theme);
        let mut installed_new = false;

        // 1. Poll any completed off-thread CPU bake and commit geometry + GPU pixels atomically.
        let ready = {
            let (lock, _) = &*self.bake_sync;
            lock.lock().ready_frame.take()
        };
        if let Some(frame) = ready {
            if self.in_flight_bake_key == Some(frame.key) {
                self.in_flight_bake_key = None;
            }
            if frame.key.matches_revision_ignoring_size(&desired) {
                if let Some(bmp) = upload(frame.width, frame.height, &frame.bgra) {
                    self.treemap = frame.treemap;
                    self.treemap_bitmap = Some(bmp);
                    self.baked_texture_bytes = (frame.width as usize) * (frame.height as usize) * 4;
                    self.baked_key = frame.key;
                    self.failed_upload_key = None;
                    self.failed_upload_attempts = 0;
                    self.refresh_selected_tile_rect();
                    installed_new = true;
                } else {
                    // Device upload/allocation failed: keep any existing valid image + hit
                    // geometry intact, back off resolution, and bound retries so repainting
                    // never triggers an infinite loop of failed full bakes (U6).
                    self.failed_upload_attempts = self.failed_upload_attempts.saturating_add(1);
                    self.failed_upload_key = Some(frame.key);
                    if self.failed_upload_attempts < 3 && self.upload_backoff_scale > 0.125 {
                        self.upload_backoff_scale = (self.upload_backoff_scale * 0.5).max(0.125);
                        if let Some((dw, dh)) =
                            self.compute_budgeted_dimensions(self.last_dpi_scale)
                        {
                            desired = self.desired_bake_key(dw, dh, dark_theme);
                        }
                    }
                }
            }
            // `frame.bgra` (and any stale `frame.treemap`) drops immediately here.
        }

        if self.treemap_bitmap.is_some() && desired == self.baked_key {
            return installed_new;
        }
        if self.in_flight_bake_key == Some(desired) {
            return installed_new;
        }
        if self.failed_upload_key == Some(desired) || self.failed_upload_attempts >= 3 {
            return installed_new;
        }

        // 2. 100 ms resize debounce when ONLY dimensions changed while an existing bitmap is valid.
        if self.treemap_bitmap.is_some()
            && desired.matches_revision_ignoring_size(&self.baked_key)
            && (desired.pixel_width != self.baked_key.pixel_width
                || desired.pixel_height != self.baked_key.pixel_height)
        {
            if self.pending_resize_dim != Some((desired.pixel_width, desired.pixel_height)) {
                self.pending_resize_dim = Some((desired.pixel_width, desired.pixel_height));
                self.last_resize_at = Some(Instant::now());
                self.arm_resize_debounce_wake();
                return installed_new;
            }
            if let Some(t) = self.last_resize_at
                && t.elapsed().as_millis() < K_RESIZE_DEBOUNCE_MS
            {
                self.arm_resize_debounce_wake();
                return installed_new;
            }
        }

        // 3. Submit latest-only cancellable off-thread CPU bake (cancelling any obsolete work).
        self.pending_resize_dim = None;
        self.clear_resize_debounce_wake();
        self.ensure_bake_worker();
        let opts = TreemapLayoutOptions {
            width: desired.pixel_width as f32,
            height: desired.pixel_height as f32,
            root_node_idx: self.zoom_root_idx,
            use_allocated_bytes: self.use_allocated,
            dark_theme,
            colorblind_safe: self.colorblind_safe,
            color_by_extension: self.color_by_extension,
            highlight_ext_id: self.highlight_ext_id,
            selected_node_idx: self.selected_node_idx,
            ..Default::default()
        };
        let req = TreemapBakeRequest {
            key: desired,
            tree,
            options: opts,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        self.in_flight_bake_key = Some(desired);
        let (lock, cv) = &*self.bake_sync;
        let dropped_prev;
        {
            let mut st = lock.lock();
            if let Some(cancel) = st.active_cancel.as_ref() {
                cancel.store(true, Ordering::Release);
            }
            dropped_prev = st.pending_request.replace(req);
            st.callbacks = self.callbacks.clone();
            cv.notify_one();
        }
        drop(dropped_prev);
        installed_new
    }

    /// Renders the synchronized Disk Map view into `renderer`'s active D2D frame.
    pub fn render(&mut self, renderer: &mut D2DRenderer, theme: &UiTheme, dark_theme: bool) {
        let dpi = renderer.dpi_scale();
        let _ = self.rebake_if_needed(renderer, dpi, dark_theme);
        if self.tree_rows_dirty {
            self.rebuild_visible_tree_rows();
        }
        if self.ext_rows_dirty {
            self.rebuild_extension_list();
        }
        self.ensure_dashed_stroke(renderer.d2d_factory());

        let Some(ctx) = renderer.device_context().cloned() else {
            return;
        };
        self.render_header(&ctx, renderer, theme);
        self.render_breadcrumb_bar(&ctx, renderer, theme);
        self.render_folder_tree(&ctx, renderer, theme);
        if self.legend_pane_rect.width() > 0.0 && self.legend_pane_rect.height() > 0.0 {
            self.render_extension_legend(&ctx, renderer, theme, dark_theme);
        }
        self.render_splitter(&ctx, renderer, theme);
        self.render_treemap_pane(&ctx, renderer, theme, dark_theme);
    }

    fn ensure_dashed_stroke(&mut self, factory: Option<&ID2D1Factory1>) {
        if self.dashed_stroke.is_some() {
            return;
        }
        let Some(f) = factory else {
            return;
        };
        let props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_FLAT,
            endCap: D2D1_CAP_STYLE_FLAT,
            dashCap: D2D1_CAP_STYLE_FLAT,
            dashStyle: D2D1_DASH_STYLE_DASH,
            miterLimit: 1.0,
            ..Default::default()
        };
        if let Ok(base_factory) = f.cast::<ID2D1Factory>() {
            // SAFETY: Creating device-independent dashed stroke style on `ID2D1Factory`.
            self.dashed_stroke = unsafe { base_factory.CreateStrokeStyle(&props, None).ok() };
        }
    }

    fn arm_resize_debounce_wake(&mut self) {
        if self.debounce_worker.is_none() {
            let sync = Arc::clone(&self.debounce_sync);
            let hwnd_raw = Arc::clone(&self.owner_hwnd_raw);
            self.debounce_worker = Some(thread::spawn(move || {
                let (lock, cv) = &*sync;
                loop {
                    let mut st = lock.lock();
                    if st.stop {
                        break;
                    }
                    let Some(deadline) = st.deadline else {
                        cv.wait(&mut st);
                        continue;
                    };
                    let now = Instant::now();
                    if now < deadline {
                        let _ = cv.wait_until(&mut st, deadline);
                        continue;
                    }
                    st.deadline = None;
                    let cb = st.callbacks.clone();
                    drop(st);
                    if let Some(cb) = cb {
                        (cb.on_request_repaint)();
                    }
                    let raw = hwnd_raw.load(Ordering::Acquire);
                    if raw != 0 {
                        let hwnd = HWND(raw as *mut c_void);
                        // SAFETY: `InvalidateRect` posts a real `WM_PAINT` wake to `owner_hwnd`
                        // even when `on_request_repaint` only queues a shell action.
                        unsafe {
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                    }
                }
            }));
        }
        let (lock, cv) = &*self.debounce_sync;
        let mut st = lock.lock();
        st.deadline = Some(Instant::now() + Duration::from_millis(105));
        st.callbacks = self.callbacks.clone();
        cv.notify_one();
    }

    fn clear_resize_debounce_wake(&self) {
        let (lock, _) = &*self.debounce_sync;
        lock.lock().deadline = None;
    }

    fn notify_repaint(&self) {
        if let Some(cb) = self.callbacks.as_ref() {
            (cb.on_request_repaint)();
        }
    }

    fn update_sub_rects(&mut self) {
        let b = self.bounds;
        let w = (b.right - b.left).max(0.0);
        let h = (b.bottom - b.top).max(0.0);

        self.header_rect = RectF::new(
            b.left,
            b.top,
            b.right,
            (b.top + K_HEADER_HEIGHT).min(b.bottom),
        );
        self.breadcrumb_rect = RectF::new(
            b.left,
            self.header_rect.bottom,
            b.right,
            (self.header_rect.bottom + K_BREADCRUMB_HEIGHT).min(b.bottom),
        );

        let body_top = self.breadcrumb_rect.bottom;
        let body_h = (b.bottom - body_top).max(0.0);
        let split_y = body_top + ((body_h - K_SPLITTER_HEIGHT).max(0.0) * self.split_ratio);

        self.top_pane_rect = RectF::new(b.left, body_top, b.right, split_y);
        self.splitter_rect = RectF::new(
            b.left,
            split_y,
            b.right,
            (split_y + K_SPLITTER_HEIGHT).min(b.bottom),
        );
        self.treemap_rect = RectF::new(b.left, self.splitter_rect.bottom, b.right, b.bottom);

        let show_legend_now = self.show_legend && w >= 540.0;
        if show_legend_now {
            let legend_left = (b.right - K_LEGEND_WIDTH).max(b.left + 120.0);
            self.tree_pane_rect = RectF::new(
                self.top_pane_rect.left,
                self.top_pane_rect.top,
                legend_left,
                self.top_pane_rect.bottom,
            );
            self.legend_pane_rect = RectF::new(
                legend_left,
                self.top_pane_rect.top,
                self.top_pane_rect.right,
                self.top_pane_rect.bottom,
            );
            self.legend_header_rect = RectF::new(
                legend_left,
                self.top_pane_rect.top,
                self.top_pane_rect.right,
                (self.top_pane_rect.top + K_TREE_HEADER_HEIGHT).min(self.top_pane_rect.bottom),
            );
            self.legend_viewport_rect = RectF::new(
                legend_left,
                self.legend_header_rect.bottom,
                self.top_pane_rect.right,
                self.top_pane_rect.bottom,
            );
        } else {
            self.tree_pane_rect = self.top_pane_rect;
            self.legend_pane_rect = RectF::default();
            self.legend_header_rect = RectF::default();
            self.legend_viewport_rect = RectF::default();
        }

        self.tree_header_rect = RectF::new(
            self.tree_pane_rect.left,
            self.tree_pane_rect.top,
            self.tree_pane_rect.right,
            (self.tree_pane_rect.top + K_TREE_HEADER_HEIGHT).min(self.tree_pane_rect.bottom),
        );
        self.tree_viewport_rect = RectF::new(
            self.tree_pane_rect.left,
            self.tree_header_rect.bottom,
            self.tree_pane_rect.right,
            self.tree_pane_rect.bottom,
        );

        let total_tree_h = self.visible_rows.len() as f32 * K_TREE_ROW_HEIGHT;
        self.tree_scrollbar
            .set_metrics(self.tree_viewport_rect, total_tree_h);

        let total_ext_h = self.sorted_extensions.len() as f32 * 26.0;
        self.ext_scrollbar
            .set_metrics(self.legend_viewport_rect, total_ext_h);

        self.rebuild_header_layout();
        self.rebuild_breadcrumb_layout();
        let _ = h;
    }

    fn rebuild_header_layout(&mut self) {
        self.header_buttons.clear();
        let r = self.header_rect;
        if r.width() <= 0.0 || r.height() <= 0.0 {
            return;
        }
        let y0 = r.top + 8.0;
        let y1 = r.bottom - 8.0;
        let mut x = r.left + 12.0;
        let mut buttons = Vec::new();

        let mut push_btn = |id: HeaderBtnId, w: f32, enabled: bool, active: bool, x: &mut f32| {
            let rect = RectF::new(*x, y0, *x + w, y1);
            buttons.push(HeaderButton {
                id,
                rect,
                enabled,
                active,
            });
            *x += w + 6.0;
        };

        push_btn(HeaderBtnId::DrivePicker, 170.0, true, false, &mut x);
        push_btn(
            HeaderBtnId::ScanOrCancel,
            88.0,
            !self.scope_path.is_empty() || self.scanning,
            self.scanning,
            &mut x,
        );
        x += 6.0;
        push_btn(
            HeaderBtnId::MetricLogical,
            64.0,
            true,
            !self.use_allocated,
            &mut x,
        );
        push_btn(
            HeaderBtnId::MetricAllocated,
            74.0,
            true,
            self.use_allocated,
            &mut x,
        );
        x += 6.0;
        push_btn(
            HeaderBtnId::ColorCategory,
            96.0,
            true,
            !self.color_by_extension,
            &mut x,
        );
        push_btn(
            HeaderBtnId::ColorExtension,
            98.0,
            true,
            self.color_by_extension,
            &mut x,
        );
        x += 6.0;
        push_btn(
            HeaderBtnId::ToggleLegend,
            72.0,
            true,
            self.show_legend,
            &mut x,
        );
        push_btn(
            HeaderBtnId::ZoomIn,
            32.0,
            self.selected_node_idx != u32::MAX,
            false,
            &mut x,
        );
        push_btn(
            HeaderBtnId::ZoomOut,
            32.0,
            !self.zoom_stack.is_empty(),
            false,
            &mut x,
        );
        push_btn(
            HeaderBtnId::ZoomReset,
            52.0,
            self.zoom_root_idx != 0,
            false,
            &mut x,
        );
        if self.highlight_ext_id != 0 {
            push_btn(HeaderBtnId::ClearExtFilter, 92.0, true, true, &mut x);
        }
        fit_header_buttons(&mut buttons, r.left + 12.0, r.right - 8.0);
        self.header_buttons = buttons;
    }

    fn rebuild_breadcrumb_layout(&mut self) {
        self.breadcrumbs.clear();
        let Some(tree) = self.tree.as_ref() else {
            return;
        };
        if tree.nodes.is_empty() {
            return;
        }

        let mut chain = Vec::new();
        let mut cur = self.zoom_root_idx;
        let mut guard = 0usize;
        while (cur as usize) < tree.nodes.len() && guard < 256 {
            chain.push(cur);
            let p = tree.nodes[cur as usize].parent_idx;
            if p == u32::MAX {
                break;
            }
            cur = p;
            guard += 1;
        }
        chain.reverse();

        let mut x = self.breadcrumb_rect.left + 12.0;
        let y0 = self.breadcrumb_rect.top + 3.0;
        let y1 = self.breadcrumb_rect.bottom - 3.0;
        for idx in chain {
            let label = tree.name_of(idx).to_owned();
            let w = (label.len() as f32 * 7.2 + 16.0).clamp(36.0, 200.0);
            let rect = RectF::new(x, y0, (x + w).min(self.breadcrumb_rect.right - 12.0), y1);
            self.breadcrumbs.push(BreadcrumbSegment {
                node_idx: idx,
                label,
                rect,
            });
            x += w + 14.0;
        }
    }

    fn rebuild_visible_tree_rows(&mut self) {
        self.tree_rows_dirty = false;
        self.visible_rows.clear();
        let Some(tree) = self
            .tree
            .as_ref()
            .filter(|tree| (self.zoom_root_idx as usize) < tree.nodes.len())
        else {
            self.tree_scrollbar
                .set_metrics(self.tree_viewport_rect, 0.0);
            return;
        };
        let tree_arc = Arc::clone(tree);
        let root_idx = self.zoom_root_idx;
        let root_metric = tree_arc.metric_bytes(root_idx, self.use_allocated);
        self.append_tree_subtree(&tree_arc, root_idx, 0, root_metric);
        let total_h = self.visible_rows.len() as f32 * K_TREE_ROW_HEIGHT;
        self.tree_scrollbar
            .set_metrics(self.tree_viewport_rect, total_h);
    }

    fn append_tree_subtree(
        &mut self,
        tree: &StorageTree,
        node_idx: u32,
        depth: u16,
        parent_metric_bytes: u64,
    ) {
        if self.visible_rows.len() >= K_MAX_VISIBLE_TREE_ROWS
            || (node_idx as usize) >= tree.nodes.len()
        {
            return;
        }
        let node = &tree.nodes[node_idx as usize];
        let is_dir = node.is_dir();
        let has_children = is_dir && node.child_count > 0;
        let is_expanded = is_dir && self.expanded_nodes.contains(&node_idx);
        let my_bytes = tree.metric_bytes(node_idx, self.use_allocated);
        let pct = compute_storage_percentage(my_bytes, parent_metric_bytes, true).sort_key as f32;

        self.visible_rows.push(VisibleTreeRow {
            node_idx,
            depth,
            percent_of_parent: pct,
            is_dir,
            has_children,
            is_expanded,
        });

        if is_expanded && node.child_count > 0 {
            let start = node.first_child_idx as usize;
            let end = start
                .saturating_add(node.child_count as usize)
                .min(tree.nodes.len());
            let sort_col = self.sort_col;
            let sort_asc = self.sort_asc;
            let use_alloc = self.use_allocated;

            // Fast path: StorageTree::finalize_rollups already sorts children descending by metric bytes.
            let default_size_desc = !sort_asc
                && matches!(
                    sort_col,
                    TreeSortColumn::Size | TreeSortColumn::PercentOfParent
                );
            // Each column sorts by the bytes it shows: "Size" is always the logical size, "On
            // disk" always the allocated one, and the percentage follows the chosen metric.
            let metric = |idx: u32| match sort_col {
                TreeSortColumn::OnDisk => tree.metric_bytes(idx, true),
                TreeSortColumn::PercentOfParent => tree.metric_bytes(idx, use_alloc),
                _ => tree.metric_bytes(idx, false),
            };
            let already_ordered = default_size_desc
                && (start as u32 + 1..end as u32).all(|c| metric(c - 1) >= metric(c));

            if already_ordered {
                for c_idx in start as u32..end as u32 {
                    if self.visible_rows.len() >= K_MAX_VISIBLE_TREE_ROWS {
                        break;
                    }
                    self.append_tree_subtree(tree, c_idx, depth + 1, my_bytes);
                }
            } else {
                let mut children: Vec<u32> = (start as u32..end as u32).collect();
                children.sort_by(|&a, &b| {
                    let na = &tree.nodes[a as usize];
                    let nb = &tree.nodes[b as usize];
                    let ord = match sort_col {
                        TreeSortColumn::Name => compare_tree_names_ci(tree, a, b),
                        TreeSortColumn::PercentOfParent
                        | TreeSortColumn::Size
                        | TreeSortColumn::OnDisk => metric(a).cmp(&metric(b)),
                        TreeSortColumn::Items => (na.file_count + na.folder_count)
                            .cmp(&(nb.file_count + nb.folder_count)),
                        TreeSortColumn::Files => na.file_count.cmp(&nb.file_count),
                        TreeSortColumn::Folders => na.folder_count.cmp(&nb.folder_count),
                    };
                    if sort_asc { ord } else { ord.reverse() }
                });
                for c_idx in children {
                    if self.visible_rows.len() >= K_MAX_VISIBLE_TREE_ROWS {
                        break;
                    }
                    self.append_tree_subtree(tree, c_idx, depth + 1, my_bytes);
                }
            }
        }
    }

    fn rebuild_extension_list(&mut self) {
        self.ext_rows_dirty = false;
        self.sorted_extensions.clear();
        let Some(tree) = self
            .tree
            .as_ref()
            .filter(|_| !self.is_classification_pending())
        else {
            self.ext_scrollbar
                .set_metrics(self.legend_viewport_rect, 0.0);
            return;
        };
        self.sorted_extensions = (*tree.extension_breakdown).clone();
        if self.use_allocated {
            self.sorted_extensions
                .sort_by_key(|e| std::cmp::Reverse(e.effective_allocated_bytes()));
        }
        let total_h = self.sorted_extensions.len() as f32 * 26.0;
        self.ext_scrollbar
            .set_metrics(self.legend_viewport_rect, total_h);
    }

    fn compute_tree_columns(&self) -> TreeColLayout {
        let r = self.tree_header_rect;
        let w = (r.right - r.left).max(0.0);
        let show_on_disk = w >= 420.0;
        let show_items = w >= 560.0;
        let show_files = w >= 660.0;
        let show_folders = w >= 760.0;

        let mut right = r.right - 14.0;
        let mut take_col = |col_w: f32, active: bool| -> RectF {
            if !active {
                return RectF::default();
            }
            let rect = RectF::new((right - col_w).max(r.left), r.top, right, r.bottom);
            right -= col_w;
            rect
        };

        let _folders = take_col(72.0, show_folders);
        let _files = take_col(72.0, show_files);
        let _items = take_col(76.0, show_items);
        let on_disk = take_col(90.0, show_on_disk);
        let size = take_col(90.0, true);
        let percent = take_col(84.0, true);
        let name = RectF::new(r.left, r.top, right.max(r.left), r.bottom);

        TreeColLayout {
            show_on_disk,
            name,
            percent,
            size,
            on_disk,
        }
    }

    /// Returns `true` only when `self.treemap` geometry corresponds to the current
    /// scope, tree revision, and zoom root so hit testing and overlays can never index
    /// into a newer/reordered `StorageTree` using stale `node_idx` values (U7).
    #[inline]
    fn treemap_geometry_matches_current_tree(&self) -> bool {
        self.baked_key.tree_generation != 0
            && self.baked_key.scope_generation == self.scope_generation
            && self.baked_key.tree_generation == self.tree_generation
            && self.baked_key.zoom_root_idx == self.zoom_root_idx
    }

    /// The folder tree row drawn at this point. The rows of a replaced tree hold node indices of
    /// the old one, so until they are rebuilt for the next frame nothing is hit.
    fn tree_row_at(&self, x_dip: f32, y_dip: f32) -> Option<usize> {
        if self.tree_rows_dirty || !self.tree_viewport_rect.contains(x_dip, y_dip) {
            return None;
        }
        let rel_y = y_dip - self.tree_viewport_rect.top + self.tree_scrollbar.scroll_y;
        let idx = (rel_y / K_TREE_ROW_HEIGHT).floor().max(0.0) as usize;
        (idx < self.visible_rows.len()).then_some(idx)
    }

    /// The legend row drawn at this point, with the same rule as [`Self::tree_row_at`].
    fn ext_row_at(&self, x_dip: f32, y_dip: f32) -> Option<usize> {
        if self.ext_rows_dirty || !self.legend_viewport_rect.contains(x_dip, y_dip) {
            return None;
        }
        let rel_y = y_dip - self.legend_viewport_rect.top + self.ext_scrollbar.scroll_y;
        let idx = (rel_y / 26.0).floor().max(0.0) as usize;
        (idx < self.sorted_extensions.len()).then_some(idx)
    }

    #[inline]
    fn hit_test_treemap_dip(&self, x_dip: f32, y_dip: f32) -> Option<TreemapHitResult> {
        if !self.treemap_geometry_matches_current_tree() {
            return None;
        }
        let (tx, ty) = self.map_dip_to_treemap_coords(x_dip, y_dip)?;
        Some(self.treemap.hit_test(tx, ty))
    }

    fn refresh_selected_tile_rect(&mut self) {
        if self.selected_node_idx == u32::MAX || !self.treemap_geometry_matches_current_tree() {
            self.selected_tile_rect = None;
            return;
        }
        self.selected_tile_rect = self
            .treemap
            .leaf_tiles()
            .iter()
            .find(|t| t.node_idx == self.selected_node_idx)
            .map(|t| t.rect)
            .or_else(|| {
                self.treemap
                    .folder_regions()
                    .iter()
                    .find(|f| f.node_idx == self.selected_node_idx)
                    .map(|f| f.rect)
            });
    }

    #[cfg(test)]
    pub(crate) fn select_path_for_test(&mut self, path: &str) {
        let tree = self.tree.clone().expect("tree");
        let node_idx = find_node_by_path(&tree, path, None).expect("path in tree");
        self.select_node(node_idx, false, false);
    }

    #[cfg(test)]
    pub(crate) fn zoom_to_path_for_test(&mut self, path: &str) {
        let tree = self.tree.clone().expect("tree");
        let node_idx = find_node_by_path(&tree, path, None).expect("path in tree");
        assert!(self.zoom_to_node(node_idx));
    }

    fn select_node(&mut self, node_idx: u32, expand_and_scroll: bool, notify: bool) {
        self.selected_node_idx = node_idx;
        self.refresh_selected_tile_rect();
        if expand_and_scroll && node_idx != u32::MAX {
            self.expand_ancestors_and_scroll_to(node_idx);
        }
        self.rebuild_header_layout();
        if notify {
            self.notify_selection();
        }
        self.notify_repaint();
    }

    /// Also after zooming: which commands the selected item allows depends on the folder shown.
    fn notify_selection(&self) {
        if let Some(cb) = self.callbacks.as_ref() {
            let item = self.build_file_item(self.selected_node_idx);
            (cb.on_selection_changed)(item.as_ref());
        }
    }

    /// Selects the item of a treemap tile. An "Other small items" tile stands for many items and
    /// carries the index of their folder, so it only brings that folder into view: selecting it
    /// would let a command act on the whole folder.
    fn select_tile(&mut self, hit: &TreemapHitResult) {
        if hit.is_aggregated {
            self.select_node(u32::MAX, false, true);
            self.expand_ancestors_and_scroll_to(hit.node_idx);
        } else {
            self.select_node(hit.node_idx, true, true);
        }
    }

    fn expand_ancestors_and_scroll_to(&mut self, node_idx: u32) {
        let Some(tree) = self.tree.as_ref() else {
            return;
        };
        let mut cur = node_idx;
        let mut guard = 0usize;
        while (cur as usize) < tree.nodes.len() && guard < 256 {
            let parent = tree.nodes[cur as usize].parent_idx;
            if parent == u32::MAX {
                break;
            }
            self.expanded_nodes.insert(parent);
            if parent == self.zoom_root_idx {
                break;
            }
            cur = parent;
            guard += 1;
        }
        self.rebuild_visible_tree_rows();
        if let Some(row_idx) = self
            .visible_rows
            .iter()
            .position(|r| r.node_idx == node_idx)
        {
            let top = row_idx as f32 * K_TREE_ROW_HEIGHT;
            self.tree_scrollbar
                .ensure_visible(top, top + K_TREE_ROW_HEIGHT, 12.0);
        }
    }

    fn build_file_item(&self, node_idx: u32) -> Option<BridgeFileItem> {
        let tree = self.tree.as_ref()?;
        let node = tree.nodes.get(node_idx as usize)?;
        let name = tree.name_of(node_idx).to_owned();
        let full_path = tree.full_path_of(node_idx);
        let parent_path = if node.parent_idx != u32::MAX {
            tree.full_path_of(node.parent_idx)
        } else {
            String::new()
        };
        let extension = if node.ext_id != 0 {
            tree.extension_of(node.ext_id).to_owned()
        } else {
            String::new()
        };
        Some(BridgeFileItem {
            name,
            full_path,
            parent_path,
            extension,
            type_label: if node.is_dir() {
                "File folder".to_owned()
            } else {
                "File".to_owned()
            },
            size_bytes: node.logical_bytes,
            allocated_size_bytes: node.allocated_bytes,
            allocated_size_known: node.is_allocated_known(),
            modified_time: node.modified_time,
            created_time: 0,
            attributes: 0,
            is_directory: node.is_dir(),
            is_cloud_placeholder: node.is_cloud_placeholder(),
            is_hidden: false,
            persistent_indexed: false,
            volume_row_id: 0,
            frn: 0,
            parent_frn: 0,
        })
    }

    fn zoom_to_node(&mut self, node_idx: u32) -> bool {
        let Some(tree) = self.tree.as_ref() else {
            return false;
        };
        let Some(node) = tree.nodes.get(node_idx as usize) else {
            return false;
        };
        if !node.is_dir() || node_idx == self.zoom_root_idx {
            return false;
        }
        self.zoom_stack.push(self.zoom_root_idx);
        self.zoom_root_idx = node_idx;
        self.cancel_pending_bakes();
        self.expanded_nodes.insert(node_idx);
        self.tree_rows_dirty = true;
        self.hovered_hit = TreemapHitResult::default();
        self.selected_tile_rect = None;
        self.rebuild_breadcrumb_layout();
        self.rebuild_header_layout();
        self.notify_selection();
        self.notify_repaint();
        true
    }

    fn map_treemap_rect_to_dip(&self, raw: RectF) -> RectF {
        let tm_w = self.treemap.width();
        let tm_h = self.treemap.height();
        let dst_w = self.treemap_rect.width();
        let dst_h = self.treemap_rect.height();
        if tm_w > 0.0 && tm_h > 0.0 && dst_w > 0.0 && dst_h > 0.0 {
            let sx = dst_w / tm_w;
            let sy = dst_h / tm_h;
            return RectF::new(
                self.treemap_rect.left + raw.left * sx,
                self.treemap_rect.top + raw.top * sy,
                self.treemap_rect.left + raw.right * sx,
                self.treemap_rect.top + raw.bottom * sy,
            );
        }
        let scale = if self.last_dpi_scale > 0.0 {
            self.last_dpi_scale
        } else {
            1.0
        };
        RectF::new(
            self.treemap_rect.left + raw.left / scale,
            self.treemap_rect.top + raw.top / scale,
            self.treemap_rect.left + raw.right / scale,
            self.treemap_rect.top + raw.bottom / scale,
        )
    }

    fn map_dip_to_treemap_coords(&self, x_dip: f32, y_dip: f32) -> Option<(f32, f32)> {
        if !self.treemap_rect.contains(x_dip, y_dip) {
            return None;
        }
        let tm_w = self.treemap.width();
        let tm_h = self.treemap.height();
        let dst_w = self.treemap_rect.width();
        let dst_h = self.treemap_rect.height();
        if tm_w > 0.0 && tm_h > 0.0 && dst_w > 0.0 && dst_h > 0.0 {
            return Some((
                ((x_dip - self.treemap_rect.left) / dst_w) * tm_w,
                ((y_dip - self.treemap_rect.top) / dst_h) * tm_h,
            ));
        }
        let scale = if self.last_dpi_scale > 0.0 {
            self.last_dpi_scale
        } else {
            1.0
        };
        Some((
            (x_dip - self.treemap_rect.left) * scale,
            (y_dip - self.treemap_rect.top) * scale,
        ))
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
            // SAFETY: Converting client pixel coordinates to screen coordinates for `owner_hwnd`.
            unsafe {
                let _ = ClientToScreen(HWND(self.owner_hwnd.0 as *mut c_void), &raw mut pt);
            }
        }
        BridgePoint { x: pt.x, y: pt.y }
    }

    fn display_scope_label(&self) -> String {
        if self.scope_path.is_empty() {
            return "Select drive or folder".to_owned();
        }
        if let Some(drive) = find_drive_metadata_for_path(&self.cached_drives, &self.scope_path)
            && self.scope_path.len() <= 3
        {
            return drive.display_name();
        }
        compact_path_label(&self.scope_path, 22)
    }

    fn activate_header_button(&mut self, id: HeaderBtnId, btn_rect: RectF) {
        match id {
            HeaderBtnId::DrivePicker => {
                let pt = self.dip_point_to_screen(btn_rect.left, btn_rect.bottom);
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_pick_drive)(pt);
                }
            }
            HeaderBtnId::ScanOrCancel => {
                if let Some(cb) = self.callbacks.as_ref() {
                    if self.scanning {
                        (cb.on_cancel_scan)();
                    } else {
                        let scope = self.scope_path.clone();
                        (cb.on_request_scan)(&scope);
                    }
                }
            }
            HeaderBtnId::MetricLogical => {
                self.set_use_allocated(false);
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_metric_mode_changed)(false);
                }
            }
            HeaderBtnId::MetricAllocated => {
                self.set_use_allocated(true);
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_metric_mode_changed)(true);
                }
            }
            HeaderBtnId::ColorCategory => self.set_color_by_extension(false),
            HeaderBtnId::ColorExtension => self.set_color_by_extension(true),
            HeaderBtnId::ToggleLegend => self.set_show_legend(!self.show_legend),
            HeaderBtnId::ZoomIn => {
                let _ = self.zoom_in();
            }
            HeaderBtnId::ZoomOut => {
                let _ = self.zoom_out();
            }
            HeaderBtnId::ZoomReset => self.reset_zoom(),
            HeaderBtnId::ClearExtFilter => self.set_highlight_extension(0),
        }
    }

    fn render_header(&self, ctx: &ID2D1DeviceContext, renderer: &mut D2DRenderer, theme: &UiTheme) {
        let Some(text_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        if let Some(bg_brush) = renderer
            .solid_brush(to_d2d_color(theme.surface_subtle))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            // SAFETY: Filling Disk Map header strip.
            unsafe {
                ctx.FillRectangle(&to_d2d_rect(self.header_rect), &bg_brush);
            }
        }
        for btn in &self.header_buttons {
            let is_hov = self.hovered_header_btn == Some(btn.id);
            let fill = if btn.active {
                theme.selection_soft
            } else if is_hov {
                theme.hover_overlay
            } else {
                theme.surface_elevated
            };
            if let Some(fill_b) = renderer
                .solid_brush(to_d2d_color(fill))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(btn.rect), &fill_b, 4.0);
            }
            let stroke = if btn.active {
                theme.accent
            } else {
                theme.border
            };
            if let Some(st_b) = renderer
                .solid_brush(to_d2d_color(stroke))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_rounded_rect(ctx, to_d2d_rect(btn.rect), &st_b, 4.0, 1.0);
            }
            let label = match btn.id {
                HeaderBtnId::DrivePicker => self.display_scope_label(),
                HeaderBtnId::ScanOrCancel => {
                    if self.scanning { "Cancel" } else { "Scan" }.to_owned()
                }
                HeaderBtnId::MetricLogical => "Size".to_owned(),
                HeaderBtnId::MetricAllocated => "On Disk".to_owned(),
                HeaderBtnId::ColorCategory => "By Category".to_owned(),
                HeaderBtnId::ColorExtension => "By Extension".to_owned(),
                HeaderBtnId::ToggleLegend => "Legend".to_owned(),
                HeaderBtnId::ZoomIn => "+".to_owned(),
                HeaderBtnId::ZoomOut => "-".to_owned(),
                HeaderBtnId::ZoomReset => "Reset".to_owned(),
                HeaderBtnId::ClearExtFilter => "Clear filter".to_owned(),
            };
            let txt_col = if !btn.enabled {
                theme.text_tertiary
            } else if btn.active {
                theme.accent
            } else {
                theme.text
            };
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(txt_col))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_centered(ctx, &text_fmt, &label, to_d2d_rect(btn.rect), &tb);
            }
        }
    }

    fn render_breadcrumb_bar(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
    ) {
        let Some(text_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        if let Some(bg) = renderer
            .solid_brush(to_d2d_color(theme.surface))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            // SAFETY: Drawing breadcrumb bar background.
            unsafe {
                ctx.FillRectangle(&to_d2d_rect(self.breadcrumb_rect), &bg);
            }
        }
        for (idx, seg) in self.breadcrumbs.iter().enumerate() {
            if self.hovered_breadcrumb == Some(idx)
                && let Some(hb) = renderer
                    .solid_brush(to_d2d_color(theme.hover_overlay))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(seg.rect), &hb, 3.0);
            }
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_centered(ctx, &text_fmt, &seg.label, to_d2d_rect(seg.rect), &tb);
            }
        }
        let summary = self.coverage_summary();
        if !summary.is_empty() {
            let badge_w =
                (summary.len() as f32 * 6.5 + 16.0).min(self.breadcrumb_rect.width() * 0.55);
            let badge_rect = RectF::new(
                (self.breadcrumb_rect.right - badge_w - 8.0).max(self.breadcrumb_rect.left + 8.0),
                self.breadcrumb_rect.top + 2.0,
                self.breadcrumb_rect.right - 8.0,
                self.breadcrumb_rect.bottom - 2.0,
            );
            let badge_col = if self.tree.as_ref().is_some_and(|t| {
                t.has_incomplete_coverage() || !t.nodes[0].is_physical_total_exact()
            }) {
                theme.warning
            } else {
                theme.text_secondary
            };
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(badge_col))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_centered(ctx, &text_fmt, &summary, to_d2d_rect(badge_rect), &tb);
            }
        }
    }

    fn render_folder_tree(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
    ) {
        let Some(caption_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        let Some(body_fmt) = renderer.get_text_format(TextStyle::Body).cloned() else {
            return;
        };
        let cols = self.compute_tree_columns();
        if let Some(hdr_bg) = renderer
            .solid_brush(to_d2d_color(theme.surface_subtle))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            // SAFETY: Filling Folder Tree header background.
            unsafe {
                ctx.FillRectangle(&to_d2d_rect(self.tree_header_rect), &hdr_bg);
            }
        }
        if let Some(tb) = renderer
            .solid_brush(to_d2d_color(theme.text_secondary))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            let sort_arrow = if self.sort_asc {
                " \u{25B2}"
            } else {
                " \u{25BC}"
            };
            let hdr_label = |base: &str, col: TreeSortColumn| -> String {
                if self.sort_col == col {
                    format!("{base}{sort_arrow}")
                } else {
                    base.to_owned()
                }
            };
            draw_text_at(
                ctx,
                &caption_fmt,
                &hdr_label("Name", TreeSortColumn::Name),
                cols.name.left + 8.0,
                cols.name.top,
                cols.name.bottom,
                &tb,
            );
            draw_text_at(
                ctx,
                &caption_fmt,
                &hdr_label("% Parent", TreeSortColumn::PercentOfParent),
                cols.percent.left + 4.0,
                cols.percent.top,
                cols.percent.bottom,
                &tb,
            );
            draw_text_at(
                ctx,
                &caption_fmt,
                &hdr_label("Size", TreeSortColumn::Size),
                cols.size.left + 4.0,
                cols.size.top,
                cols.size.bottom,
                &tb,
            );
            if cols.show_on_disk {
                draw_text_at(
                    ctx,
                    &caption_fmt,
                    &hdr_label("On Disk", TreeSortColumn::OnDisk),
                    cols.on_disk.left + 4.0,
                    cols.on_disk.top,
                    cols.on_disk.bottom,
                    &tb,
                );
            }
        }

        let Some(tree) = self.tree.as_ref() else {
            return;
        };
        let vp = self.tree_viewport_rect;
        // SAFETY: Clipping virtualized tree rows to `tree_viewport_rect`.
        unsafe {
            ctx.PushAxisAlignedClip(
                &to_d2d_rect(vp),
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED,
            );
        }
        let shown = self
            .tree_scrollbar
            .shown_rows(K_TREE_ROW_HEIGHT, self.visible_rows.len());

        for (row_idx, row) in shown.clone().zip(&self.visible_rows[shown]) {
            let y0 = vp.top + (row_idx as f32 * K_TREE_ROW_HEIGHT) - self.tree_scrollbar.scroll_y;
            let y1 = y0 + K_TREE_ROW_HEIGHT;
            let row_rect = RectF::new(vp.left, y0, vp.right - 12.0, y1);
            let is_sel = row.node_idx == self.selected_node_idx;
            let is_hov = self.hovered_tree_row == Some(row_idx);

            if (is_sel || is_hov)
                && let Some(rb) = renderer
                    .solid_brush(to_d2d_color(if is_sel {
                        theme.selection_fill
                    } else {
                        theme.hover_overlay
                    }))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(ctx, to_d2d_rect(row_rect), &rb, 4.0);
            }

            let indent = row.depth as f32 * 14.0 + 10.0;
            let prefix = if row.has_children {
                if row.is_expanded {
                    "\u{25BE} "
                } else {
                    "\u{25B8} "
                }
            } else {
                "  "
            };
            let label = format!("{prefix}{}", tree.name_of(row.node_idx));
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(ctx, &body_fmt, &label, vp.left + indent, y0, y1, &tb);
                let pct_str = format!("{:.1}%", row.percent_of_parent * 100.0);
                draw_text_at(
                    ctx,
                    &caption_fmt,
                    &pct_str,
                    cols.percent.left + 4.0,
                    y0,
                    y1,
                    &tb,
                );
                let node = &tree.nodes[row.node_idx as usize];
                let sz_str = if node.is_partial() {
                    format!("{} (partial)", treemap_format_size(node.logical_bytes))
                } else {
                    treemap_format_size(node.logical_bytes)
                };
                draw_text_at(
                    ctx,
                    &caption_fmt,
                    &sz_str,
                    cols.size.left + 4.0,
                    y0,
                    y1,
                    &tb,
                );
                if cols.show_on_disk {
                    let disk_str = format_node_allocated_label(node);
                    draw_text_at(
                        ctx,
                        &caption_fmt,
                        &disk_str,
                        cols.on_disk.left + 4.0,
                        y0,
                        y1,
                        &tb,
                    );
                }
            }
        }
        // SAFETY: Matching `PushAxisAlignedClip` above.
        unsafe {
            ctx.PopAxisAlignedClip();
        }
        self.render_scrollbar(ctx, renderer, theme, &self.tree_scrollbar);
    }

    fn render_extension_legend(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        dark_theme: bool,
    ) {
        let Some(caption_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        if let Some(bg) = renderer
            .solid_brush(to_d2d_color(theme.surface_subtle))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            // SAFETY: Drawing legend header strip.
            unsafe {
                ctx.FillRectangle(&to_d2d_rect(self.legend_header_rect), &bg);
            }
        }
        if let Some(tb) = renderer
            .solid_brush(to_d2d_color(theme.text_secondary))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            draw_text_at(
                ctx,
                &caption_fmt,
                "File Types",
                self.legend_header_rect.left + 8.0,
                self.legend_header_rect.top,
                self.legend_header_rect.bottom,
                &tb,
            );
        }

        let Some(tree) = self.tree.as_ref() else {
            return;
        };
        let vp = self.legend_viewport_rect;
        // SAFETY: Clipping legend list to `legend_viewport_rect`.
        unsafe {
            ctx.PushAxisAlignedClip(
                &to_d2d_rect(vp),
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED,
            );
        }
        let shown = self
            .ext_scrollbar
            .shown_rows(26.0, self.sorted_extensions.len());

        for (row_idx, ext) in shown.clone().zip(&self.sorted_extensions[shown]) {
            let y0 = vp.top + (row_idx as f32 * 26.0) - self.ext_scrollbar.scroll_y;
            let y1 = y0 + 26.0;
            let active = self.highlight_ext_id == ext.ext_id;
            if (active || self.hovered_ext_row == Some(row_idx))
                && let Some(rb) = renderer
                    .solid_brush(to_d2d_color(if active {
                        theme.selection_fill
                    } else {
                        theme.hover_overlay
                    }))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(
                    ctx,
                    to_d2d_rect(RectF::new(
                        vp.left + 4.0,
                        y0 + 1.0,
                        vp.right - 14.0,
                        y1 - 1.0,
                    )),
                    &rb,
                    3.0,
                );
            }

            let swatch_col = CushionTreemap::extension_color(
                tree.extension_of(ext.ext_id),
                ext.category_index,
                dark_theme,
                self.colorblind_safe,
                self.color_by_extension,
            );
            if let Some(swb) = renderer
                .solid_brush(to_d2d_color(swatch_col))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                fill_rounded_rect(
                    ctx,
                    to_d2d_rect(RectF::new(
                        vp.left + 10.0,
                        y0 + 7.0,
                        vp.left + 22.0,
                        y1 - 7.0,
                    )),
                    &swb,
                    2.0,
                );
            }
            let size_label = if self.use_allocated {
                format_summary_allocated_label(
                    ext.allocated_bytes,
                    ext.estimated_allocated_bytes,
                    ext.allocation_coverage,
                    ext.identity_uncertain,
                    tree.is_partial,
                    ext.logical_bytes,
                )
            } else if tree.is_partial {
                format!("{} (partial)", treemap_format_size(ext.logical_bytes))
            } else {
                treemap_format_size(ext.logical_bytes)
            };
            let label = format!("{}  ({size_label})", tree.extension_of(ext.ext_id));
            if let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                draw_text_at(ctx, &caption_fmt, &label, vp.left + 28.0, y0, y1, &tb);
            }
        }
        // SAFETY: Matching `PushAxisAlignedClip`.
        unsafe {
            ctx.PopAxisAlignedClip();
        }
        self.render_scrollbar(ctx, renderer, theme, &self.ext_scrollbar);
    }

    fn render_splitter(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
    ) {
        let col = if self.splitter_hovered || self.splitter_dragging {
            theme.accent
        } else {
            theme.border
        };
        if let Some(b) = renderer
            .solid_brush(to_d2d_color(col))
            .and_then(|br| br.cast::<ID2D1Brush>().ok())
        {
            // SAFETY: Filling splitter bar.
            unsafe {
                ctx.FillRectangle(&to_d2d_rect(self.splitter_rect), &b);
            }
        }
    }

    fn render_treemap_pane(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        dark_theme: bool,
    ) {
        if let Some(bmp) = self.treemap_bitmap.as_ref() {
            // SAFETY: Drawing baked cushion treemap BGRA8 bitmap scaled into `treemap_rect`.
            unsafe {
                ctx.DrawBitmap(
                    bmp,
                    Some(&to_d2d_rect(self.treemap_rect)),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            }
        } else if let Some(body_fmt) = renderer.get_text_format(TextStyle::Body).cloned()
            && let Some(tb) = renderer
                .solid_brush(to_d2d_color(theme.text_secondary))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            let msg = if self.scanning {
                "Scanning storage\u{2026}"
            } else {
                "Select a drive or folder and click Scan to view the Disk Map."
            };
            draw_text_centered(ctx, &body_fmt, msg, to_d2d_rect(self.treemap_rect), &tb);
        }

        // 120 FPS vector selection/hover overlay + dashed parent outline + tooltip card.
        if let Some(sel_rect) = self.selected_tile_rect {
            let dip_r = self.map_treemap_rect_to_dip(sel_rect);
            if let Some(sb) = renderer
                .solid_brush(to_d2d_color(theme.accent))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                // SAFETY: Drawing selected node (file or folder) accent outline.
                unsafe {
                    ctx.DrawRectangle(&to_d2d_rect(dip_r), &sb, 2.0, None);
                }
            }
        }

        if self.pointer_in_treemap && self.hovered_hit.hit {
            let parent_dip = self.map_treemap_rect_to_dip(self.hovered_hit.parent_rect);
            if parent_dip.width() > 4.0
                && parent_dip.height() > 4.0
                && let Some(pb) = renderer
                    .solid_brush(to_d2d_color(ColorF::new(1.0, 1.0, 1.0, 0.45)))
                    .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                // SAFETY: Drawing dashed parent folder outline.
                unsafe {
                    ctx.DrawRectangle(
                        &to_d2d_rect(parent_dip),
                        &pb,
                        1.0,
                        self.dashed_stroke.as_ref(),
                    );
                }
            }

            let tile_dip = self.map_treemap_rect_to_dip(self.hovered_hit.tile_rect);
            if let Some(hb) = renderer
                .solid_brush(to_d2d_color(ColorF::new(1.0, 1.0, 1.0, 0.85)))
                .and_then(|b| b.cast::<ID2D1Brush>().ok())
            {
                // SAFETY: Drawing hovered tile crisp highlight rect.
                unsafe {
                    ctx.DrawRectangle(&to_d2d_rect(tile_dip), &hb, 1.5, None);
                }
            }

            self.render_treemap_tooltip(ctx, renderer, theme, dark_theme);
        }
    }

    /// The bytes the hovered tile stands for.
    fn hovered_tile_bytes(&self) -> u64 {
        self.treemap
            .leaf_tiles()
            .get(self.hovered_hit.tile_index as usize)
            .map_or(0, |tile| tile.bytes)
    }

    fn render_treemap_tooltip(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        _dark_theme: bool,
    ) {
        let Some(tree) = self.tree.as_ref() else {
            return;
        };
        let Some(caption_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };
        let idx = self.hovered_hit.node_idx;
        if (idx as usize) >= tree.nodes.len() {
            return;
        }
        let name = if self.hovered_hit.is_aggregated {
            format!("Other small items ({})", self.hovered_hit.aggregated_count)
        } else {
            tree.name_of(idx).to_owned()
        };
        let node = &tree.nodes[idx as usize];
        let size_str = if self.hovered_hit.is_aggregated {
            let bytes = self.hovered_tile_bytes();
            if node.is_partial() {
                format!("{} (partial)", treemap_format_size(bytes))
            } else {
                treemap_format_size(bytes)
            }
        } else if self.use_allocated {
            format_node_allocated_label(node)
        } else if node.is_partial() {
            format!("{} (partial)", treemap_format_size(node.logical_bytes))
        } else {
            treemap_format_size(node.logical_bytes)
        };
        let tip = format!("{name} \u{2022} {size_str}");
        let tip_w = (tip.len() as f32 * 7.0 + 20.0).clamp(120.0, 360.0);
        let tip_h = 28.0;
        let x = (self.hover_mouse_x + 14.0)
            .min((self.treemap_rect.right - tip_w - 8.0).max(self.treemap_rect.left));
        let y = (self.hover_mouse_y + 18.0)
            .min((self.treemap_rect.bottom - tip_h - 8.0).max(self.treemap_rect.top));
        let rect = to_d2d_rect(RectF::new(x, y, x + tip_w, y + tip_h));

        if let Some(bg) = renderer
            .solid_brush(to_d2d_color(theme.surface_elevated))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            fill_rounded_rect(ctx, rect, &bg, 6.0);
        }
        if let Some(br) = renderer
            .solid_brush(to_d2d_color(theme.border))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            draw_rounded_rect(ctx, rect, &br, 6.0, 1.0);
        }
        if let Some(tb) = renderer
            .solid_brush(to_d2d_color(theme.text))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            draw_text_at(ctx, &caption_fmt, &tip, x + 10.0, y, y + tip_h, &tb);
        }
    }

    fn render_scrollbar(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        sb: &ScrollbarState,
    ) {
        if !sb.visible() {
            return;
        }
        if let Some(tb) = renderer
            .solid_brush(to_d2d_color(theme.control_stroke))
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
        {
            fill_rounded_rect(ctx, to_d2d_rect(sb.thumb_rect()), &tb, 3.0);
        }
    }
}

impl Drop for DiskMapView {
    fn drop(&mut self) {
        let (bake_lock, bake_cv) = &*self.bake_sync;
        {
            let mut st = bake_lock.lock();
            st.stop = true;
            if let Some(cancel) = st.active_cancel.as_ref() {
                cancel.store(true, Ordering::Release);
            }
            st.pending_request = None;
            st.ready_frame = None;
            st.callbacks = None;
            bake_cv.notify_all();
        }
        if let Some(handle) = self.bake_worker.take() {
            let _ = handle.join();
        }
        let (lock, cv) = &*self.debounce_sync;
        {
            let mut st = lock.lock();
            st.stop = true;
            st.deadline = None;
            st.callbacks = None;
            cv.notify_all();
        }
        if let Some(handle) = self.debounce_worker.take() {
            let _ = handle.join();
        }
    }
}

impl DiskMapHost for DiskMapView {
    fn set_callbacks(&mut self, callbacks: DiskMapCallbacks) {
        let arc_cb = Arc::new(callbacks);
        let (lock, _) = &*self.debounce_sync;
        lock.lock().callbacks = Some(Arc::clone(&arc_cb));
        let (bake_lock, _) = &*self.bake_sync;
        bake_lock.lock().callbacks = Some(Arc::clone(&arc_cb));
        self.callbacks = Some(arc_cb);
    }

    fn set_owner_hwnd(&mut self, hwnd: BridgeHwnd) {
        self.owner_hwnd = hwnd;
        self.owner_hwnd_raw.store(hwnd.0, Ordering::Release);
    }

    fn set_scope_path(&mut self, scope_path: &str) {
        if !windows_path_equal(&self.scope_path, scope_path) {
            self.scope_path = scope_path.to_owned();
            self.scope_generation = self.scope_generation.wrapping_add(1).max(1);
            self.cancel_pending_bakes();
            self.upload_backoff_scale = 1.0;
            self.failed_upload_attempts = 0;
            self.failed_upload_key = None;
            self.rebuild_header_layout();
            self.notify_repaint();
        }
    }

    fn scope_path(&self) -> &str {
        &self.scope_path
    }

    fn selection_holds_view(&self) -> bool {
        let Some(tree) = self.tree.as_ref() else {
            return false;
        };
        let mut shown = self.zoom_root_idx;
        while let Some(node) = tree.nodes.get(shown as usize) {
            if shown == self.selected_node_idx {
                return true;
            }
            // Parents come before their children, so this ends even in a damaged tree.
            if node.parent_idx >= shown {
                break;
            }
            shown = node.parent_idx;
        }
        false
    }

    fn refresh_drives(&mut self) {
        self.cached_drives = query_all_drive_metadata();
        self.rebuild_header_layout();
    }

    fn set_scan_progress(&mut self, scanning: bool, files: u64, folders: u64, bytes: u64) {
        self.scanning = scanning;
        self.scan_files = files;
        self.scan_folders = folders;
        self.scan_bytes = bytes;
        self.rebuild_header_layout();
        self.notify_repaint();
    }

    fn is_scanning(&self) -> bool {
        self.scanning
    }

    fn set_use_allocated(&mut self, use_allocated: bool) {
        if self.use_allocated != use_allocated {
            self.use_allocated = use_allocated;
            self.tree_rows_dirty = true;
            self.ext_rows_dirty = true;
            self.rebuild_header_layout();
            self.notify_repaint();
        }
    }

    fn use_allocated(&self) -> bool {
        self.use_allocated
    }

    fn set_color_by_extension(&mut self, color_by_extension: bool) {
        if self.color_by_extension != color_by_extension {
            self.color_by_extension = color_by_extension;
            self.rebuild_header_layout();
            self.notify_repaint();
        }
    }

    fn set_colorblind_safe(&mut self, colorblind_safe: bool) {
        if self.colorblind_safe != colorblind_safe {
            self.colorblind_safe = colorblind_safe;
            self.notify_repaint();
        }
    }

    fn set_show_legend(&mut self, show: bool) {
        if self.show_legend != show {
            self.show_legend = show;
            self.update_sub_rects();
            self.notify_repaint();
        }
    }

    fn set_highlight_extension(&mut self, ext_id: u16) {
        if self.highlight_ext_id != ext_id {
            self.highlight_ext_id = ext_id;
            self.rebuild_header_layout();
            self.notify_repaint();
        }
    }

    fn zoom_to_path(&mut self, full_path: &str) -> bool {
        let Some(tree) = self.tree.as_ref() else {
            return false;
        };
        if tree.nodes.is_empty() || !tree.nodes[0].is_dir() {
            return false;
        }
        let matched = find_dir_node_by_path(tree, full_path);
        matched.is_some_and(|idx| self.zoom_to_node(idx))
    }

    fn zoom_in(&mut self) -> bool {
        let Some(tree) = self.tree.as_ref() else {
            return false;
        };
        if (self.selected_node_idx as usize) >= tree.nodes.len() {
            return false;
        }
        let mut target = self.selected_node_idx;
        if !tree.nodes[target as usize].is_dir() {
            target = tree.nodes[target as usize].parent_idx;
        }
        if target == u32::MAX || target == self.zoom_root_idx {
            return false;
        }
        self.zoom_to_node(target)
    }

    fn zoom_out(&mut self) -> bool {
        let Some(prev) = self.zoom_stack.pop() else {
            return false;
        };
        self.zoom_root_idx = prev;
        self.cancel_pending_bakes();
        self.tree_rows_dirty = true;
        self.hovered_hit = TreemapHitResult::default();
        self.selected_tile_rect = None;
        self.rebuild_breadcrumb_layout();
        self.rebuild_header_layout();
        self.notify_selection();
        self.notify_repaint();
        true
    }

    fn reset_zoom(&mut self) {
        if self.zoom_root_idx == 0 && self.zoom_stack.is_empty() {
            return;
        }
        self.zoom_root_idx = 0;
        self.zoom_stack.clear();
        self.cancel_pending_bakes();
        self.tree_rows_dirty = true;
        self.hovered_hit = TreemapHitResult::default();
        self.selected_tile_rect = None;
        self.rebuild_breadcrumb_layout();
        self.rebuild_header_layout();
        self.notify_selection();
        self.notify_repaint();
    }

    fn selected_item(&self) -> Option<BridgeFileItem> {
        self.build_file_item(self.selected_node_idx)
    }

    fn selected_path(&self) -> String {
        let Some(tree) = self.tree.as_ref() else {
            return String::new();
        };
        if (self.selected_node_idx as usize) < tree.nodes.len() {
            tree.full_path_of(self.selected_node_idx)
        } else {
            String::new()
        }
    }

    fn clear_device_resources(&mut self) {
        self.clear_resize_debounce_wake();
        self.device_generation = self.device_generation.wrapping_add(1).max(1);
        self.cancel_pending_bakes();
        self.pending_resize_dim = None;
        self.treemap_bitmap = None;
        self.baked_texture_bytes = 0;
        self.baked_key = TreemapBakeKey::default();
        self.upload_backoff_scale = 1.0;
        self.failed_upload_attempts = 0;
        self.failed_upload_key = None;
        self.dashed_stroke = None;
    }

    fn set_bounds(&mut self, bounds: BridgeRectF) {
        let next = RectF::new(bounds.left, bounds.top, bounds.right, bounds.bottom);
        if next != self.bounds {
            self.bounds = next;
            self.upload_backoff_scale = 1.0;
            self.failed_upload_attempts = 0;
            self.failed_upload_key = None;
            self.update_sub_rects();
        }
    }

    fn on_mouse_move(&mut self, x_dip: f32, y_dip: f32) -> bool {
        if self.splitter_dragging {
            let body_top = self.breadcrumb_rect.bottom;
            let body_h = (self.bounds.bottom - body_top - K_SPLITTER_HEIGHT).max(1.0);
            self.split_ratio = ((y_dip - body_top) / body_h).clamp(0.20, 0.80);
            self.update_sub_rects();
            return true;
        }
        if self.tree_scrollbar.on_mouse_move(x_dip, y_dip)
            || self.ext_scrollbar.on_mouse_move(x_dip, y_dip)
        {
            return true;
        }

        let prev_btn = self.hovered_header_btn;
        self.hovered_header_btn = self
            .header_buttons
            .iter()
            .find(|b| b.enabled && b.rect.contains(x_dip, y_dip))
            .map(|b| b.id);

        let prev_bc = self.hovered_breadcrumb;
        self.hovered_breadcrumb = self
            .breadcrumbs
            .iter()
            .position(|s| s.rect.contains(x_dip, y_dip));

        let prev_sp = self.splitter_hovered;
        self.splitter_hovered = self.splitter_rect.contains(x_dip, y_dip);

        let prev_row = self.hovered_tree_row;
        self.hovered_tree_row = self.tree_row_at(x_dip, y_dip);

        let prev_ext = self.hovered_ext_row;
        self.hovered_ext_row = self.ext_row_at(x_dip, y_dip);

        if self.treemap_rect.contains(x_dip, y_dip) {
            self.pointer_in_treemap = true;
            self.hover_mouse_x = x_dip;
            self.hover_mouse_y = y_dip;
            self.hovered_hit = self.hit_test_treemap_dip(x_dip, y_dip).unwrap_or_default();
            return true;
        } else if self.pointer_in_treemap {
            self.pointer_in_treemap = false;
            self.hovered_hit = TreemapHitResult::default();
            return true;
        }

        prev_btn != self.hovered_header_btn
            || prev_bc != self.hovered_breadcrumb
            || prev_sp != self.splitter_hovered
            || prev_row != self.hovered_tree_row
            || prev_ext != self.hovered_ext_row
    }

    fn on_mouse_leave(&mut self) -> bool {
        let dirty = self.hovered_header_btn.is_some()
            || self.hovered_breadcrumb.is_some()
            || self.splitter_hovered
            || self.hovered_tree_row.is_some()
            || self.hovered_ext_row.is_some()
            || self.pointer_in_treemap;
        self.hovered_header_btn = None;
        self.hovered_breadcrumb = None;
        self.splitter_hovered = false;
        self.hovered_tree_row = None;
        self.hovered_ext_row = None;
        self.pointer_in_treemap = false;
        self.hovered_hit = TreemapHitResult::default();
        dirty
    }

    fn on_lbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool {
        if self.splitter_rect.contains(x_dip, y_dip) {
            self.splitter_dragging = true;
            return true;
        }
        if self.tree_scrollbar.on_lbutton_down(x_dip, y_dip)
            || self.ext_scrollbar.on_lbutton_down(x_dip, y_dip)
        {
            return true;
        }
        if let Some(btn) = self
            .header_buttons
            .iter()
            .find(|b| b.enabled && b.rect.contains(x_dip, y_dip))
            .copied()
        {
            self.pressed_header_btn = Some(btn.id);
            self.activate_header_button(btn.id, btn.rect);
            return true;
        }
        if let Some(seg) = self
            .breadcrumbs
            .iter()
            .find(|s| s.rect.contains(x_dip, y_dip))
            .cloned()
        {
            let _ = self.zoom_to_node(seg.node_idx);
            return true;
        }
        if self.tree_header_rect.contains(x_dip, y_dip) {
            let cols = self.compute_tree_columns();
            let clicked_col = if cols.show_on_disk && cols.on_disk.contains(x_dip, y_dip) {
                Some(TreeSortColumn::OnDisk)
            } else if cols.size.contains(x_dip, y_dip) {
                Some(TreeSortColumn::Size)
            } else if cols.percent.contains(x_dip, y_dip) {
                Some(TreeSortColumn::PercentOfParent)
            } else if cols.name.contains(x_dip, y_dip) {
                Some(TreeSortColumn::Name)
            } else {
                None
            };
            if let Some(col) = clicked_col {
                if self.sort_col == col {
                    self.sort_asc = !self.sort_asc;
                } else {
                    self.sort_col = col;
                    self.sort_asc = col == TreeSortColumn::Name;
                }
                self.tree_rows_dirty = true;
                self.notify_repaint();
                return true;
            }
        }
        if let Some(row_idx) = self.tree_row_at(x_dip, y_dip)
            && let Some(row) = self.visible_rows.get(row_idx).copied()
        {
            if row.has_children {
                let chevron_x = self.tree_viewport_rect.left + row.depth as f32 * 14.0 + 22.0;
                if x_dip <= chevron_x {
                    if !self.expanded_nodes.insert(row.node_idx) {
                        self.expanded_nodes.remove(&row.node_idx);
                    }
                    self.tree_rows_dirty = true;
                    return true;
                }
            }
            self.select_node(row.node_idx, false, true);
            return true;
        }
        if let Some(ext_idx) = self.ext_row_at(x_dip, y_dip)
            && let Some(ext) = self.sorted_extensions.get(ext_idx)
        {
            let next = if self.highlight_ext_id == ext.ext_id {
                0
            } else {
                ext.ext_id
            };
            self.set_highlight_extension(next);
            return true;
        }
        if let Some(hit) = self.hit_test_treemap_dip(x_dip, y_dip)
            && hit.hit
        {
            self.select_tile(&hit);
            return true;
        }
        false
    }

    fn on_lbutton_up(&mut self, _x_dip: f32, _y_dip: f32) -> bool {
        let mut changed = self.splitter_dragging;
        self.splitter_dragging = false;
        self.pressed_header_btn = None;
        changed |= self.tree_scrollbar.on_lbutton_up();
        changed |= self.ext_scrollbar.on_lbutton_up();
        changed
    }

    fn on_lbutton_dblclk(&mut self, x_dip: f32, y_dip: f32) -> bool {
        // The first press started the scan. The second must not cancel it.
        if self
            .header_buttons
            .iter()
            .any(|b| b.id == HeaderBtnId::ScanOrCancel && b.rect.contains(x_dip, y_dip))
        {
            return true;
        }
        if let Some(hit) = self.hit_test_treemap_dip(x_dip, y_dip)
            && hit.hit
            && !hit.is_aggregated
        {
            let is_dir = self
                .tree
                .as_ref()
                .and_then(|t| t.nodes.get(hit.node_idx as usize))
                .is_some_and(|n| n.is_dir());
            if is_dir {
                return self.zoom_to_node(hit.node_idx);
            }
            if hit.node_idx != self.selected_node_idx {
                return false; // The map changed since the first click.
            }
            if let Some(tree) = self.tree.as_ref() {
                let path = tree.full_path_of(hit.node_idx);
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_open_path)(&path, false);
                }
                return true;
            }
        }
        if let Some(row_idx) = self.tree_row_at(x_dip, y_dip)
            && let Some(row) = self.visible_rows.get(row_idx).copied()
        {
            if row.is_dir {
                return self.zoom_to_node(row.node_idx);
            }
            if row.node_idx != self.selected_node_idx {
                return false; // The rows moved since the first click.
            }
            if let Some(tree) = self.tree.as_ref() {
                let path = tree.full_path_of(row.node_idx);
                if let Some(cb) = self.callbacks.as_ref() {
                    (cb.on_open_path)(&path, false);
                }
                return true;
            }
        }
        false
    }

    fn on_rbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool {
        if let Some(hit) = self.hit_test_treemap_dip(x_dip, y_dip)
            && hit.hit
        {
            self.select_tile(&hit);
            return true;
        }
        false
    }

    fn on_rbutton_up(&mut self, x_dip: f32, y_dip: f32, screen_pt: BridgePoint) -> bool {
        if let Some(hit) = self.hit_test_treemap_dip(x_dip, y_dip)
            && hit.hit
            && !hit.is_aggregated
            && let Some(tree) = self.tree.as_ref()
            && let Some(node) = tree.nodes.get(hit.node_idx as usize)
            && let Some(cb) = self.callbacks.as_ref()
        {
            (cb.on_context_menu)(&tree.full_path_of(hit.node_idx), node.is_dir(), screen_pt);
            return true;
        }
        false
    }

    fn on_mouse_wheel(&mut self, x_dip: f32, y_dip: f32, wheel_delta: i32) -> bool {
        if self.tree_viewport_rect.contains(x_dip, y_dip) {
            let scrolled = self.tree_scrollbar.scroll_by_wheel(wheel_delta, 56.0);
            self.hovered_tree_row = self.tree_row_at(x_dip, y_dip);
            return scrolled;
        }
        if self.legend_viewport_rect.contains(x_dip, y_dip) {
            let scrolled = self.ext_scrollbar.scroll_by_wheel(wheel_delta, 52.0);
            self.hovered_ext_row = self.ext_row_at(x_dip, y_dip);
            return scrolled;
        }
        false
    }

    fn on_key_down(&mut self, vk: u16, ctrl: bool, _shift: bool) -> bool {
        if vk == 0x08 || (ctrl && vk == 0x26) {
            // Backspace / Ctrl+Up -> zoom out
            return self.zoom_out();
        }
        false
    }

    fn is_capturing_pointer(&self) -> bool {
        self.splitter_dragging || self.tree_scrollbar.dragging || self.ext_scrollbar.dragging
    }
}

fn compare_tree_names_ci(tree: &StorageTree, a: u32, b: u32) -> std::cmp::Ordering {
    let ua = tree.name_u16_of(a);
    let ub = tree.name_u16_of(b);
    if ua.iter().all(|&u| u <= 0x7F) && ub.iter().all(|&u| u <= 0x7F) {
        let common = ua.len().min(ub.len());
        for i in 0..common {
            let ca = (ua[i] as u8).to_ascii_lowercase();
            let cb = (ub[i] as u8).to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
        }
        return ua.len().cmp(&ub.len());
    }
    tree.name_of(a)
        .to_lowercase()
        .cmp(&tree.name_of(b).to_lowercase())
}

fn u16_name_equals_str_ci(units: &[u16], target: &str) -> bool {
    if target.is_ascii() {
        let bytes = target.as_bytes();
        if units.len() != bytes.len() {
            return false;
        }
        for (&u, &b) in units.iter().zip(bytes.iter()) {
            if u > 0x7F || !(u as u8).eq_ignore_ascii_case(&b) {
                return false;
            }
        }
        return true;
    }
    let target_u16: Vec<u16> = target.encode_utf16().collect();
    ff_protocol::windows_path::windows_path_equal_u16(units, &target_u16)
}

fn is_descendant_or_self(tree: &StorageTree, node_idx: u32, ancestor_idx: u32) -> bool {
    let mut cur = node_idx;
    let max_depth = tree.nodes.len();
    let mut steps = 0usize;
    while (cur as usize) < tree.nodes.len() && steps <= max_depth {
        if cur == ancestor_idx {
            return true;
        }
        let parent = tree.nodes[cur as usize].parent_idx;
        if parent == u32::MAX || parent == cur {
            break;
        }
        cur = parent;
        steps += 1;
    }
    false
}

fn resolve_dir_or_ancestor_by_path(tree: &StorageTree, full_path: &str) -> Option<u32> {
    if tree.nodes.is_empty() || !tree.nodes[0].is_dir() {
        return None;
    }
    if let Some(exact) = find_dir_node_by_path(tree, full_path) {
        return Some(exact);
    }
    let mut cur_path = full_path.trim_end_matches(['\\', '/']);
    while let Some(pos) = cur_path.rfind(['\\', '/']) {
        let parent = &cur_path[..pos];
        if parent.is_empty() {
            break;
        }
        // Keep trailing slash on drive root like "C:\".
        let probe = if parent.len() == 2 && parent.ends_with(':') {
            format!("{parent}\\")
        } else {
            parent.to_owned()
        };
        if let Some(found) = find_dir_node_by_path(tree, &probe) {
            return Some(found);
        }
        cur_path = parent;
    }
    Some(0)
}

fn find_dir_node_by_path(tree: &StorageTree, full_path: &str) -> Option<u32> {
    find_node_by_path(tree, full_path, Some(true))
}

fn find_node_by_path(
    tree: &StorageTree,
    full_path: &str,
    require_dir: Option<bool>,
) -> Option<u32> {
    if tree.nodes.is_empty() || !tree.nodes[0].is_dir() {
        return None;
    }
    let root = tree.root_path.as_str();
    let matches_kind = |idx: u32| -> bool {
        require_dir.is_none_or(|want_dir| tree.nodes[idx as usize].is_dir() == want_dir)
    };
    if windows_path_equal(root, full_path) {
        return matches_kind(0).then_some(0);
    }
    // Strip matching root prefix (case-insensitive) and descend O(depth).
    let root_trimmed = root.trim_end_matches(['\\', '/']);
    let full_trimmed = full_path.trim_end_matches(['\\', '/']);
    if windows_path_equal(root_trimmed, full_trimmed) {
        return matches_kind(0).then_some(0);
    }
    let rest = if full_trimmed.len() > root_trimmed.len()
        && full_trimmed.is_char_boundary(root_trimmed.len())
        && windows_path_equal(&full_trimmed[..root_trimmed.len()], root_trimmed)
    {
        let tail = &full_trimmed[root_trimmed.len()..];
        if !tail.starts_with(['\\', '/']) {
            return None;
        }
        &tail[1..]
    } else if !root.is_ascii() || !full_path.is_ascii() {
        // Fallback for rare Unicode case-folding length changes across prefix boundary.
        for idx in 0..tree.nodes.len() as u32 {
            if matches_kind(idx) && windows_path_equal(&tree.full_path_of(idx), full_path) {
                return Some(idx);
            }
        }
        return None;
    } else {
        return None;
    };

    let segments: Vec<&str> = rest.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    let mut cur = 0u32;
    for (seg_i, seg) in segments.iter().enumerate() {
        let is_last = seg_i + 1 == segments.len();
        let node = &tree.nodes[cur as usize];
        let start = node.first_child_idx as usize;
        let end = start
            .saturating_add(node.child_count as usize)
            .min(tree.nodes.len());
        let mut next = None;
        for c in start..end {
            let child = &tree.nodes[c];
            let kind_ok = if is_last {
                matches_kind(c as u32)
            } else {
                child.is_dir()
            };
            if kind_ok && u16_name_equals_str_ci(tree.name_u16_of(c as u32), seg) {
                next = Some(c as u32);
                break;
            }
        }
        cur = next?;
    }
    Some(cur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_ui_core::storage::{K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, StorageNode};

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
    fn rows_in_view_stay_inside_a_list_that_became_shorter() {
        let mut bar = ScrollbarState::default();
        let viewport = RectF::new(0.0, 0.0, 300.0, 100.0);
        bar.set_metrics(viewport, 200.0 * 26.0);
        bar.scroll_y = bar.max_scroll_y;
        assert_eq!(bar.shown_rows(26.0, 200).end, 200);
        assert!(bar.shown_rows(26.0, 200).start > 190);
        for rows in [0, 3, 195] {
            assert!(vec![(); rows].get(bar.shown_rows(26.0, rows)).is_some());
        }
    }

    #[test]
    fn a_scrolled_file_type_list_can_be_emptied() {
        let mut view = DiskMapView::new();
        let tall = |bar: &mut ScrollbarState| {
            bar.set_metrics(RectF::new(0.0, 0.0, 300.0, 100.0), 5000.0);
            bar.scroll_y = 3000.0;
        };
        tall(&mut view.ext_scrollbar);
        tall(&mut view.tree_scrollbar);
        view.rebuild_extension_list();
        view.rebuild_visible_tree_rows();
        assert_eq!(view.ext_scrollbar.scroll_y, 0.0);
        assert_eq!(view.tree_scrollbar.scroll_y, 0.0);
    }

    #[test]
    fn toolbar_always_ends_inside_the_view() {
        let build = || {
            let mut x = 12.0;
            let widths = [170.0, 88.0, 64.0, 74.0, 96.0, 98.0, 72.0, 32.0, 32.0, 52.0];
            widths
                .map(|w| {
                    let rect = RectF::new(x, 8.0, x + w, 36.0);
                    x += w + 6.0;
                    HeaderButton {
                        id: HeaderBtnId::ScanOrCancel,
                        rect,
                        enabled: true,
                        active: false,
                    }
                })
                .to_vec()
        };
        for right in [1200.0, 790.0, 500.0, 300.0] {
            let mut buttons = build();
            fit_header_buttons(&mut buttons, 12.0, right);
            assert!(
                buttons.last().unwrap().rect.right <= right + 0.01,
                "{right}"
            );
            for pair in buttons.windows(2) {
                assert!(pair[0].rect.width() > 0.0);
                assert!(pair[0].rect.right <= pair[1].rect.left, "{right}");
            }
            if right == 1200.0 {
                assert_eq!(buttons[0].rect.width(), 170.0);
            }
        }
    }

    #[test]
    fn a_double_click_on_scan_does_not_cancel_the_scan() {
        let mut view = DiskMapView::new();
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 1200.0,
            bottom: 800.0,
        });
        view.set_scan_progress(true, 0, 0, 0);
        let rect = view
            .header_buttons
            .iter()
            .find(|b| b.id == HeaderBtnId::ScanOrCancel)
            .expect("button")
            .rect;
        // `true`: nothing is left for the window to pass on as another press.
        assert!(view.on_lbutton_dblclk(rect.left + 4.0, (rect.top + rect.bottom) / 2.0));
    }

    #[test]
    fn zoom_to_path_descends_tree_in_o_depth_case_insensitively() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Work".to_owned();
        let (o0, l0) = tree.append_name("Work");
        let (o1, l1) = tree.append_name("Alpha");
        let (o2, l2) = tree.append_name("Beta");
        let (o3, l3) = tree.append_name("leaf.txt");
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
            first_child_idx: 2,
            child_count: 2,
            name_offset: o1,
            name_len: l1,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: o2,
            name_len: l2,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: o3,
            name_len: l3,
            logical_bytes: 128,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        assert_eq!(find_dir_node_by_path(&tree, r"c:\work"), Some(0));
        assert_eq!(find_dir_node_by_path(&tree, r"c:\WORK\alpha"), Some(1));
        assert_eq!(find_dir_node_by_path(&tree, r"C:\work\ALPHA\beta"), Some(2));
        assert_eq!(
            find_dir_node_by_path(&tree, r"C:\Work\Alpha\leaf.txt"),
            None
        );
        assert_eq!(find_dir_node_by_path(&tree, r"C:\Other\Alpha"), None);
    }

    #[test]
    fn release_backing_buffers_drops_tree_and_shrinks_treemap_and_pixel_scratch() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Work".to_owned();
        let (o0, l0) = tree.append_name("Work");
        let (o1, l1) = tree.append_name("big.bin");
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
            logical_bytes: 65_536,
            allocated_bytes: 65_536,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree.finalize_rollups_at(false, 1);

        let arc_tree = Arc::new(tree);
        let weak_tree = Arc::downgrade(&arc_tree);
        let mut view = DiskMapView::new();
        view.set_tree(Some(arc_tree));
        view.treemap.build_layout(
            view.tree.as_ref().expect("tree attached"),
            &TreemapLayoutOptions {
                width: 640.0,
                height: 480.0,
                ..Default::default()
            },
        );
        view.rebuild_visible_tree_rows();
        view.rebuild_extension_list();
        assert!(!view.treemap.leaf_tiles().is_empty());
        assert!(!view.visible_rows.is_empty());

        view.release_backing_buffers();
        assert!(view.tree().is_none());
        assert!(
            weak_tree.upgrade().is_none(),
            "DiskMapView must drop its Arc<StorageTree>"
        );
        assert_eq!(view.treemap.retained_buffer_bytes(), 0);
        assert_eq!(view.bake_stats().baked_texture_bytes, 0);
        assert_eq!(view.visible_rows.capacity(), 0);
        assert_eq!(view.sorted_extensions.capacity(), 0);
        assert_eq!(view.expanded_nodes.capacity(), 0);
    }

    #[test]
    fn u6_oversized_budget_upload_failure_backoff_and_device_scope_fencing() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Huge".to_owned();
        let (o0, l0) = tree.append_name("Huge");
        let (o1, l1) = tree.append_name("big.bin");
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
            logical_bytes: 1_048_576,
            allocated_bytes: 1_048_576,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree.finalize_rollups_at(false, 1);

        let mut view = DiskMapView::new();
        // Oversized high-DPI bounds: 5000 x 5000 @ 3.0 DPI -> 15000 x 15000 raw!
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 5000.0,
            bottom: 5000.0,
        });
        view.set_tree(Some(Arc::new(tree)));
        let (bw, bh) = view
            .compute_budgeted_dimensions(3.0)
            .expect("budgeted dims");
        assert!(
            u64::from(bw) * u64::from(bh) <= K_TREEMAP_MAX_PIXELS,
            "budget exceeded: {bw}x{bh}"
        );
        assert!(bw <= K_TREEMAP_MAX_DIMENSION && bh <= K_TREEMAP_MAX_DIMENSION);

        // Simulate upload failure on smaller viewport: backs off and STOPS after 3 attempts
        // instead of rebaking on every paint!
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 400.0,
            bottom: 300.0,
        });
        let mut upload_calls = 0usize;
        let mut observed_widths = Vec::new();
        for _ in 0..8 {
            let _ = view.rebake_with_uploader(1.0, true, |w, _h, _bgra| {
                upload_calls += 1;
                observed_widths.push(w);
                None // simulated GPU OOM / device loss
            });
            // Wait briefly for any scheduled off-thread bake to complete.
            let deadline = Instant::now() + Duration::from_secs(2);
            while view.in_flight_bake_key.is_some()
                && view.bake_sync.0.lock().ready_frame.is_none()
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(upload_calls, 3, "failed uploads must back off and cap at 3");
        assert!(
            observed_widths.windows(2).all(|w| w[1] < w[0]),
            "upload backoff must degrade resolution on retries: {observed_widths:?}"
        );
        assert_eq!(view.bake_stats().failed_upload_attempts, 3);
        // Subsequent repaints must NOT schedule additional bakes while backoff is exhausted.
        let bakes_before = view.bake_stats().completed_bakes;
        for _ in 0..5 {
            let _ = view.rebake_with_uploader(1.0, true, |_, _, _| {
                upload_calls += 1;
                None
            });
        }
        assert_eq!(upload_calls, 3);
        assert_eq!(view.bake_stats().completed_bakes, bakes_before);

        // Device loss clears backoff, bumps device_generation, and rejects any stale frame.
        view.clear_device_resources();
        assert_eq!(view.bake_stats().failed_upload_attempts, 0);
        // Inject a stale frame from previous device generation -> must be discarded!
        let stale_key = TreemapBakeKey {
            scope_generation: view.scope_generation,
            tree_generation: view.tree_generation,
            device_generation: view.device_generation - 1,
            zoom_root_idx: 0,
            pixel_width: 320,
            pixel_height: 200,
            use_allocated: false,
            color_by_extension: false,
            colorblind_safe: false,
            highlight_ext_id: 0,
            dark_theme: true,
        };
        view.bake_sync.0.lock().ready_frame = Some(BakedTreemapFrame {
            key: stale_key,
            treemap: CushionTreemap::new(),
            bgra: vec![0u8; 320 * 200 * 4],
            width: 320,
            height: 200,
        });
        let mut stale_uploaded = false;
        let _ = view.rebake_with_uploader(1.0, true, |_, _, _| {
            stale_uploaded = true;
            None
        });
        assert!(
            !stale_uploaded,
            "stale frame from old device generation must never upload"
        );
    }

    #[test]
    fn u7_progressive_reorder_preserves_zoom_selection_and_handles_removed_target() {
        let build_rev =
            |root: &str, alpha_sz: u64, beta_sz: u64, include_sub: bool| -> Arc<StorageTree> {
                let mut tree = StorageTree::new();
                tree.root_path = root.to_owned();
                let (r0, rl0) = tree.append_name("Work");
                let (da, dal) = tree.append_name("alpha");
                let (db, dbl) = tree.append_name("beta");
                tree.nodes.push(StorageNode {
                    parent_idx: u32::MAX,
                    first_child_idx: 1,
                    child_count: 2,
                    name_offset: r0,
                    name_len: rl0,
                    flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                    ..Default::default()
                });
                if include_sub {
                    let (ds, dsl) = tree.append_name("sub");
                    let (fa, fal) = tree.append_name("keep.txt");
                    let (fb, fbl) = tree.append_name("other.bin");
                    // 1: alpha -> child 3 (sub)
                    tree.nodes.push(StorageNode {
                        parent_idx: 0,
                        first_child_idx: 3,
                        child_count: 1,
                        name_offset: da,
                        name_len: dal,
                        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                    // 2: beta -> child 5 (other.bin)
                    tree.nodes.push(StorageNode {
                        parent_idx: 0,
                        first_child_idx: 5,
                        child_count: 1,
                        name_offset: db,
                        name_len: dbl,
                        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                    // 3: sub -> child 4 (keep.txt)
                    tree.nodes.push(StorageNode {
                        parent_idx: 1,
                        first_child_idx: 4,
                        child_count: 1,
                        name_offset: ds,
                        name_len: dsl,
                        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                    // 4: keep.txt
                    tree.nodes.push(StorageNode {
                        parent_idx: 3,
                        name_offset: fa,
                        name_len: fal,
                        logical_bytes: alpha_sz,
                        allocated_bytes: alpha_sz,
                        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                    // 5: other.bin
                    tree.nodes.push(StorageNode {
                        parent_idx: 2,
                        name_offset: fb,
                        name_len: fbl,
                        logical_bytes: beta_sz,
                        allocated_bytes: beta_sz,
                        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                } else {
                    let (fa2, fa2l) = tree.append_name("survivor.txt");
                    let (fb, fbl) = tree.append_name("other.bin");
                    // 1: alpha -> child 3 (survivor.txt); `sub` was removed!
                    tree.nodes.push(StorageNode {
                        parent_idx: 0,
                        first_child_idx: 3,
                        child_count: 1,
                        name_offset: da,
                        name_len: dal,
                        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                    // 2: beta -> child 4 (other.bin)
                    tree.nodes.push(StorageNode {
                        parent_idx: 0,
                        first_child_idx: 4,
                        child_count: 1,
                        name_offset: db,
                        name_len: dbl,
                        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                    // 3: survivor.txt
                    tree.nodes.push(StorageNode {
                        parent_idx: 1,
                        name_offset: fa2,
                        name_len: fa2l,
                        logical_bytes: alpha_sz,
                        allocated_bytes: alpha_sz,
                        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                    // 4: other.bin
                    tree.nodes.push(StorageNode {
                        parent_idx: 2,
                        name_offset: fb,
                        name_len: fbl,
                        logical_bytes: beta_sz,
                        allocated_bytes: beta_sz,
                        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                        ..Default::default()
                    });
                }
                tree.finalize_rollups_at(false, 1);
                Arc::new(tree)
            };

        let mut view = DiskMapView::new();
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 800.0,
            bottom: 600.0,
        });

        // Rev 1: beta (10_000) > alpha (1_000), so beta is slot 1 and alpha is slot 2!
        let rev1 = build_rev(r"C:\Work", 1_000, 10_000, true);
        let alpha_idx_r1 = find_dir_node_by_path(&rev1, r"C:\Work\alpha").unwrap();
        let beta_idx_r1 = find_dir_node_by_path(&rev1, r"C:\Work\beta").unwrap();
        assert_ne!(alpha_idx_r1, beta_idx_r1);

        view.set_tree(Some(Arc::clone(&rev1)));
        assert!(view.zoom_to_path(r"C:\Work\alpha\sub"));
        let keep_idx_r1 =
            find_node_by_path(&rev1, r"C:\Work\alpha\sub\keep.txt", Some(false)).expect("keep.txt");
        view.select_node(keep_idx_r1, true, false);
        assert_eq!(view.zoom_root_path(), r"C:\Work\alpha\sub");
        assert_eq!(view.selected_path(), r"C:\Work\alpha\sub\keep.txt");

        // Rev 2 (same scope): alpha grows to 50_000 > beta 10_000, swapping sibling indices!
        let rev2 = build_rev(r"C:\Work", 50_000, 10_000, true);
        let alpha_idx_r2 = find_dir_node_by_path(&rev2, r"C:\Work\alpha").unwrap();
        assert_ne!(alpha_idx_r1, alpha_idx_r2, "sibling indices must reorder");
        view.set_tree(Some(rev2));
        assert_eq!(
            view.zoom_root_path(),
            r"C:\Work\alpha\sub",
            "zoom must stay on surviving identity after sibling reorder"
        );
        assert_eq!(
            view.selected_path(),
            r"C:\Work\alpha\sub\keep.txt",
            "selection must stay on surviving identity after sibling reorder"
        );

        // Rev 3 (same scope): `sub` and `keep.txt` disappear while `alpha` survives!
        let rev3 = build_rev(r"C:\Work", 50_000, 10_000, false);
        view.set_tree(Some(rev3));
        assert_eq!(
            view.zoom_root_path(),
            r"C:\Work\alpha",
            "removed zoomed folder must fall back to deepest surviving ancestor"
        );
        assert_eq!(
            view.selected_path(),
            "",
            "removed selected file must invalidate rather than retarget a sibling"
        );
        assert!(
            view.treemap.leaf_tiles().is_empty(),
            "stale treemap geometry for removed zoom target must be cleared immediately"
        );

        // Rev 4 (explicit scope change to D:\Other): resets cleanly to new root!
        let rev4 = build_rev(r"D:\Other", 5_000, 1_000, true);
        view.set_tree(Some(rev4));
        assert_eq!(view.zoom_root_path(), r"D:\Other");
        assert_eq!(view.selected_path(), r"D:\Other");
    }

    #[test]
    fn other_small_items_tile_selects_nothing() {
        const FILES: u32 = 4_000;
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Many".to_owned();
        for idx in 0..=FILES {
            let is_root = idx == 0;
            let (name_offset, name_len) = tree.append_name(&format!("item_{idx}"));
            let bytes = match idx {
                0 => 0,
                1 => 50_000_000,
                _ => 10,
            };
            tree.nodes.push(StorageNode {
                parent_idx: if is_root { u32::MAX } else { 0 },
                first_child_idx: u32::from(is_root),
                child_count: if is_root { FILES } else { 0 },
                name_offset,
                name_len,
                logical_bytes: bytes,
                allocated_bytes: bytes,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN
                    | if is_root { K_STORAGE_FLAG_DIR } else { 0 },
                ..Default::default()
            });
        }
        tree.finalize_rollups_at(false, 1);
        let tree = Arc::new(tree);

        let mut view = DiskMapView::new();
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 800.0,
            bottom: 600.0,
        });
        view.set_tree(Some(Arc::clone(&tree)));
        let options = TreemapLayoutOptions {
            width: view.treemap_rect.width(),
            height: view.treemap_rect.height(),
            root_node_idx: 0,
            ..Default::default()
        };
        view.treemap.build_layout(&tree, &options);
        view.baked_key = view.desired_bake_key(
            view.treemap_rect.width() as u32,
            view.treemap_rect.height() as u32,
            true,
        );
        // Give the aggregate a clickable size; its place in the layout does not matter here.
        let center_of = |view: &DiskMapView, aggregated: bool| {
            let tile = view
                .treemap
                .leaf_tiles()
                .iter()
                .find(|t| t.is_aggregated == aggregated)
                .expect("tile");
            let rect = view.map_treemap_rect_to_dip(tile.rect);
            (
                0.5 * (rect.left + rect.right),
                0.5 * (rect.top + rect.bottom),
            )
        };
        let (file_x, file_y) = center_of(&view, false);
        let (other_x, other_y) = center_of(&view, true);
        for right_button in [false, true] {
            assert!(view.on_lbutton_down(file_x, file_y));
            assert_eq!(view.selected_path(), r"C:\Many\item_1");
            let hit = view.hit_test_treemap_dip(other_x, other_y).expect("hit");
            assert!(hit.hit && hit.is_aggregated);
            if right_button {
                view.on_rbutton_down(other_x, other_y);
            } else {
                view.on_lbutton_down(other_x, other_y);
            }
            assert_eq!(view.selected_path(), "");
            assert!(view.selected_item().is_none());
        }
    }

    #[test]
    fn u7_stale_treemap_geometry_cannot_retarget_clicks_or_hover_before_bake_commits() {
        let make_two_file_tree = |a_bytes: u64, b_bytes: u64| -> Arc<StorageTree> {
            let mut tree = StorageTree::new();
            tree.root_path = r"C:\Order".to_owned();
            let (r0, rl0) = tree.append_name("Order");
            let (fa, fal) = tree.append_name("alpha.bin");
            let (fb, fbl) = tree.append_name("beta.bin");
            tree.nodes.push(StorageNode {
                parent_idx: u32::MAX,
                first_child_idx: 1,
                child_count: 2,
                name_offset: r0,
                name_len: rl0,
                flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
                ..Default::default()
            });
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                name_offset: fa,
                name_len: fal,
                logical_bytes: a_bytes,
                allocated_bytes: a_bytes,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                ..Default::default()
            });
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                name_offset: fb,
                name_len: fbl,
                logical_bytes: b_bytes,
                allocated_bytes: b_bytes,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                ..Default::default()
            });
            tree.finalize_rollups_at(false, 1);
            Arc::new(tree)
        };

        let mut view = DiskMapView::new();
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 800.0,
            bottom: 600.0,
        });

        // Rev 1: beta (90_000) is slot 1, alpha (10_000) is slot 2.
        let rev1 = make_two_file_tree(10_000, 90_000);
        assert_eq!(rev1.name_of(1), "beta.bin");
        assert_eq!(rev1.name_of(2), "alpha.bin");
        view.set_tree(Some(Arc::clone(&rev1)));
        let tm_opts = TreemapLayoutOptions {
            width: view.treemap_rect.width(),
            height: view.treemap_rect.height(),
            root_node_idx: 0,
            ..Default::default()
        };
        view.treemap.build_layout(&rev1, &tm_opts);
        view.baked_key = view.desired_bake_key(
            view.treemap_rect.width() as u32,
            view.treemap_rect.height() as u32,
            true,
        );
        // Select alpha.bin (slot 2 in rev1) and verify clicking tile 0 hits beta.bin while rev1 matches.
        let tile0_center_dip = view.map_treemap_rect_to_dip(view.treemap.leaf_tiles()[0].rect);
        let cx = 0.5 * (tile0_center_dip.left + tile0_center_dip.right);
        let cy = 0.5 * (tile0_center_dip.top + tile0_center_dip.bottom);
        assert!(view.on_lbutton_down(cx, cy));
        assert_eq!(view.selected_path(), r"C:\Order\beta.bin");

        // Rev 2: alpha grows to 200_000 so slot 1 becomes alpha.bin and slot 2 becomes beta.bin!
        // `view.treemap` still holds rev1's layout until rev2's off-thread bake commits.
        let rev2 = make_two_file_tree(200_000, 90_000);
        assert_eq!(rev2.name_of(1), "alpha.bin");
        assert_eq!(rev2.name_of(2), "beta.bin");
        view.set_tree(Some(Arc::clone(&rev2)));
        assert_eq!(
            view.selected_path(),
            r"C:\Order\beta.bin",
            "selection must remain on beta.bin after reorder"
        );
        assert!(
            view.selected_tile_rect.is_none(),
            "stale tile rect must not highlight reordered index before bake commits"
        );

        // Hovering, clicking, double-clicking, or right-clicking the stale treemap MUST NOT
        // retarget `alpha.bin` (which now occupies rev1's slot 1)!
        let _ = view.on_mouse_move(cx, cy);
        assert!(
            !view.hovered_hit.hit,
            "hover must ignore stale treemap geometry before rev2 bake commits"
        );
        assert!(!view.on_lbutton_down(cx, cy));
        assert!(!view.on_lbutton_dblclk(cx, cy));
        assert!(!view.on_rbutton_down(cx, cy));
        assert!(!view.on_rbutton_up(cx, cy, BridgePoint { x: 0, y: 0 }));
        assert_eq!(
            view.selected_path(),
            r"C:\Order\beta.bin",
            "click on stale treemap must never retarget reordered sibling"
        );

        // Once the matching rev2 geometry commits atomically, hit testing resolves rev2 cleanly.
        view.treemap.build_layout(&rev2, &tm_opts);
        view.baked_key = view.desired_bake_key(
            view.treemap_rect.width() as u32,
            view.treemap_rect.height() as u32,
            true,
        );
        view.refresh_selected_tile_rect();
        assert!(view.selected_tile_rect.is_some());
        let rev2_tile0 = view.map_treemap_rect_to_dip(view.treemap.leaf_tiles()[0].rect);
        let r2x = 0.5 * (rev2_tile0.left + rev2_tile0.right);
        let r2y = 0.5 * (rev2_tile0.top + rev2_tile0.bottom);
        assert!(view.on_lbutton_down(r2x, r2y));
        assert_eq!(view.selected_path(), r"C:\Order\alpha.bin");
    }

    /// Folder `C:\Many` with `count` files; file `i` has `logical(i)` and `allocated(i)` bytes.
    fn flat_tree(
        count: u32,
        logical: impl Fn(u32) -> u64,
        allocated: impl Fn(u32) -> u64,
    ) -> Arc<StorageTree> {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Many".to_owned();
        let (offset, len) = tree.append_name("Many");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: count,
            name_offset: offset,
            name_len: len,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        for i in 0..count {
            let (offset, len) = tree.append_name(&format!("f{i:04}.bin"));
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                name_offset: offset,
                name_len: len,
                logical_bytes: logical(i),
                allocated_bytes: allocated(i),
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                ..Default::default()
            });
        }
        tree.finalize_rollups_at(false, 1);
        Arc::new(tree)
    }

    fn view_with(tree: Arc<StorageTree>) -> DiskMapView {
        let mut view = DiskMapView::new();
        view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: 800.0,
            bottom: 600.0,
        });
        view.set_tree(Some(tree));
        view.rebuild_visible_tree_rows();
        view.rebuild_extension_list();
        view
    }

    fn bake(view: &mut DiskMapView) {
        let (width, height) = (view.treemap_rect.width(), view.treemap_rect.height());
        let tree = Arc::clone(view.tree().unwrap());
        view.treemap.build_layout(
            &tree,
            &TreemapLayoutOptions {
                width,
                height,
                root_node_idx: 0,
                ..Default::default()
            },
        );
        view.baked_key = view.desired_bake_key(width as u32, height as u32, true);
    }

    #[test]
    fn a_click_after_the_wheel_selects_the_row_under_the_pointer() {
        let mut view = view_with(flat_tree(200, |i| 10_000 - u64::from(i), |_| 1));
        let x = view.tree_viewport_rect.left + 60.0;
        let y = view.tree_viewport_rect.top + K_TREE_ROW_HEIGHT * 2.5;
        assert!(view.on_mouse_move(x, y));
        assert!(view.on_mouse_wheel(x, y, -120));
        let under_pointer = ((y - view.tree_viewport_rect.top + view.tree_scrollbar.scroll_y)
            / K_TREE_ROW_HEIGHT) as usize;
        assert_ne!(under_pointer, 2, "the wheel must have scrolled");
        assert!(view.on_lbutton_down(x, y));
        assert_eq!(
            view.selected_node_idx,
            view.visible_rows[under_pointer].node_idx
        );
    }

    #[test]
    fn a_click_on_rows_of_a_replaced_tree_selects_nothing_else() {
        let mut view = view_with(flat_tree(20, |i| 100 + u64::from(i), |_| 1));
        let x = view.tree_viewport_rect.left + 60.0;
        let y = view.tree_viewport_rect.top + K_TREE_ROW_HEIGHT * 2.5;
        view.on_mouse_move(x, y);
        assert!(view.on_lbutton_down(x, y));
        let chosen = view.selected_path();
        // The new sizes reverse the order, and no frame has shown it yet.
        view.set_tree(Some(flat_tree(20, |i| 100 - u64::from(i), |_| 1)));
        view.on_lbutton_down(x, y);
        assert_eq!(view.selected_path(), chosen);
        // Once shown, another file is there: the second click must not open it.
        view.rebuild_visible_tree_rows();
        assert!(!view.on_lbutton_dblclk(x, y));
    }

    #[test]
    fn the_other_small_items_tile_stands_for_no_single_item() {
        let mut view = view_with(flat_tree(
            3000,
            |i| if i == 0 { 100_000_000 } else { 1 },
            |_| 1,
        ));
        bake(&mut view);
        let tile = *view
            .treemap
            .leaf_tiles()
            .iter()
            .find(|t| t.is_aggregated)
            .expect("thousands of tiny files share one tile");
        let hit = TreemapHitResult {
            hit: true,
            tile_index: view
                .treemap
                .leaf_tiles()
                .iter()
                .position(|t| t.is_aggregated)
                .unwrap() as u32,
            node_idx: tile.node_idx,
            is_aggregated: true,
            ..Default::default()
        };
        view.hovered_hit = hit;
        assert_eq!(view.hovered_tile_bytes(), tile.bytes);
        assert!(tile.bytes < 3000);
        view.select_tile(&hit);
        assert_eq!(view.selected_path(), "");
        assert!(view.selected_item().is_none());
    }

    #[test]
    fn tree_columns_sort_by_the_bytes_they_show() {
        // Logical and allocated sizes run in opposite directions.
        let tree = flat_tree(5, |i| 100 + u64::from(i), |i| 4096 * (5 - u64::from(i)));
        let mut view = view_with(tree);
        let mut first_file = |col, use_allocated| {
            view.sort_col = col;
            view.sort_asc = false;
            view.use_allocated = use_allocated;
            view.rebuild_visible_tree_rows();
            let node = view.visible_rows[1].node_idx;
            view.tree().unwrap().name_of(node).to_owned()
        };
        assert_eq!(first_file(TreeSortColumn::Size, true), "f0004.bin");
        assert_eq!(first_file(TreeSortColumn::OnDisk, false), "f0000.bin");
        assert_eq!(
            first_file(TreeSortColumn::PercentOfParent, true),
            "f0000.bin"
        );
        assert_eq!(
            first_file(TreeSortColumn::PercentOfParent, false),
            "f0004.bin"
        );
    }
}
