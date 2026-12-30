//! Windows 11 Fluent 2 right-side Details & Live Preview inspector pane
//! (`ExplorerInspectorPane.*`).

use ff_protocol::ui_protocol::FolderAggregateStatus;
use ff_protocol::windows_path::windows_path_equal;
use ff_ui_core::explorer_types::{ExplorerFileItem, InspectorPaneMode};

use super::engine_client::{AllocationCoverage, FolderAggregateDelivery};
use ff_ui_core::seams::uia_identity::uia_hash_str;
use ff_ui_core::ui_theme::{ColorF, RectF, UiTheme};
use ff_ui_win32::d2d_renderer::{D2DRenderer, TextStyle};
use ff_ui_win32::ui_style::{fill_rounded_rect, to_d2d_color, to_d2d_rect};
use ff_ui_win32::uia_bridge::UiaNodeMutationKind;
use ff_ui_win32::util::to_wide;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_INTERPOLATION_MODE_LINEAR, ID2D1Bitmap1, ID2D1Brush,
    ID2D1DeviceContext,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_ENCRYPTED,
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
};
use windows_core::Interface;

use crate::shell_bridge::{BridgePreviewKind, BridgePreviewResult, BridgePreviewState};

use super::helpers::{
    UIA_CONTROL_BUTTON, UIA_CONTROL_PANE, UIA_CONTROL_TEXT, UiaSurfaceNodeDesc, fit_rect,
    format_filetime, format_size, format_with_commas, resolve_effective_theme,
};
use super::icon_cache::{IconCache, K_FOLDER_ICON_KEY, icon_key_for_extension};
use super::thumbnail_cache::{ContentRevision, ThumbnailCache};

const K_HEADER_HEIGHT: f32 = 46.0;
const K_SCROLLBAR_HIT_WIDTH: f32 = 14.0;
const K_GLYPH_FOLDER: &str = "\u{E8B7}";
const K_GLYPH_FILE: &str = "\u{E8A5}";
const K_GLYPH_CLOSE: &str = "\u{E8BB}";
const K_GLYPH_CLOUD: &str = "\u{E753}";
const K_GLYPH_COPY: &str = "\u{E8C8}";
const K_GLYPH_CHECK: &str = "\u{E73E}";

#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct InspectorCallbacks {
    pub on_set_mode: Option<Box<dyn Fn(InspectorPaneMode)>>,
    pub on_close: Option<Box<dyn Fn()>>,
    pub on_open_item: Option<Box<dyn Fn(&str)>>,
    pub on_copy_path: Option<Box<dyn Fn(&str)>>,
    pub on_properties: Option<Box<dyn Fn(&[String])>>,
    pub on_open_disk_map: Option<Box<dyn Fn(&str)>>,
    pub on_navigate_location: Option<Box<dyn Fn(&str)>>,
    pub on_quick_look: Option<Box<dyn Fn(&str)>>,
    pub on_delete_items: Option<Box<dyn Fn(&[String])>>,
    pub on_copy_text: Option<Box<dyn Fn(&str)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HitKind {
    #[default]
    None,
    HeaderDetails,
    HeaderPreview,
    HeaderClose,
    ActionOpen,
    ActionCopyPath,
    ActionProperties,
    ActionDiskMap,
    ActionDelete,
    ActionQuickLook,
    ActionSwitchToDetails,
    PropertyCopy,
    LocationNavigate,
    LocationCopyBadge,
}

#[derive(Debug, Clone)]
struct BodyHitTarget {
    kind: HitKind,
    content_rect: RectF,
    payload: String,
}

#[derive(Debug, Clone, Copy, Default)]
struct HeaderLayout {
    segment_track: RectF,
    details_tab: RectF,
    preview_tab: RectF,
    close_button: RectF,
    viewport_rect: RectF,
}

#[derive(Debug, Clone, Copy, Default)]
struct ScrollbarLayout {
    visible: bool,
    track_rect: RectF,
    thumb_rect: RectF,
    max_scroll: f32,
}

fn point_in_rect(r: RectF, x: f32, y: f32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn count_label(count: u64, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{} {noun}{plural}", format_with_commas(count))
}

/// Height the preview image takes below `top`, and where the image goes in it: over the full
/// width unless that makes it too tall, and always with its own proportions.
fn preview_image_layout(
    left: f32,
    top: f32,
    width: f32,
    image_width: f32,
    image_height: f32,
) -> (f32, RectF) {
    let height = (width * image_height / image_width).clamp(64.0, 360.0);
    let area = RectF::new(left, top, left + width, top + height);
    (height, fit_rect(area, image_width, image_height))
}

fn draw_clipped(
    ctx: &ID2D1DeviceContext,
    renderer: &mut D2DRenderer,
    fmt: &IDWriteTextFormat,
    text: &str,
    rect: RectF,
    color: ColorF,
) {
    if text.is_empty() || rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let Some(solid) = renderer.solid_brush(to_d2d_color(color)) else {
        return;
    };
    let Ok(brush) = solid.cast::<ID2D1Brush>() else {
        return;
    };
    let wide = to_wide(text);
    // SAFETY: Valid COM objects and bounded `wide` slice.
    unsafe {
        ctx.DrawText(
            &wide,
            fmt,
            &to_d2d_rect(rect),
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

fn fill_solid_rect(
    ctx: &ID2D1DeviceContext,
    renderer: &mut D2DRenderer,
    rect: RectF,
    color: ColorF,
) {
    if let Some(solid) = renderer.solid_brush(to_d2d_color(color))
        && let Ok(brush) = solid.cast::<ID2D1Brush>()
    {
        // SAFETY: Filling bounded rectangle with cached brush.
        unsafe {
            ctx.FillRectangle(&to_d2d_rect(rect), &brush);
        }
    }
}

fn fill_round_rect(
    ctx: &ID2D1DeviceContext,
    renderer: &mut D2DRenderer,
    rect: RectF,
    radius: f32,
    color: ColorF,
) {
    if let Some(solid) = renderer.solid_brush(to_d2d_color(color))
        && let Ok(brush) = solid.cast::<ID2D1Brush>()
    {
        fill_rounded_rect(ctx, to_d2d_rect(rect), &brush, radius);
    }
}

/// Explicit aggregate settlement state for the inspector's current folder target (G1/G2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorFolderAggregateState {
    Pending,
    Resolved {
        item_count: u64,
        logical_size_bytes: u64,
        allocated_size_bytes: u64,
        allocation_coverage: AllocationCoverage,
        incomplete: bool,
    },
    Unavailable,
}

/// Lightweight summary for multi-item selection so the inspector never clones
/// tens of thousands of `ExplorerFileItem` rows on select-all (R3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InspectorMultiSelectionSummary {
    pub total_count: usize,
    pub file_count: usize,
    pub folder_count: usize,
    pub total_file_bytes: u64,
}

pub struct ExplorerInspectorPane {
    pub callbacks: InspectorCallbacks,
    items: Vec<ExplorerFileItem>,
    multi_selection: Option<InspectorMultiSelectionSummary>,
    folder_summary_title: String,
    folder_summary_path: String,
    folder_item_count: usize,
    folder_summary_total_bytes: u64,
    folder_summary_total_bytes_known: bool,
    folder_agg_state: InspectorFolderAggregateState,
    preview_result: Option<BridgePreviewResult>,
    preview_result_seq: u64,
    preview_bitmap: Option<ID2D1Bitmap1>,
    preview_bitmap_ctx_ptr: usize,
    preview_bitmap_generation: u64,
    mode: InspectorPaneMode,
    details_scroll_y: f32,
    preview_scroll_y: f32,
    details_content_height: f32,
    preview_content_height: f32,
    dragging_scrollbar: bool,
    drag_grab_offset_y: f32,
    hovered_header: HitKind,
    hovered_body_idx: Option<usize>,
    copied_payload: Option<String>,
    body_targets: Vec<BodyHitTarget>,
    last_bounds: RectF,
}

impl Default for ExplorerInspectorPane {
    fn default() -> Self {
        Self::new()
    }
}

impl ExplorerInspectorPane {
    #[must_use]
    pub fn new() -> Self {
        Self {
            callbacks: InspectorCallbacks::default(),
            items: Vec::new(),
            multi_selection: None,
            folder_summary_title: String::new(),
            folder_summary_path: String::new(),
            folder_item_count: 0,
            folder_summary_total_bytes: 0,
            folder_summary_total_bytes_known: false,
            folder_agg_state: InspectorFolderAggregateState::Pending,
            preview_result: None,
            preview_result_seq: 0,
            preview_bitmap: None,
            preview_bitmap_ctx_ptr: 0,
            preview_bitmap_generation: 0,
            mode: InspectorPaneMode::None,
            details_scroll_y: 0.0,
            preview_scroll_y: 0.0,
            details_content_height: 0.0,
            preview_content_height: 0.0,
            dragging_scrollbar: false,
            drag_grab_offset_y: 0.0,
            hovered_header: HitKind::None,
            hovered_body_idx: None,
            copied_payload: None,
            body_targets: Vec::new(),
            last_bounds: RectF::default(),
        }
    }

    pub fn set_selection(
        &mut self,
        items: Vec<ExplorerFileItem>,
        folder_summary_title: &str,
        folder_item_count: usize,
        folder_summary_total_bytes: u64,
        folder_summary_total_bytes_known: bool,
        folder_summary_path: &str,
    ) {
        if items.len() > 1 {
            let folder_count = items.iter().filter(|i| i.is_directory).count();
            let file_count = items.len() - folder_count;
            let total_file_bytes: u64 = items
                .iter()
                .filter(|i| !i.is_directory)
                .map(|i| i.size_bytes)
                .sum();
            self.set_selection_summary(
                None,
                Some(InspectorMultiSelectionSummary {
                    total_count: items.len(),
                    file_count,
                    folder_count,
                    total_file_bytes,
                }),
                folder_summary_title,
                folder_item_count,
                folder_summary_total_bytes,
                folder_summary_total_bytes_known,
                folder_summary_path,
            );
            // Retain paths only when callers explicitly supplied full `items` directly.
            self.items = items;
            return;
        }
        let single = items.into_iter().next();
        self.set_selection_summary(
            single,
            None,
            folder_summary_title,
            folder_item_count,
            folder_summary_total_bytes,
            folder_summary_total_bytes_known,
            folder_summary_path,
        );
    }

    /// Updates inspector selection with O(1) cost for multi-selection (no full-row clones).
    #[allow(clippy::too_many_arguments)]
    pub fn set_selection_summary(
        &mut self,
        single_item: Option<ExplorerFileItem>,
        multi_selection: Option<InspectorMultiSelectionSummary>,
        folder_summary_title: &str,
        folder_item_count: usize,
        folder_summary_total_bytes: u64,
        folder_summary_total_bytes_known: bool,
        folder_summary_path: &str,
    ) {
        let prev_primary = (self.multi_selection.is_none() && self.items.len() == 1).then(|| {
            (
                self.items[0].full_path.clone(),
                ContentRevision::from_item(&self.items[0]),
            )
        });
        let next_primary = if multi_selection.is_none() {
            single_item
                .as_ref()
                .map(|i| (i.full_path.clone(), ContentRevision::from_item(i)))
        } else {
            None
        };
        let primary_changed = match (&prev_primary, &next_primary) {
            (Some((a, ra)), Some((b, rb))) => !windows_path_equal(a, b) || ra != rb,
            (None, None) => false,
            _ => true,
        };
        let summary_path_changed =
            !windows_path_equal(&self.folder_summary_path, folder_summary_path);
        let prev_was_empty = self.multi_selection.is_none() && self.items.is_empty();
        let next_is_empty = multi_selection.is_none() && single_item.is_none();

        self.items.clear();
        if let Some(item) = single_item {
            self.items.push(item);
        }
        let prev_multi_selection = std::mem::replace(&mut self.multi_selection, multi_selection);
        self.folder_summary_title = folder_summary_title.to_owned();
        self.folder_item_count = folder_item_count;
        self.folder_summary_total_bytes = folder_summary_total_bytes;
        self.folder_summary_total_bytes_known = folder_summary_total_bytes_known;
        self.folder_summary_path = folder_summary_path.to_owned();
        if primary_changed
            || prev_was_empty != next_is_empty
            || (next_is_empty && summary_path_changed)
        {
            self.folder_agg_state = InspectorFolderAggregateState::Pending;
        }
        if primary_changed || self.multi_selection.is_some() || self.items.len() != 1 {
            self.preview_result = None;
            self.preview_bitmap = None;
            self.preview_bitmap_generation = 0;
            self.preview_scroll_y = 0.0;
        }
        if primary_changed
            || prev_was_empty != next_is_empty
            || prev_multi_selection != self.multi_selection
            || (next_is_empty && summary_path_changed)
        {
            self.details_scroll_y = 0.0;
        }
        self.hovered_body_idx = None;
        self.copied_payload = None;
    }

    #[cfg(test)]
    pub fn shows_an_item(&self) -> bool {
        !self.items.is_empty()
    }

    #[must_use]
    pub const fn multi_selection_summary(&self) -> Option<InspectorMultiSelectionSummary> {
        self.multi_selection
    }

    #[must_use]
    pub const fn retained_item_count(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn has_preview_result(&self) -> bool {
        self.preview_result.is_some()
    }

    #[must_use]
    pub fn preview_result(&self) -> Option<&BridgePreviewResult> {
        self.preview_result.as_ref()
    }

    pub fn reset_folder_aggregate_pending(&mut self) {
        self.folder_agg_state = InspectorFolderAggregateState::Pending;
    }

    #[must_use]
    pub const fn folder_aggregate_state(&self) -> InspectorFolderAggregateState {
        self.folder_agg_state
    }

    fn matches_folder_target(&self, folder_path: &str) -> bool {
        if self.multi_selection.is_some() {
            return false;
        }
        let matches_single = self.items.len() == 1
            && self.items[0].is_directory
            && windows_path_equal(&self.items[0].full_path, folder_path);
        let matches_current = self.items.is_empty()
            && !self.folder_summary_path.is_empty()
            && windows_path_equal(&self.folder_summary_path, folder_path);
        matches_single || matches_current
    }

    pub fn set_folder_aggregate_unavailable(&mut self, folder_path: &str) {
        if self.matches_folder_target(folder_path) {
            self.folder_agg_state = InspectorFolderAggregateState::Unavailable;
        }
    }

    pub fn apply_folder_aggregate(
        &mut self,
        folder_path: &str,
        delivery: FolderAggregateDelivery,
    ) -> bool {
        if !self.matches_folder_target(folder_path) {
            return false;
        }
        self.folder_agg_state = match delivery.status {
            FolderAggregateStatus::Resolved => InspectorFolderAggregateState::Resolved {
                item_count: delivery.item_count,
                logical_size_bytes: delivery.logical_size_bytes,
                allocated_size_bytes: delivery.allocated_size_bytes,
                allocation_coverage: delivery.allocation_coverage,
                incomplete: false,
            },
            FolderAggregateStatus::Incomplete => InspectorFolderAggregateState::Resolved {
                item_count: delivery.item_count,
                logical_size_bytes: delivery.logical_size_bytes,
                allocated_size_bytes: delivery.allocated_size_bytes,
                allocation_coverage: delivery.allocation_coverage,
                incomplete: true,
            },
            FolderAggregateStatus::NotFound | FolderAggregateStatus::Pending => {
                InspectorFolderAggregateState::Unavailable
            }
        };
        true
    }

    #[must_use]
    pub fn format_folder_size_display(&self) -> String {
        match self.folder_agg_state {
            InspectorFolderAggregateState::Resolved {
                item_count,
                logical_size_bytes,
                incomplete,
                ..
            } => {
                if incomplete {
                    format!(
                        "{} ({} items, incomplete)",
                        format_size(logical_size_bytes),
                        format_with_commas(item_count)
                    )
                } else {
                    format!(
                        "{} ({} items)",
                        format_size(logical_size_bytes),
                        format_with_commas(item_count)
                    )
                }
            }
            InspectorFolderAggregateState::Unavailable => "Unavailable".to_owned(),
            InspectorFolderAggregateState::Pending => {
                if self.items.len() == 1
                    && self.items[0].is_directory
                    && self.items[0].folder_size_known
                {
                    format_size(self.items[0].folder_size_bytes)
                } else {
                    "Calculating...".to_owned()
                }
            }
        }
    }

    #[must_use]
    pub fn format_folder_allocated_display(&self) -> Option<String> {
        match self.folder_agg_state {
            InspectorFolderAggregateState::Resolved {
                allocated_size_bytes,
                allocation_coverage,
                ..
            } => match allocation_coverage {
                AllocationCoverage::Complete { .. } => Some(format_size(allocated_size_bytes)),
                AllocationCoverage::Partial {
                    known_count,
                    total_count,
                } => Some(format!(
                    "{} (partial, {}/{} known)",
                    format_size(allocated_size_bytes),
                    format_with_commas(known_count),
                    format_with_commas(total_count)
                )),
                AllocationCoverage::Unknown => Some("Unknown".to_owned()),
            },
            InspectorFolderAggregateState::Unavailable => Some("Unavailable".to_owned()),
            InspectorFolderAggregateState::Pending => None,
        }
    }

    pub fn set_preview_result(&mut self, result: BridgePreviewResult) {
        self.preview_bitmap = None;
        self.preview_bitmap_generation = 0;
        self.preview_scroll_y = 0.0;
        self.preview_result_seq = self.preview_result_seq.wrapping_add(1).max(1);
        self.preview_result = Some(result);
    }

    pub fn clear_preview_bitmap(&mut self) {
        self.preview_bitmap = None;
        self.preview_bitmap_ctx_ptr = 0;
        self.preview_bitmap_generation = 0;
    }

    #[must_use]
    pub const fn is_dragging_scrollbar(&self) -> bool {
        self.dragging_scrollbar
    }

    #[must_use]
    pub fn wants_hand_cursor(&self) -> bool {
        self.hovered_header != HitKind::None || self.hovered_body_idx.is_some()
    }

    fn compute_header_layout(&self, bounds: RectF) -> HeaderLayout {
        let header_rect = RectF::new(
            bounds.left,
            bounds.top,
            bounds.right,
            (bounds.top + K_HEADER_HEIGHT).min(bounds.bottom),
        );
        let close_w = 28.0;
        let close_button = RectF::new(
            (header_rect.right - 12.0 - close_w).max(header_rect.left),
            header_rect.top + 9.0,
            header_rect.right - 12.0,
            header_rect.top + 37.0,
        );
        let track_left = header_rect.left + 12.0;
        let track_right = (close_button.left - 10.0).max(track_left + 100.0);
        let segment_track = RectF::new(
            track_left,
            header_rect.top + 8.0,
            track_right,
            header_rect.top + 38.0,
        );
        let mid = (track_left + track_right) * 0.5;
        let details_tab = RectF::new(
            track_left + 2.0,
            segment_track.top + 2.0,
            mid - 1.0,
            segment_track.bottom - 2.0,
        );
        let preview_tab = RectF::new(
            mid + 1.0,
            segment_track.top + 2.0,
            track_right - 2.0,
            segment_track.bottom - 2.0,
        );
        let viewport_rect =
            RectF::new(bounds.left, header_rect.bottom, bounds.right, bounds.bottom);
        HeaderLayout {
            segment_track,
            details_tab,
            preview_tab,
            close_button,
            viewport_rect,
        }
    }

    fn active_scroll_y(&self, mode: InspectorPaneMode) -> f32 {
        match mode {
            InspectorPaneMode::Preview => self.preview_scroll_y,
            _ => self.details_scroll_y,
        }
    }

    fn active_scroll_y_mut(&mut self, mode: InspectorPaneMode) -> &mut f32 {
        match mode {
            InspectorPaneMode::Preview => &mut self.preview_scroll_y,
            _ => &mut self.details_scroll_y,
        }
    }

    fn active_content_height(&self, mode: InspectorPaneMode) -> f32 {
        match mode {
            InspectorPaneMode::Preview => self.preview_content_height,
            _ => self.details_content_height,
        }
    }

    fn compute_scrollbar(&self, viewport: RectF, scroll_y: f32, content_h: f32) -> ScrollbarLayout {
        let view_h = viewport.height().max(1.0);
        let max_scroll = (content_h - view_h).max(0.0);
        if max_scroll <= 0.5 || view_h <= 12.0 {
            return ScrollbarLayout::default();
        }
        let track_rect = RectF::new(
            (viewport.right - K_SCROLLBAR_HIT_WIDTH).max(viewport.left),
            viewport.top + 4.0,
            viewport.right - 2.0,
            viewport.bottom - 4.0,
        );
        let track_h = track_rect.height().max(1.0);
        let thumb_h = (track_h * (view_h / content_h.max(view_h)))
            .max(28.0)
            .min(track_h);
        let travel = (track_h - thumb_h).max(1.0);
        let top = track_rect.top + (scroll_y / max_scroll).clamp(0.0, 1.0) * travel;
        let thumb_rect = RectF::new(
            track_rect.right - 6.0,
            top,
            track_rect.right - 2.0,
            top + thumb_h,
        );
        ScrollbarLayout {
            visible: true,
            track_rect,
            thumb_rect,
            max_scroll,
        }
    }

    fn ensure_preview_bitmap(&mut self, ctx: &ID2D1DeviceContext) {
        let ctx_ptr = ctx.as_raw() as usize;
        if self.preview_bitmap_ctx_ptr != ctx_ptr {
            self.preview_bitmap = None;
            self.preview_bitmap_ctx_ptr = ctx_ptr;
            self.preview_bitmap_generation = 0;
        }
        let Some(res) = self.preview_result.as_ref() else {
            self.preview_bitmap = None;
            return;
        };
        if res.kind != BridgePreviewKind::Image
            || res.width == 0
            || res.height == 0
            || res.pixels_bgra.is_empty()
        {
            self.preview_bitmap = None;
            return;
        }
        if self.preview_bitmap.is_some()
            && self.preview_bitmap_generation == self.preview_result_seq
        {
            return;
        }
        let stride = res.width.saturating_mul(4);
        if res.pixels_bgra.len() < (stride as usize).saturating_mul(res.height as usize) {
            return;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        // SAFETY: `pixels_bgra` length was verified >= `stride * height`.
        if let Ok(bmp) = unsafe {
            ctx.CreateBitmap(
                D2D_SIZE_U {
                    width: res.width,
                    height: res.height,
                },
                Some(res.pixels_bgra.as_ptr().cast()),
                stride,
                &props,
            )
        } {
            self.preview_bitmap = Some(bmp);
            self.preview_bitmap_generation = self.preview_result_seq;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        base_theme: &UiTheme,
        bounds: RectF,
        mode: InspectorPaneMode,
        icon_cache: Option<&mut IconCache>,
        thumbnail_cache: Option<&mut ThumbnailCache>,
    ) {
        self.mode = mode;
        self.last_bounds = bounds;
        if mode == InspectorPaneMode::None || bounds.width() <= 8.0 || bounds.height() <= 8.0 {
            return;
        }
        let theme = resolve_effective_theme(base_theme);

        fill_solid_rect(ctx, renderer, bounds, theme.surface);
        fill_solid_rect(
            ctx,
            renderer,
            RectF::new(bounds.left, bounds.top, bounds.left + 1.0, bounds.bottom),
            theme.divider_subtle,
        );

        let header = self.compute_header_layout(bounds);
        self.render_header(ctx, renderer, &theme, header, mode);

        self.body_targets.clear();
        // SAFETY: Clipping scrolled inspector pane body.
        unsafe {
            ctx.PushAxisAlignedClip(
                &to_d2d_rect(header.viewport_rect),
                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
        }

        match mode {
            InspectorPaneMode::Details => {
                self.render_details_body(
                    ctx,
                    renderer,
                    &theme,
                    header.viewport_rect,
                    icon_cache,
                    thumbnail_cache,
                );
            }
            InspectorPaneMode::Preview => {
                self.render_preview_body(
                    ctx,
                    renderer,
                    &theme,
                    header.viewport_rect,
                    icon_cache,
                    thumbnail_cache,
                );
            }
            InspectorPaneMode::None => {}
        }

        // SAFETY: Popping inspector body clip.
        unsafe {
            ctx.PopAxisAlignedClip();
        }

        let sb = self.compute_scrollbar(
            header.viewport_rect,
            self.active_scroll_y(mode),
            self.active_content_height(mode),
        );
        if sb.visible {
            let mut tc = theme.text_tertiary;
            tc.a = 0.45;
            fill_round_rect(ctx, renderer, sb.thumb_rect, 2.0, tc);
        }
    }

    fn render_header(
        &self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        layout: HeaderLayout,
        mode: InspectorPaneMode,
    ) {
        fill_round_rect(ctx, renderer, layout.segment_track, 7.0, theme.control_fill);
        let (Some(cap_fmt), Some(glyph_fmt)) = (
            renderer.get_text_format(TextStyle::Caption).cloned(),
            renderer.get_text_format(TextStyle::Icon16).cloned(),
        ) else {
            return;
        };

        for (rect, label, active, kind) in [
            (
                layout.details_tab,
                "Details",
                mode == InspectorPaneMode::Details,
                HitKind::HeaderDetails,
            ),
            (
                layout.preview_tab,
                "Preview",
                mode == InspectorPaneMode::Preview,
                HitKind::HeaderPreview,
            ),
        ] {
            if active {
                fill_round_rect(ctx, renderer, rect, 5.0, theme.selection_fill);
            } else if self.hovered_header == kind {
                fill_round_rect(ctx, renderer, rect, 5.0, theme.control_hover);
            }
            // SAFETY: Temporarily centering segmented tab text.
            unsafe {
                let _ = cap_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            }
            draw_clipped(
                ctx,
                renderer,
                &cap_fmt,
                label,
                RectF::new(rect.left, rect.top + 5.0, rect.right, rect.bottom),
                if active {
                    theme.text
                } else {
                    theme.text_secondary
                },
            );
            // SAFETY: Restoring leading alignment.
            unsafe {
                let _ = cap_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            }
        }

        if self.hovered_header == HitKind::HeaderClose {
            fill_round_rect(ctx, renderer, layout.close_button, 5.0, theme.control_hover);
        }
        draw_clipped(
            ctx,
            renderer,
            &glyph_fmt,
            K_GLYPH_CLOSE,
            RectF::new(
                layout.close_button.left + 7.0,
                layout.close_button.top + 6.0,
                layout.close_button.right,
                layout.close_button.bottom,
            ),
            theme.text_secondary,
        );
    }

    fn render_details_body(
        &mut self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        viewport: RectF,
        icon_cache: Option<&mut IconCache>,
        thumbnail_cache: Option<&mut ThumbnailCache>,
    ) {
        let (Some(title_fmt), Some(body_fmt), Some(cap_fmt), Some(glyph_fmt)) = (
            renderer.get_text_format(TextStyle::Subtitle).cloned(),
            renderer.get_text_format(TextStyle::Body).cloned(),
            renderer.get_text_format(TextStyle::Caption).cloned(),
            renderer.get_text_format(TextStyle::Icon16).cloned(),
        ) else {
            return;
        };

        let left = viewport.left + 16.0;
        let width = (viewport.width() - 32.0).max(160.0);
        let right = left + width;
        let mut y = viewport.top + 14.0 - self.details_scroll_y;
        let base_y = viewport.top - self.details_scroll_y;

        if self.multi_selection.is_none() && self.items.is_empty() {
            let title = if self.folder_summary_title.is_empty() {
                "Folder Details".to_owned()
            } else {
                self.folder_summary_title.clone()
            };
            draw_clipped(
                ctx,
                renderer,
                &title_fmt,
                &title,
                RectF::new(left, y, right, y + 28.0),
                theme.text,
            );
            y += 34.0;
            if self.folder_summary_path.is_empty() {
                draw_clipped(
                    ctx,
                    renderer,
                    &body_fmt,
                    "Select an item to see its details.",
                    RectF::new(left, y, right, y + 22.0),
                    theme.text_secondary,
                );
                self.details_content_height = (y + 26.0 - base_y) + 20.0;
                return;
            }
            let count_text = match self.folder_agg_state {
                InspectorFolderAggregateState::Resolved {
                    item_count,
                    incomplete: false,
                    ..
                } => count_label(item_count, "item"),
                InspectorFolderAggregateState::Resolved {
                    item_count,
                    incomplete: true,
                    ..
                } => format!("{} (incomplete)", count_label(item_count, "item")),
                InspectorFolderAggregateState::Unavailable => {
                    count_label(self.folder_item_count as u64, "direct item")
                }
                InspectorFolderAggregateState::Pending => {
                    count_label(self.folder_item_count as u64, "item")
                }
            };
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                &count_text,
                RectF::new(left, y, right, y + 22.0),
                theme.text_secondary,
            );
            y += 26.0;
            let total_size_line = match self.folder_agg_state {
                InspectorFolderAggregateState::Resolved {
                    logical_size_bytes,
                    incomplete,
                    ..
                } => {
                    if incomplete {
                        Some(format!(
                            "Total size: {} (incomplete)",
                            format_size(logical_size_bytes)
                        ))
                    } else {
                        Some(format!("Total size: {}", format_size(logical_size_bytes)))
                    }
                }
                InspectorFolderAggregateState::Unavailable => {
                    Some("Total size: Unavailable".to_owned())
                }
                InspectorFolderAggregateState::Pending => {
                    if self.folder_summary_total_bytes_known {
                        Some(format!(
                            "Total size: {}",
                            format_size(self.folder_summary_total_bytes)
                        ))
                    } else {
                        Some("Total size: Calculating...".to_owned())
                    }
                }
            };
            if let Some(line) = total_size_line {
                draw_clipped(
                    ctx,
                    renderer,
                    &body_fmt,
                    &line,
                    RectF::new(left, y, right, y + 22.0),
                    theme.text_secondary,
                );
                y += 28.0;
            }
            if let Some(alloc_disp) = self.format_folder_allocated_display() {
                draw_clipped(
                    ctx,
                    renderer,
                    &body_fmt,
                    &format!("Size on disk: {alloc_disp}"),
                    RectF::new(left, y, right, y + 22.0),
                    theme.text_secondary,
                );
                y += 26.0;
            }
            if !self.folder_summary_path.is_empty() {
                let dm_rect = RectF::new(left, y + 4.0, (left + 132.0).min(right), y + 34.0);
                fill_round_rect(ctx, renderer, dm_rect, 6.0, theme.control_fill);
                draw_clipped(
                    ctx,
                    renderer,
                    &cap_fmt,
                    "Open in Disk Map",
                    RectF::new(
                        dm_rect.left + 10.0,
                        dm_rect.top + 8.0,
                        dm_rect.right - 8.0,
                        dm_rect.bottom,
                    ),
                    theme.text,
                );
                self.body_targets.push(BodyHitTarget {
                    kind: HitKind::ActionDiskMap,
                    content_rect: RectF::new(
                        dm_rect.left - viewport.left,
                        dm_rect.top - base_y,
                        dm_rect.right - viewport.left,
                        dm_rect.bottom - base_y,
                    ),
                    payload: self.folder_summary_path.clone(),
                });
                y += 44.0;
            }
            self.details_content_height = (y - base_y) + 20.0;
            return;
        }

        if let Some(multi) = self.multi_selection {
            let folder_count = multi.folder_count;
            let file_count = multi.file_count;
            let total_bytes = multi.total_file_bytes;
            draw_clipped(
                ctx,
                renderer,
                &title_fmt,
                &format!("{} items selected", multi.total_count),
                RectF::new(left, y, right, y + 28.0),
                theme.text,
            );
            y += 34.0;
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                &format!("{file_count} files, {folder_count} folders"),
                RectF::new(left, y, right, y + 22.0),
                theme.text_secondary,
            );
            y += 24.0;
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                &format!("Combined file size: {}", format_size(total_bytes)),
                RectF::new(left, y, right, y + 22.0),
                theme.text_secondary,
            );
            y += 32.0;

            let prop_r = RectF::new(left, y, (left + 96.0).min(right), y + 30.0);
            let del_r = RectF::new(
                prop_r.right + 8.0,
                y,
                (prop_r.right + 90.0).min(right),
                y + 30.0,
            );
            for (r, kind, label) in [
                (prop_r, HitKind::ActionProperties, "Properties"),
                (del_r, HitKind::ActionDelete, "Delete"),
            ] {
                fill_round_rect(ctx, renderer, r, 6.0, theme.control_fill);
                draw_clipped(
                    ctx,
                    renderer,
                    &cap_fmt,
                    label,
                    RectF::new(r.left + 10.0, r.top + 7.0, r.right - 6.0, r.bottom),
                    theme.text,
                );
                self.body_targets.push(BodyHitTarget {
                    kind,
                    content_rect: RectF::new(
                        r.left - viewport.left,
                        r.top - base_y,
                        r.right - viewport.left,
                        r.bottom - base_y,
                    ),
                    payload: String::new(),
                });
            }
            self.details_content_height = (y + 44.0 - base_y).max(0.0);
            return;
        }

        // Single selected item
        let item = self.items[0].clone();
        let hero_rect = RectF::new(left, y, right, y + 148.0);
        fill_round_rect(ctx, renderer, hero_rect, 8.0, theme.card_fill);
        let mut drew_hero = false;
        let thumb_box = RectF::new(
            hero_rect.left + (hero_rect.width() - 120.0).max(0.0) * 0.5,
            hero_rect.top + 14.0,
            hero_rect.left + (hero_rect.width() - 120.0).max(0.0) * 0.5 + 120.0,
            hero_rect.bottom - 14.0,
        );
        if !item.is_directory
            && !item.is_cloud_placeholder
            && !ff_ui_core::preview_model::is_cloud_placeholder_attributes(item.attributes)
            && let Some(tc) = thumbnail_cache
        {
            let rev = ContentRevision::from_item(&item);
            tc.prefetch_with_revision(&item.full_path, 256, rev);
            if let Some(bmp) = tc.get_with_revision(ctx, &item.full_path, 256, rev) {
                // SAFETY: Drawing cached shell thumbnail bitmap.
                unsafe {
                    let size = bmp.GetSize();
                    ctx.DrawBitmap(
                        &bmp,
                        Some(&to_d2d_rect(fit_rect(thumb_box, size.width, size.height))),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                }
                drew_hero = true;
            }
        }
        if !drew_hero && let Some(ic) = icon_cache {
            let key = if item.is_directory {
                K_FOLDER_ICON_KEY.to_owned()
            } else {
                icon_key_for_extension(&item.extension)
            };
            ic.prefetch(&key);
            if let Some(bmp) = ic.get(ctx, &key) {
                let icon_r = RectF::new(
                    hero_rect.left + hero_rect.width() * 0.5 - 32.0,
                    hero_rect.top + 42.0,
                    hero_rect.left + hero_rect.width() * 0.5 + 32.0,
                    hero_rect.top + 106.0,
                );
                // SAFETY: Drawing cached shell icon bitmap.
                unsafe {
                    ctx.DrawBitmap(
                        &bmp,
                        Some(&to_d2d_rect(icon_r)),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                }
                drew_hero = true;
            }
        }
        if !drew_hero {
            let glyph = if item.is_directory {
                K_GLYPH_FOLDER
            } else {
                K_GLYPH_FILE
            };
            draw_clipped(
                ctx,
                renderer,
                &glyph_fmt,
                glyph,
                RectF::new(
                    hero_rect.left + hero_rect.width() * 0.5 - 14.0,
                    hero_rect.top + 60.0,
                    hero_rect.right,
                    hero_rect.bottom,
                ),
                theme.accent,
            );
        }
        if item.is_cloud_placeholder {
            draw_clipped(
                ctx,
                renderer,
                &cap_fmt,
                K_GLYPH_CLOUD,
                RectF::new(
                    hero_rect.right - 24.0,
                    hero_rect.top + 8.0,
                    hero_rect.right - 6.0,
                    hero_rect.top + 26.0,
                ),
                theme.accent,
            );
        }
        y = hero_rect.bottom + 12.0;

        draw_clipped(
            ctx,
            renderer,
            &title_fmt,
            &item.name,
            RectF::new(left, y, right, y + 26.0),
            theme.text,
        );
        y += 28.0;
        draw_clipped(
            ctx,
            renderer,
            &cap_fmt,
            &item.type_label,
            RectF::new(left, y, right, y + 20.0),
            theme.text_secondary,
        );
        y += 26.0;

        // Action pills
        let mut ax = left;
        let pills = [
            (HitKind::ActionOpen, "Open"),
            (HitKind::ActionCopyPath, "Copy path"),
            (HitKind::ActionProperties, "Properties"),
            (HitKind::ActionQuickLook, "Quick Look"),
        ];
        for (kind, label) in pills {
            let pw = (label.len() as f32) * 7.2 + 20.0;
            if ax + pw > right {
                ax = left;
                y += 34.0;
            }
            let pr = RectF::new(ax, y, ax + pw, y + 28.0);
            fill_round_rect(ctx, renderer, pr, 6.0, theme.control_fill);
            draw_clipped(
                ctx,
                renderer,
                &cap_fmt,
                label,
                RectF::new(pr.left + 10.0, pr.top + 6.0, pr.right - 6.0, pr.bottom),
                theme.text,
            );
            self.body_targets.push(BodyHitTarget {
                kind,
                content_rect: RectF::new(
                    pr.left - viewport.left,
                    pr.top - base_y,
                    pr.right - viewport.left,
                    pr.bottom - base_y,
                ),
                payload: item.full_path.clone(),
            });
            ax += pw + 8.0;
        }
        y += 40.0;

        // Property rows
        let size_val = if item.is_directory {
            self.format_folder_size_display()
        } else {
            format!(
                "{} ({} bytes)",
                format_size(item.size_bytes),
                format_with_commas(item.size_bytes)
            )
        };

        let mut rows: Vec<(&str, String, HitKind)> =
            vec![("Size", size_val, HitKind::PropertyCopy)];
        if item.is_directory {
            if let Some(alloc_disp) = self.format_folder_allocated_display() {
                rows.push(("Size on disk", alloc_disp, HitKind::PropertyCopy));
            }
        } else if item.allocated_size_known {
            rows.push((
                "Size on disk",
                format_size(item.allocated_size_bytes),
                HitKind::PropertyCopy,
            ));
        }
        rows.push((
            "Date modified",
            format_filetime(item.modified_time),
            HitKind::PropertyCopy,
        ));
        if item.created_time > 0 {
            rows.push((
                "Date created",
                format_filetime(item.created_time),
                HitKind::PropertyCopy,
            ));
        }
        if !item.parent_path.is_empty() {
            rows.push((
                "Location",
                item.parent_path.clone(),
                HitKind::LocationNavigate,
            ));
        }

        for (label, value, kind) in rows {
            if value.is_empty() {
                continue;
            }
            let row_top = y;
            let row_bottom = y + 42.0;
            let row_content = RectF::new(
                left - viewport.left,
                row_top - base_y,
                right - viewport.left,
                row_bottom - base_y,
            );
            let is_copied = self
                .copied_payload
                .as_deref()
                .is_some_and(|p| p == value.as_str());

            let row_idx = self.body_targets.len();
            self.body_targets.push(BodyHitTarget {
                kind,
                content_rect: row_content,
                payload: value.clone(),
            });

            let badge_w = if is_copied { 58.0 } else { 50.0 };
            let badge_h = 18.0;
            let badge_rect = RectF::new(right - badge_w, row_top, right, row_top + badge_h);
            let badge_content = RectF::new(
                badge_rect.left - viewport.left,
                badge_rect.top - base_y,
                badge_rect.right - viewport.left,
                badge_rect.bottom - base_y,
            );
            let badge_idx = if kind == HitKind::LocationNavigate {
                let idx = self.body_targets.len();
                self.body_targets.push(BodyHitTarget {
                    kind: HitKind::LocationCopyBadge,
                    content_rect: badge_content,
                    payload: value.clone(),
                });
                Some(idx)
            } else {
                None
            };

            let row_hovered = self.hovered_body_idx == Some(row_idx)
                || (badge_idx.is_some() && self.hovered_body_idx == badge_idx);
            let badge_hovered = badge_idx.is_some() && self.hovered_body_idx == badge_idx;
            if row_hovered {
                fill_round_rect(
                    ctx,
                    renderer,
                    RectF::new(left - 4.0, row_top - 2.0, right + 4.0, row_bottom),
                    4.0,
                    theme.hover_overlay,
                );
            }

            let label_right = if kind == HitKind::LocationNavigate || row_hovered || is_copied {
                (badge_rect.left - 4.0).max(left + 20.0)
            } else {
                right
            };
            draw_clipped(
                ctx,
                renderer,
                &cap_fmt,
                label,
                RectF::new(left, row_top, label_right, row_top + 18.0),
                theme.text_secondary,
            );

            if kind == HitKind::LocationNavigate || row_hovered || is_copied {
                let badge_bg = if is_copied {
                    theme.selection_soft
                } else if badge_hovered {
                    theme.control_hover
                } else {
                    theme.control_fill
                };
                fill_round_rect(ctx, renderer, badge_rect, 3.0, badge_bg);
                let badge_fg = if is_copied {
                    theme.accent
                } else {
                    theme.text_secondary
                };
                let badge_glyph = if is_copied {
                    K_GLYPH_CHECK
                } else {
                    K_GLYPH_COPY
                };
                let badge_text = if is_copied { "Copied" } else { "Copy" };
                draw_clipped(
                    ctx,
                    renderer,
                    &cap_fmt,
                    &format!("{badge_glyph} {badge_text}"),
                    RectF::new(
                        badge_rect.left + 4.0,
                        badge_rect.top + 1.0,
                        badge_rect.right - 2.0,
                        badge_rect.bottom,
                    ),
                    badge_fg,
                );
            }

            let val_rect = RectF::new(left, row_top + 18.0, right, row_top + 38.0);
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                &value,
                val_rect,
                if kind == HitKind::LocationNavigate {
                    theme.accent
                } else {
                    theme.text
                },
            );
            y += 46.0;
        }

        // Attribute badges
        let mut attr_labels: Vec<&'static str> = Vec::new();
        if (item.attributes & FILE_ATTRIBUTE_READONLY.0) != 0 {
            attr_labels.push("Read-only");
        }
        if (item.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            attr_labels.push("Hidden");
        }
        if (item.attributes & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
            attr_labels.push("System");
        }
        if (item.attributes & FILE_ATTRIBUTE_ARCHIVE.0) != 0 {
            attr_labels.push("Archive");
        }
        if (item.attributes & FILE_ATTRIBUTE_COMPRESSED.0) != 0 {
            attr_labels.push("Compressed");
        }
        if (item.attributes & FILE_ATTRIBUTE_ENCRYPTED.0) != 0 {
            attr_labels.push("Encrypted");
        }
        if (item.attributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            attr_labels.push("Reparse");
        }
        if (item.attributes & FILE_ATTRIBUTE_OFFLINE.0) != 0 {
            attr_labels.push("Offline");
        }
        if item.is_cloud_placeholder {
            attr_labels.push("Cloud-only");
        }
        if !attr_labels.is_empty() {
            draw_clipped(
                ctx,
                renderer,
                &cap_fmt,
                "Attributes",
                RectF::new(left, y, right, y + 18.0),
                theme.text_secondary,
            );
            y += 22.0;
            let mut bx = left;
            for badge in attr_labels {
                let bw = (badge.len() as f32) * 7.0 + 16.0;
                if bx + bw > right {
                    bx = left;
                    y += 26.0;
                }
                let br = RectF::new(bx, y, bx + bw, y + 22.0);
                fill_round_rect(ctx, renderer, br, 4.0, theme.card_fill);
                draw_clipped(
                    ctx,
                    renderer,
                    &cap_fmt,
                    badge,
                    RectF::new(br.left + 8.0, br.top + 3.0, br.right - 4.0, br.bottom),
                    theme.text_secondary,
                );
                bx += bw + 6.0;
            }
            y += 32.0;
        }

        self.details_content_height = (y - base_y + 16.0).max(0.0);
    }

    fn render_preview_body(
        &mut self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        viewport: RectF,
        _icon_cache: Option<&mut IconCache>,
        _thumbnail_cache: Option<&mut ThumbnailCache>,
    ) {
        self.ensure_preview_bitmap(ctx);

        let (Some(title_fmt), Some(body_fmt), Some(mono_fmt)) = (
            renderer.get_text_format(TextStyle::Subtitle).cloned(),
            renderer.get_text_format(TextStyle::Body).cloned(),
            renderer.get_text_format(TextStyle::Caption).cloned(),
        ) else {
            return;
        };

        let left = viewport.left + 16.0;
        let width = (viewport.width() - 32.0).max(160.0);
        let right = left + width;
        let base_y = viewport.top - self.preview_scroll_y;
        let mut y = viewport.top + 14.0 - self.preview_scroll_y;

        if self.multi_selection.is_none() && self.items.is_empty() {
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                "Select a file to preview its contents without leaving FastFiles+.",
                RectF::new(left, y, right, y + 48.0),
                theme.text_secondary,
            );
            self.preview_content_height = 80.0;
            return;
        }

        if self.multi_selection.is_some() || self.items.len() > 1 {
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                "Select a single file to preview.",
                RectF::new(left, y, right, y + 48.0),
                theme.text_secondary,
            );
            self.preview_content_height = 80.0;
            return;
        }

        if self.items[0].is_directory {
            draw_clipped(
                ctx,
                renderer,
                &title_fmt,
                &self.items[0].name,
                RectF::new(left, y, right, y + 26.0),
                theme.text,
            );
            y += 30.0;
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                "Preview not available for folders.",
                RectF::new(left, y, right, y + 40.0),
                theme.text_secondary,
            );
            self.preview_content_height = (y + 48.0 - base_y).max(0.0);
            return;
        }

        if self.items[0].is_cloud_placeholder {
            draw_clipped(
                ctx,
                renderer,
                &title_fmt,
                &self.items[0].name,
                RectF::new(left, y, right, y + 26.0),
                theme.text,
            );
            y += 30.0;
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                "Online-only cloud file — not downloaded automatically to preserve bandwidth.",
                RectF::new(left, y, right, y + 56.0),
                theme.text_secondary,
            );
            self.preview_content_height = (y + 64.0 - base_y).max(0.0);
            return;
        }

        let Some(res) = self.preview_result.as_ref() else {
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                "Loading preview...",
                RectF::new(left, y, right, y + 28.0),
                theme.text_secondary,
            );
            self.preview_content_height = 60.0;
            return;
        };

        draw_clipped(
            ctx,
            renderer,
            &title_fmt,
            &self.items[0].name,
            RectF::new(left, y, right, y + 26.0),
            theme.text,
        );
        y += 30.0;

        if res.kind == BridgePreviewKind::Image
            && let Some(bmp) = self.preview_bitmap.as_ref()
            && res.width > 0
            && res.height > 0
        {
            let (draw_h, img_rect) =
                preview_image_layout(left, y, width, res.width as f32, res.height as f32);
            // SAFETY: Drawing decoded BGRA preview bitmap bound to `ctx`.
            unsafe {
                ctx.DrawBitmap(
                    bmp,
                    Some(&to_d2d_rect(img_rect)),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            }
            y += draw_h + 12.0;
            if res.source_width > 0 && res.source_height > 0 {
                let dim = format!("{} × {} px", res.source_width, res.source_height);
                draw_clipped(
                    ctx,
                    renderer,
                    &body_fmt,
                    &dim,
                    RectF::new(left, y, right, y + 22.0),
                    theme.text_secondary,
                );
                y += 26.0;
            }
        } else if res.kind == BridgePreviewKind::Text && !res.text.is_empty() {
            let lines: Vec<&str> = res.text.lines().take(400).collect();
            let box_h = (lines.len() as f32 * 18.0 + 16.0).max(80.0);
            fill_round_rect(
                ctx,
                renderer,
                RectF::new(left, y, right, y + box_h),
                6.0,
                theme.card_fill,
            );
            let mut ly = y + 8.0;
            for line in lines {
                if ly + 18.0 >= viewport.top && ly <= viewport.bottom {
                    draw_clipped(
                        ctx,
                        renderer,
                        &mono_fmt,
                        ff_ui_core::preview_model::drawable_line_part(line),
                        RectF::new(left + 8.0, ly, right - 8.0, ly + 18.0),
                        theme.text,
                    );
                }
                ly += 18.0;
            }
            y = ly + 14.0;
        } else {
            let msg = match res.state {
                BridgePreviewState::CloudPlaceholder => {
                    "Online-only cloud file — not downloaded automatically to preserve bandwidth."
                }
                BridgePreviewState::TooLarge => "File exceeds configured inline preview limit.",
                BridgePreviewState::PermissionDenied => "Access denied while reading file preview.",
                BridgePreviewState::Loading => "Loading preview...",
                BridgePreviewState::Disabled => "Inline preview is disabled in settings.",
                BridgePreviewState::Unsupported
                | BridgePreviewState::Unavailable
                | BridgePreviewState::Ready => "Preview unavailable for this item.",
            };
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                msg,
                RectF::new(left, y, right, y + 60.0),
                theme.text_secondary,
            );
            y += 66.0;
            let switch_r = RectF::new(left, y, (left + 126.0).min(right), y + 30.0);
            fill_round_rect(ctx, renderer, switch_r, 6.0, theme.control_fill);
            draw_clipped(
                ctx,
                renderer,
                &body_fmt,
                "Show Details",
                RectF::new(
                    switch_r.left + 12.0,
                    switch_r.top + 5.0,
                    switch_r.right - 8.0,
                    switch_r.bottom,
                ),
                theme.text,
            );
            self.body_targets.push(BodyHitTarget {
                kind: HitKind::ActionSwitchToDetails,
                content_rect: RectF::new(
                    switch_r.left - viewport.left,
                    switch_r.top - base_y,
                    switch_r.right - viewport.left,
                    switch_r.bottom - base_y,
                ),
                payload: String::new(),
            });
            y += 38.0;
        }

        self.preview_content_height = (y - base_y + 16.0).max(0.0);
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32, bounds: RectF) -> bool {
        let header = self.compute_header_layout(bounds);
        if self.dragging_scrollbar {
            let scroll = self.active_scroll_y(self.mode);
            let sb = self.compute_scrollbar(
                header.viewport_rect,
                scroll,
                self.active_content_height(self.mode),
            );
            if sb.visible {
                let travel = (sb.track_rect.height() - sb.thumb_rect.height()).max(1.0);
                let top = (y - self.drag_grab_offset_y - sb.track_rect.top).clamp(0.0, travel);
                let new_scroll = (top / travel) * sb.max_scroll;
                *self.active_scroll_y_mut(self.mode) = new_scroll;
                return true;
            }
        }

        let prev_header = self.hovered_header;
        let prev_body = self.hovered_body_idx;
        self.hovered_header = if point_in_rect(header.details_tab, x, y) {
            HitKind::HeaderDetails
        } else if point_in_rect(header.preview_tab, x, y) {
            HitKind::HeaderPreview
        } else if point_in_rect(header.close_button, x, y) {
            HitKind::HeaderClose
        } else {
            HitKind::None
        };

        self.hovered_body_idx = if point_in_rect(header.viewport_rect, x, y) {
            let cx = x - header.viewport_rect.left;
            let cy = y - (header.viewport_rect.top - self.active_scroll_y(self.mode));
            // Reverse iteration ensures overlaid targets (e.g. LocationCopyBadge) win over row background.
            self.body_targets
                .iter()
                .rposition(|t| point_in_rect(t.content_rect, cx, cy))
        } else {
            None
        };

        prev_header != self.hovered_header || prev_body != self.hovered_body_idx
    }

    pub fn on_mouse_leave(&mut self) {
        self.hovered_header = HitKind::None;
        self.hovered_body_idx = None;
    }

    pub fn on_lbutton_down(&mut self, x: f32, y: f32, bounds: RectF) -> bool {
        if !point_in_rect(bounds, x, y) {
            return false;
        }
        let header = self.compute_header_layout(bounds);
        if point_in_rect(header.details_tab, x, y) {
            if let Some(cb) = &self.callbacks.on_set_mode {
                cb(InspectorPaneMode::Details);
            }
            return true;
        }
        if point_in_rect(header.preview_tab, x, y) {
            if let Some(cb) = &self.callbacks.on_set_mode {
                cb(InspectorPaneMode::Preview);
            }
            return true;
        }
        if point_in_rect(header.close_button, x, y) {
            if let Some(cb) = &self.callbacks.on_close {
                cb();
            }
            return true;
        }

        let sb = self.compute_scrollbar(
            header.viewport_rect,
            self.active_scroll_y(self.mode),
            self.active_content_height(self.mode),
        );
        if sb.visible && point_in_rect(sb.track_rect, x, y) {
            self.dragging_scrollbar = true;
            self.drag_grab_offset_y = if point_in_rect(sb.thumb_rect, x, y) {
                y - sb.thumb_rect.top
            } else {
                sb.thumb_rect.height() * 0.5
            };
            return true;
        }

        if point_in_rect(header.viewport_rect, x, y) {
            let cx = x - header.viewport_rect.left;
            let cy = y - (header.viewport_rect.top - self.active_scroll_y(self.mode));
            // Reverse iteration ensures overlaid targets (e.g. LocationCopyBadge) win over row background.
            if let Some(target) = self
                .body_targets
                .iter()
                .rev()
                .find(|t| point_in_rect(t.content_rect, cx, cy))
                .cloned()
            {
                match target.kind {
                    HitKind::ActionOpen => {
                        if let Some(cb) = &self.callbacks.on_open_item {
                            cb(&target.payload);
                        }
                    }
                    HitKind::ActionCopyPath => {
                        if let Some(cb) = &self.callbacks.on_copy_path {
                            cb(&target.payload);
                        }
                    }
                    HitKind::ActionProperties => {
                        let paths: Vec<String> =
                            self.items.iter().map(|i| i.full_path.clone()).collect();
                        if (!paths.is_empty() || self.multi_selection.is_some())
                            && let Some(cb) = &self.callbacks.on_properties
                        {
                            cb(&paths);
                        }
                    }
                    HitKind::ActionDiskMap => {
                        if let Some(cb) = &self.callbacks.on_open_disk_map {
                            cb(&target.payload);
                        }
                    }
                    HitKind::ActionQuickLook => {
                        if let Some(cb) = &self.callbacks.on_quick_look {
                            cb(&target.payload);
                        }
                    }
                    HitKind::ActionDelete => {
                        let paths: Vec<String> =
                            self.items.iter().map(|i| i.full_path.clone()).collect();
                        if (!paths.is_empty() || self.multi_selection.is_some())
                            && let Some(cb) = &self.callbacks.on_delete_items
                        {
                            cb(&paths);
                        }
                    }
                    HitKind::ActionSwitchToDetails => {
                        if let Some(cb) = &self.callbacks.on_set_mode {
                            cb(InspectorPaneMode::Details);
                        }
                    }
                    HitKind::PropertyCopy | HitKind::LocationCopyBadge => {
                        self.copied_payload = Some(target.payload.clone());
                        if let Some(cb) = &self.callbacks.on_copy_text {
                            cb(&target.payload);
                        }
                    }
                    HitKind::LocationNavigate => {
                        if let Some(cb) = &self.callbacks.on_navigate_location {
                            cb(&target.payload);
                        }
                    }
                    _ => {}
                }
                return true;
            }
        }
        false
    }

    pub fn on_lbutton_up(&mut self, _x: f32, _y: f32) -> bool {
        if self.dragging_scrollbar {
            self.dragging_scrollbar = false;
            true
        } else {
            false
        }
    }

    pub fn on_mouse_wheel(&mut self, x: f32, y: f32, wheel_delta: i32, bounds: RectF) -> bool {
        if !point_in_rect(bounds, x, y) {
            return false;
        }
        let header = self.compute_header_layout(bounds);
        let max_scroll =
            (self.active_content_height(self.mode) - header.viewport_rect.height()).max(0.0);
        if max_scroll <= 0.5 {
            return false;
        }
        let notches = -(wheel_delta as f32) / 120.0;
        let mode = self.mode;
        let cur = self.active_scroll_y(mode);
        let next = (cur + notches * 44.0).clamp(0.0, max_scroll);
        *self.active_scroll_y_mut(mode) = next;
        (next - cur).abs() > 0.01
    }

    pub fn collect_uia_nodes(&self, out: &mut Vec<UiaSurfaceNodeDesc>, mode: InspectorPaneMode) {
        if mode == InspectorPaneMode::None || self.last_bounds.width() <= 8.0 {
            return;
        }
        let mut pane = UiaSurfaceNodeDesc::new(
            "inspector.pane",
            "Inspector",
            UIA_CONTROL_PANE,
            self.last_bounds,
        );
        pane.automation_id = "InspectorPane".to_owned();
        out.push(pane);

        let header = self.compute_header_layout(self.last_bounds);
        for (key, label, rect, selected) in [
            (
                "inspector.tab.details",
                "Details",
                header.details_tab,
                mode == InspectorPaneMode::Details,
            ),
            (
                "inspector.tab.preview",
                "Preview",
                header.preview_tab,
                mode == InspectorPaneMode::Preview,
            ),
            (
                "inspector.close",
                "Close Inspector",
                header.close_button,
                false,
            ),
        ] {
            let mut n = UiaSurfaceNodeDesc::new(key, label, UIA_CONTROL_BUTTON, rect);
            n.parent_key = "inspector.pane".to_owned();
            n.selected = selected;
            out.push(n);
        }

        if let Some(first) = self.items.first() {
            let mut summary = UiaSurfaceNodeDesc::new(
                "inspector.title",
                first.name.clone(),
                UIA_CONTROL_TEXT,
                RectF::new(
                    self.last_bounds.left + 16.0,
                    header.viewport_rect.top + 8.0,
                    self.last_bounds.right - 16.0,
                    header.viewport_rect.top + 36.0,
                ),
            );
            summary.parent_key = "inspector.pane".to_owned();
            summary.value = first.full_path.clone();
            out.push(summary);
        }
    }

    pub fn handle_uia_action(&self, scope_hash: u64, kind: UiaNodeMutationKind) -> bool {
        if !matches!(
            kind,
            UiaNodeMutationKind::Invoke | UiaNodeMutationKind::Select
        ) {
            return false;
        }
        if scope_hash == uia_hash_str("inspector.tab.details") {
            if let Some(ref cb) = self.callbacks.on_set_mode {
                cb(InspectorPaneMode::Details);
            }
            return true;
        }
        if scope_hash == uia_hash_str("inspector.tab.preview") {
            if let Some(ref cb) = self.callbacks.on_set_mode {
                cb(InspectorPaneMode::Preview);
            }
            return true;
        }
        if scope_hash == uia_hash_str("inspector.close") {
            if let Some(ref cb) = self.callbacks.on_close {
                cb();
            }
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_very_short_pane_still_lays_out_its_scrollbar() {
        let pane = ExplorerInspectorPane::new();
        for height in 0..60 {
            let viewport = RectF::new(0.0, 0.0, 200.0, height as f32);
            let bar = pane.compute_scrollbar(viewport, 0.0, 900.0);
            assert!(bar.thumb_rect.height() <= bar.track_rect.height().max(1.0) + 0.01);
        }
    }

    #[test]
    fn the_preview_image_keeps_its_proportions() {
        for (w, h) in [(300.0, 2000.0), (2000.0, 100.0), (400.0, 300.0)] {
            let (height, rect) = preview_image_layout(10.0, 20.0, 280.0, w, h);
            assert!((64.0..=360.0).contains(&height));
            let drawn = rect.width() / rect.height();
            assert!((drawn / (w / h) - 1.0).abs() < 0.01, "{w}x{h}: {drawn}");
            assert!(rect.left >= 9.99 && rect.right <= 290.01);
            assert!(rect.top >= 19.99 && rect.bottom <= 20.01 + height);
        }
    }
}
