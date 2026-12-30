//! Windows 11 Fluent 2 Left Navigation Pane (`ExplorerSidebar.*`).
//!
//! Painted directly over the translucent Mica Alt sidebar region with an
//! arena-backed tree, bounded lazy subfolder enumeration, draggable scrollbar,
//! `KF_FLAG_DONT_VERIFY` known-folder resolution, and OLE drop-target highlighting.

use std::collections::HashSet;

use ff_ui_core::explorer_types::ExplorerViewKind;
use ff_ui_core::seams::uia_identity::uia_hash_str;
use ff_ui_core::ui_theme::{ColorF, RectF, UiMetrics, UiTheme};
use ff_ui_win32::d2d_renderer::{D2DRenderer, TextStyle};
use ff_ui_win32::drive_info::{
    DRIVE_CDROM_TYPE, DRIVE_REMOTE_TYPE, DRIVE_UNKNOWN_TYPE, DriveMetadata,
    find_drive_metadata_for_path, query_all_drive_metadata,
};
use ff_ui_win32::extended_path::{extended_length_path_wide, strip_extended_length_prefix};
use ff_ui_win32::guards::{
    K_SEM_FAILCRITICALERRORS, K_SEM_NOOPENFILEERRORBOX, ThreadErrorModeGuard,
};
use ff_ui_win32::ui_style::{draw_rounded_rect, fill_rounded_rect, to_d2d_color, to_d2d_rect};
use ff_ui_win32::uia_bridge::{
    UiaNodeDescriptor, UiaNodeKey, UiaNodeMutationKind, UiaSurfaceNamespace,
};
use ff_ui_win32::util::{from_wide_null, to_wide};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_DRAW_TEXT_OPTIONS_CLIP, ID2D1Brush, ID2D1DeviceContext,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_SYSTEM, FIND_FIRST_EX_FLAGS, FIND_FIRST_EX_LARGE_FETCH, FindClose,
    FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, ExpandCollapseState_LeafNode,
    UIA_TreeControlTypeId, UIA_TreeItemControlTypeId,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
    FOLDERID_Videos,
};
use windows_core::{Interface, PCWSTR};

use crate::shell::explorer_chrome::ScreenPoint;
use crate::shell::helpers::{
    compare_ordinal_ignore_case, get_known_folder_path_safe, join_path, normalize_folder_path,
};
use crate::shell::icon_cache::{IconCache, K_FOLDER_ICON_KEY};

const K_ITEM_ROW_HEIGHT: f32 = 32.0;
const K_ITEM_ROW_GAP: f32 = 2.0;
const K_SEPARATOR_HEIGHT: f32 = 11.0;
const K_SECTION_HEADER_HEIGHT: f32 = 24.0;
const K_TOP_PADDING: f32 = 6.0;
const K_BOTTOM_PADDING: f32 = 8.0;
const K_PILL_MARGIN_LEFT: f32 = 8.0;
const K_PILL_MARGIN_RIGHT: f32 = 8.0;
const K_PILL_MARGIN_RIGHT_SCROLL: f32 = 12.0;
const K_PILL_RADIUS: f32 = UiMetrics::RADIUS_CONTROL;
const K_ACCENT_PILL_WIDTH: f32 = 3.0;
const K_ACCENT_PILL_HEIGHT: f32 = 16.0;
const K_ACCENT_PILL_RADIUS: f32 = 1.5;
const K_ICON_SIZE: f32 = 16.0;
const K_CHEVRON_WIDTH: f32 = 18.0;
const K_INDENT_STEP: f32 = 12.0;
const K_MAX_VISUAL_INDENT_DEPTH: i32 = 8;
const K_MAX_TREE_DEPTH: i32 = 12;
const K_MAX_EXPANDED_CHILD_FOLDERS: usize = 256;
const K_MAX_SCAN_ENTRIES: usize = 8192;
const K_SCROLLBAR_MIN_THUMB: f32 = 28.0;
const K_SCROLLBAR_REST_WIDTH: f32 = 3.0;
const K_SCROLLBAR_HOVER_WIDTH: f32 = 6.0;
const K_SCROLLBAR_HIT_WIDTH: f32 = 12.0;
const K_WHEEL_SCROLL_STEP: f32 = 96.0;

const K_GLYPH_HOME: &str = "\u{E80F}";
const K_GLYPH_GALLERY: &str = "\u{E91B}";
const K_GLYPH_DESKTOP: &str = "\u{E7F4}";
const K_GLYPH_DOWNLOADS: &str = "\u{E896}";
const K_GLYPH_DOCUMENTS: &str = "\u{E8A5}";
const K_GLYPH_PICTURES: &str = "\u{E8B9}";
const K_GLYPH_MUSIC: &str = "\u{E8D6}";
const K_GLYPH_VIDEOS: &str = "\u{E714}";
const K_GLYPH_PIN: &str = "\u{E718}";
const K_GLYPH_DISK_MAP: &str = "\u{F0E2}";
const K_GLYPH_STORAGE_ANALYSIS: &str = "\u{EB05}";
const K_GLYPH_THIS_PC: &str = "\u{E7F4}";
const K_GLYPH_DRIVE: &str = "\u{EDA2}";
const K_GLYPH_FOLDER: &str = "\u{E8B7}";
const K_GLYPH_CHEVRON_RIGHT: &str = "\u{E76C}";
const K_GLYPH_CHEVRON_DOWN: &str = "\u{E70D}";
const K_GLYPH_NETWORK: &str = "\u{E774}";
const K_GLYPH_RECYCLE_BIN: &str = "\u{E74D}";

const K_RECYCLE_BIN_SHELL_PATH: &str = "shell:RecycleBinFolder";
const K_NETWORK_SHELL_PATH: &str = "shell:NetworkPlacesFolder";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarItemKind {
    Home,
    Gallery,
    PinnedFolder,
    DiskMap,
    StorageAnalysis,
    ThisPc,
    Drive,
    Folder,
    Network,
    RecycleBin,
}

#[derive(Debug, Clone)]
pub struct SidebarItem {
    pub kind: SidebarItemKind,
    pub view_kind: ExplorerViewKind,
    pub label: String,
    pub path: String,
    pub is_pinned: bool,
    pub is_custom_pin: bool,
    pub is_expanded: bool,
    pub can_expand: bool,
    pub depth: i32,
    pub drive_type: u32,
    pub drive_total_bytes: u64,
    pub drive_used_bytes: u64,
    pub drive_space_known: bool,
}

impl Default for SidebarItem {
    fn default() -> Self {
        Self {
            kind: SidebarItemKind::Folder,
            view_kind: ExplorerViewKind::Folder,
            label: String::new(),
            path: String::new(),
            is_pinned: false,
            is_custom_pin: false,
            is_expanded: false,
            can_expand: false,
            depth: 0,
            drive_type: DRIVE_UNKNOWN_TYPE,
            drive_total_bytes: 0,
            drive_used_bytes: 0,
            drive_space_known: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Item,
    Separator,
    SectionHeader,
}

#[derive(Debug, Clone)]
struct TreeNode {
    row_kind: RowKind,
    item: SidebarItem,
    glyph: &'static str,
    use_folder_bitmap: bool,
    children_loaded: bool,
    children: Vec<usize>,
}

#[derive(Debug, Clone, Copy)]
struct VisibleRow {
    node_id: usize,
    top: f32,
    bottom: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct RowGeometry {
    row_rect: RectF,
    pill_rect: RectF,
    chevron_rect: RectF,
    icon_rect: RectF,
    text_rect: RectF,
    pin_rect: RectF,
    drive_bar_track: RectF,
}

#[derive(Debug, Clone, Copy, Default)]
struct ScrollbarGeometry {
    visible: bool,
    max_scroll: f32,
    hit_rect: RectF,
    track_rect: RectF,
    thumb_rect: RectF,
    thumb_hit_rect: RectF,
}

/// Translucent Mica Alt left navigation tree.
#[allow(clippy::type_complexity)]
pub struct ExplorerSidebar {
    pub on_navigate: Option<Box<dyn Fn(&SidebarItem)>>,
    pub on_open_in_new_tab: Option<Box<dyn Fn(&SidebarItem)>>,
    pub on_context_menu: Option<Box<dyn Fn(&SidebarItem, ScreenPoint)>>,

    initialized: bool,
    this_pc_expanded: bool,
    this_pc_node_id: Option<usize>,

    custom_pinned_paths: Vec<String>,
    drives: Vec<DriveMetadata>,
    nodes: Vec<TreeNode>,
    root_node_ids: Vec<usize>,
    rows: Vec<VisibleRow>,

    active_view_kind: ExplorerViewKind,
    active_path: String,
    active_path_normalized: String,
    last_activated_node_id: Option<usize>,

    last_bounds: RectF,
    content_height: f32,
    scroll_y: f32,

    hovered_row: Option<usize>,
    hovered_chevron_row: Option<usize>,
    pressed_row: Option<usize>,
    drop_target_row: Option<usize>,

    scrollbar_hovered: bool,
    dragging_scrollbar: bool,
    scrollbar_drag_anchor_y: f32,
    scrollbar_drag_start_scroll_y: f32,
}

impl Default for ExplorerSidebar {
    fn default() -> Self {
        Self::new()
    }
}

impl ExplorerSidebar {
    #[must_use]
    pub fn new() -> Self {
        Self {
            on_navigate: None,
            on_open_in_new_tab: None,
            on_context_menu: None,
            initialized: false,
            this_pc_expanded: true,
            this_pc_node_id: None,
            custom_pinned_paths: Vec::new(),
            drives: Vec::new(),
            nodes: Vec::new(),
            root_node_ids: Vec::new(),
            rows: Vec::new(),
            active_view_kind: ExplorerViewKind::Home,
            active_path: String::new(),
            active_path_normalized: String::new(),
            last_activated_node_id: None,
            last_bounds: RectF::default(),
            content_height: 0.0,
            scroll_y: 0.0,
            hovered_row: None,
            hovered_chevron_row: None,
            pressed_row: None,
            drop_target_row: None,
            scrollbar_hovered: false,
            dragging_scrollbar: false,
            scrollbar_drag_anchor_y: 0.0,
            scrollbar_drag_start_scroll_y: 0.0,
        }
    }

    pub fn refresh(&mut self, pinned_paths: &[String]) {
        self.custom_pinned_paths = pinned_paths.to_vec();
        self.drives = query_all_drive_metadata();
        let preserve_expanded = self.initialized;
        self.initialized = true;
        self.rebuild_tree(preserve_expanded);
    }

    pub fn set_drives(&mut self, drives: Vec<DriveMetadata>) {
        self.drives = drives;
        let preserve_expanded = self.initialized;
        self.initialized = true;
        self.rebuild_tree(preserve_expanded);
    }

    pub fn set_active_destination(&mut self, view_kind: ExplorerViewKind, active_path: &str) {
        self.active_view_kind = view_kind;
        self.active_path = clean_display_path(active_path);
        self.active_path_normalized = normalize_path_for_compare(&self.active_path);
        if let Some(active_row) = self.find_active_row_index()
            && self.last_bounds.height() > 1.0
        {
            self.ensure_row_visible(active_row, self.last_bounds);
        }
    }

    pub fn expand_path_in_tree(&mut self, path: &str) {
        if !self.initialized {
            self.refresh(&[]);
        }
        let target_norm = normalize_path_for_compare(path);
        if target_norm.is_empty() || is_shell_uri(path) {
            return;
        }
        if let Some(tpc_id) = self.this_pc_node_id
            && let Some(tpc) = self.nodes.get_mut(tpc_id)
            && !tpc.item.is_expanded
        {
            tpc.item.is_expanded = true;
            self.this_pc_expanded = true;
            self.rebuild_visible_rows();
        }
        let Some(tpc_id) = self.this_pc_node_id else {
            return;
        };
        let mut cursor_id = self.nodes[tpc_id].children.iter().copied().find(|&cid| {
            let d_norm = normalize_path_for_compare(&self.nodes[cid].item.path);
            !d_norm.is_empty() && target_norm.starts_with(&d_norm)
        });

        let mut depth_guard = 0;
        while let Some(nid) = cursor_id
            && depth_guard < K_MAX_TREE_DEPTH
        {
            depth_guard += 1;
            let node_norm = normalize_path_for_compare(&self.nodes[nid].item.path);
            if node_norm == target_norm {
                break;
            }
            if !self.nodes[nid].item.is_expanded {
                self.nodes[nid].item.is_expanded = true;
            }
            self.ensure_children_loaded(nid);
            let mut next_child = None;
            for &cid in &self.nodes[nid].children {
                let c_norm = normalize_path_for_compare(&self.nodes[cid].item.path);
                if c_norm == target_norm
                    || (target_norm.starts_with(&c_norm)
                        && target_norm.as_bytes().get(c_norm.len()) == Some(&b'\\'))
                {
                    next_child = Some(cid);
                    break;
                }
            }
            cursor_id = next_child;
        }

        self.rebuild_visible_rows();
        if let Some(active_row) = self.find_active_row_index()
            && self.last_bounds.height() > 1.0
        {
            self.ensure_row_visible(active_row, self.last_bounds);
        }
    }

    pub fn render(
        &mut self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        theme: &UiTheme,
        bounds: RectF,
        icon_cache: Option<&mut IconCache>,
    ) {
        if !self.initialized {
            self.refresh(&[]);
        }
        self.last_bounds = bounds;
        self.clamp_scroll(bounds);

        if bounds.width() <= 1.0 || bounds.height() <= 1.0 {
            return;
        }

        let sb = self.compute_scrollbar_geometry(bounds);
        let active_row = self.find_active_row_index();
        let mut icon_cache = icon_cache;
        if let Some(ic) = icon_cache.as_deref() {
            ic.prefetch(K_FOLDER_ICON_KEY);
        }

        let clip = to_d2d_rect(bounds);
        // SAFETY: Clipping sidebar draw calls to `bounds`.
        unsafe {
            ctx.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
        }

        for row_idx in 0..self.rows.len() {
            let geom = self.compute_row_geometry(row_idx, bounds, sb.visible);
            if geom.row_rect.bottom < bounds.top || geom.row_rect.top > bounds.bottom {
                continue;
            }
            let node = &self.nodes[self.rows[row_idx].node_id];
            match node.row_kind {
                RowKind::Separator => {
                    let y = ((geom.row_rect.top + geom.row_rect.bottom) * 0.5).floor();
                    if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
                        let hr = D2D_RECT_F {
                            left: bounds.left + 12.0,
                            top: y,
                            right: bounds.right - 12.0,
                            bottom: y + 1.0,
                        };
                        // SAFETY: Drawing sidebar group separator hairline.
                        unsafe {
                            ctx.FillRectangle(&hr, b);
                        }
                    }
                }
                RowKind::SectionHeader => {
                    let hdr_rect = RectF::new(
                        bounds.left + 16.0,
                        geom.row_rect.top + 4.0,
                        bounds.right - 12.0,
                        geom.row_rect.bottom,
                    );
                    draw_leading_text(
                        ctx,
                        renderer,
                        TextStyle::Caption,
                        &node.item.label,
                        hdr_rect,
                        theme.text_tertiary,
                    );
                }
                RowKind::Item => {
                    let is_active = active_row == Some(row_idx);
                    let is_hov = self.hovered_row == Some(row_idx);
                    let is_pres = self.pressed_row == Some(row_idx);
                    let is_drop = self.drop_target_row == Some(row_idx);

                    if is_active || is_hov || is_pres || is_drop {
                        let bg = if is_drop {
                            theme.selection_soft
                        } else if is_pres {
                            theme.press_overlay
                        } else if is_active {
                            theme.control_hover
                        } else {
                            theme.hover_overlay
                        };
                        if let Some(b) = renderer.solid_brush(to_d2d_color(bg)) {
                            let brush: ID2D1Brush = b.cast().expect("solid brush");
                            fill_rounded_rect(
                                ctx,
                                to_d2d_rect(geom.pill_rect),
                                &brush,
                                K_PILL_RADIUS,
                            );
                        }
                    }

                    if is_drop
                        && let Some(b) =
                            renderer.solid_brush(to_d2d_color(theme.drop_target_stroke))
                    {
                        let brush: ID2D1Brush = b.cast().expect("solid brush");
                        draw_rounded_rect(
                            ctx,
                            to_d2d_rect(geom.pill_rect),
                            &brush,
                            K_PILL_RADIUS,
                            1.5,
                        );
                    }

                    if is_active {
                        let pill_top = geom.pill_rect.top
                            + (geom.pill_rect.height() - K_ACCENT_PILL_HEIGHT) * 0.5;
                        let accent_rect = RectF::new(
                            geom.pill_rect.left,
                            pill_top,
                            geom.pill_rect.left + K_ACCENT_PILL_WIDTH,
                            pill_top + K_ACCENT_PILL_HEIGHT,
                        );
                        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.accent)) {
                            let brush: ID2D1Brush = b.cast().expect("solid brush");
                            fill_rounded_rect(
                                ctx,
                                to_d2d_rect(accent_rect),
                                &brush,
                                K_ACCENT_PILL_RADIUS,
                            );
                        }
                    }

                    if node.item.can_expand {
                        let ch_glyph = if node.item.is_expanded {
                            K_GLYPH_CHEVRON_DOWN
                        } else {
                            K_GLYPH_CHEVRON_RIGHT
                        };
                        let ch_col = if self.hovered_chevron_row == Some(row_idx) {
                            theme.text
                        } else {
                            theme.text_secondary
                        };
                        draw_glyph(
                            ctx,
                            renderer,
                            TextStyle::Icon10,
                            ch_glyph,
                            geom.chevron_rect,
                            ch_col,
                        );
                    }

                    let mut drew_bitmap = false;
                    if node.use_folder_bitmap
                        && let Some(ic) = icon_cache.as_deref_mut()
                        && let Some(bmp) = ic.get(ctx, K_FOLDER_ICON_KEY)
                    {
                        let dest = to_d2d_rect(geom.icon_rect);
                        // SAFETY: Drawing cached folder bitmap at `geom.icon_rect`.
                        unsafe {
                            ctx.DrawBitmap(
                                &bmp,
                                Some(&dest),
                                1.0,
                                windows::Win32::Graphics::Direct2D::D2D1_INTERPOLATION_MODE_LINEAR,
                                None,
                                None,
                            );
                        }
                        drew_bitmap = true;
                    }
                    if !drew_bitmap {
                        let icon_col = if node.item.kind == SidebarItemKind::DiskMap
                            || node.item.kind == SidebarItemKind::StorageAnalysis
                            || node.item.kind == SidebarItemKind::Folder
                            || node.item.kind == SidebarItemKind::PinnedFolder
                        {
                            theme.folder_glyph
                        } else if is_active {
                            theme.accent
                        } else {
                            theme.text_secondary
                        };
                        draw_glyph(
                            ctx,
                            renderer,
                            TextStyle::Icon16,
                            node.glyph,
                            geom.icon_rect,
                            icon_col,
                        );
                    }

                    let label_col = if is_active {
                        theme.text
                    } else {
                        theme.text_secondary
                    };
                    draw_leading_text(
                        ctx,
                        renderer,
                        if is_active {
                            TextStyle::BodySemibold
                        } else {
                            TextStyle::Body
                        },
                        &node.item.label,
                        geom.text_rect,
                        label_col,
                    );

                    if node.item.is_pinned && geom.pin_rect.width() > 0.0 {
                        draw_glyph(
                            ctx,
                            renderer,
                            TextStyle::Icon10,
                            K_GLYPH_PIN,
                            geom.pin_rect,
                            theme.text_tertiary,
                        );
                    }

                    if node.item.kind == SidebarItemKind::Drive
                        && node.item.drive_space_known
                        && geom.drive_bar_track.width() > 2.0
                    {
                        let ratio = if node.item.drive_total_bytes > 0 {
                            (node.item.drive_used_bytes as f32 / node.item.drive_total_bytes as f32)
                                .clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
                            let brush: ID2D1Brush = b.cast().expect("solid brush");
                            fill_rounded_rect(ctx, to_d2d_rect(geom.drive_bar_track), &brush, 1.0);
                        }
                        let fill_col = if ratio >= 0.90 {
                            theme.drive_bar_critical
                        } else if ratio >= 0.75 {
                            theme.drive_bar_caution
                        } else {
                            theme.drive_bar_normal
                        };
                        let fill_w = (geom.drive_bar_track.width() * ratio).max(2.0);
                        let fill_rect = RectF::new(
                            geom.drive_bar_track.left,
                            geom.drive_bar_track.top,
                            geom.drive_bar_track.left + fill_w,
                            geom.drive_bar_track.bottom,
                        );
                        if let Some(b) = renderer.solid_brush(to_d2d_color(fill_col)) {
                            let brush: ID2D1Brush = b.cast().expect("solid brush");
                            fill_rounded_rect(ctx, to_d2d_rect(fill_rect), &brush, 1.0);
                        }
                    }
                }
            }
        }

        if sb.visible {
            let sb_col = if self.dragging_scrollbar || self.scrollbar_hovered {
                theme.text_secondary
            } else {
                theme.text_tertiary
            };
            let mut c = sb_col;
            c.a = if self.dragging_scrollbar {
                0.70
            } else if self.scrollbar_hovered {
                0.55
            } else {
                0.35
            };
            if let Some(b) = renderer.solid_brush(to_d2d_color(c)) {
                let brush: ID2D1Brush = b.cast().expect("solid brush");
                fill_rounded_rect(
                    ctx,
                    to_d2d_rect(sb.thumb_rect),
                    &brush,
                    sb.thumb_rect.width() * 0.5,
                );
            }
        }

        // SAFETY: Popping sidebar clip rect.
        unsafe {
            ctx.PopAxisAlignedClip();
        }
    }

    pub fn on_mouse_move(&mut self, x_dip: f32, y_dip: f32, bounds: RectF) -> bool {
        self.last_bounds = bounds;
        if self.dragging_scrollbar {
            let sb = self.compute_scrollbar_geometry(bounds);
            let track_span = (sb.track_rect.height() - sb.thumb_rect.height()).max(1.0);
            let dy = y_dip - self.scrollbar_drag_anchor_y;
            self.scroll_y = (self.scrollbar_drag_start_scroll_y
                + (dy / track_span) * sb.max_scroll)
                .clamp(0.0, sb.max_scroll);
            return true;
        }
        let sb = self.compute_scrollbar_geometry(bounds);
        let sb_hov = sb.visible && sb.hit_rect.contains(x_dip, y_dip);
        let mut dirty = sb_hov != self.scrollbar_hovered;
        self.scrollbar_hovered = sb_hov;

        let next_row = if sb_hov {
            None
        } else {
            self.hit_test_row(x_dip, y_dip, bounds)
        };
        let next_chev = if let Some(r) = next_row {
            let geom = self.compute_row_geometry(r, bounds, sb.visible);
            let node = &self.nodes[self.rows[r].node_id];
            if node.item.can_expand && geom.chevron_rect.contains(x_dip, y_dip) {
                Some(r)
            } else {
                None
            }
        } else {
            None
        };
        if next_row != self.hovered_row || next_chev != self.hovered_chevron_row {
            self.hovered_row = next_row;
            self.hovered_chevron_row = next_chev;
            dirty = true;
        }
        dirty
    }

    pub fn on_mouse_leave(&mut self) {
        self.hovered_row = None;
        self.hovered_chevron_row = None;
        self.scrollbar_hovered = false;
    }

    pub fn on_lbutton_down(&mut self, x_dip: f32, y_dip: f32, bounds: RectF) -> bool {
        self.last_bounds = bounds;
        let sb = self.compute_scrollbar_geometry(bounds);
        if sb.visible && sb.hit_rect.contains(x_dip, y_dip) {
            if sb.thumb_hit_rect.contains(x_dip, y_dip) {
                self.dragging_scrollbar = true;
                self.scrollbar_drag_anchor_y = y_dip;
                self.scrollbar_drag_start_scroll_y = self.scroll_y;
            } else {
                let ratio =
                    ((y_dip - sb.track_rect.top) / sb.track_rect.height().max(1.0)).clamp(0.0, 1.0);
                self.scroll_y = (ratio * sb.max_scroll).clamp(0.0, sb.max_scroll);
            }
            return true;
        }
        let Some(row) = self.hit_test_row(x_dip, y_dip, bounds) else {
            return false;
        };
        let geom = self.compute_row_geometry(row, bounds, sb.visible);
        let node_id = self.rows[row].node_id;
        if self.nodes[node_id].item.can_expand && geom.chevron_rect.contains(x_dip, y_dip) {
            return self.toggle_expand_node(node_id);
        }
        self.pressed_row = Some(row);
        true
    }

    pub fn on_lbutton_dblclk(&mut self, x_dip: f32, y_dip: f32, bounds: RectF) -> bool {
        if let Some(row) = self.hit_test_row(x_dip, y_dip, bounds) {
            let node_id = self.rows[row].node_id;
            if self.nodes[node_id].item.can_expand {
                return self.toggle_expand_node(node_id);
            }
        }
        false
    }

    pub fn on_lbutton_up(&mut self, x_dip: f32, y_dip: f32) -> bool {
        if self.dragging_scrollbar {
            self.dragging_scrollbar = false;
            return true;
        }
        let Some(was_pressed) = self.pressed_row.take() else {
            return false;
        };
        let hit = self.hit_test_row(x_dip, y_dip, self.last_bounds);
        if hit == Some(was_pressed) && was_pressed < self.rows.len() {
            let node_id = self.rows[was_pressed].node_id;
            self.last_activated_node_id = Some(node_id);
            let item = self.nodes[node_id].item.clone();
            if let Some(ref cb) = self.on_navigate {
                cb(&item);
            }
        }
        true
    }

    pub fn on_mbutton_up(&mut self, x_dip: f32, y_dip: f32, bounds: RectF) -> bool {
        if let Some(row) = self.hit_test_row(x_dip, y_dip, bounds) {
            let item = self.nodes[self.rows[row].node_id].item.clone();
            if item.kind != SidebarItemKind::RecycleBin && item.kind != SidebarItemKind::Network {
                if let Some(ref cb) = self.on_open_in_new_tab {
                    cb(&item);
                }
                return true;
            }
        }
        false
    }

    pub fn on_rbutton_up(
        &mut self,
        x_dip: f32,
        y_dip: f32,
        bounds: RectF,
        screen_pt: ScreenPoint,
    ) -> bool {
        if let Some(row) = self.hit_test_row(x_dip, y_dip, bounds) {
            let item = self.nodes[self.rows[row].node_id].item.clone();
            if let Some(ref cb) = self.on_context_menu {
                cb(&item, screen_pt);
            }
            return true;
        }
        false
    }

    pub fn on_mouse_wheel(
        &mut self,
        _x_dip: f32,
        _y_dip: f32,
        wheel_delta: f32,
        bounds: RectF,
    ) -> bool {
        self.last_bounds = bounds;
        let sb = self.compute_scrollbar_geometry(bounds);
        if !sb.visible {
            return false;
        }
        let step = -(wheel_delta / 120.0) * K_WHEEL_SCROLL_STEP;
        let next = (self.scroll_y + step).clamp(0.0, sb.max_scroll);
        if (next - self.scroll_y).abs() > 0.1 {
            self.scroll_y = next;
            return true;
        }
        false
    }

    #[must_use]
    pub const fn is_dragging_scrollbar(&self) -> bool {
        self.dragging_scrollbar
    }

    #[must_use]
    pub fn hit_test_drop_path(&self, x_dip: f32, y_dip: f32, bounds: RectF) -> String {
        if let Some(row) = self.hit_test_row(x_dip, y_dip, bounds) {
            let node = &self.nodes[self.rows[row].node_id];
            if is_valid_drop_target_node(node) {
                return node.item.path.clone();
            }
        }
        String::new()
    }

    pub fn set_drop_target_point(&mut self, x_dip: f32, y_dip: f32, bounds: RectF) -> String {
        self.last_bounds = bounds;
        if let Some(row) = self.hit_test_row(x_dip, y_dip, bounds) {
            let node = &self.nodes[self.rows[row].node_id];
            if is_valid_drop_target_node(node) {
                self.drop_target_row = Some(row);
                return node.item.path.clone();
            }
        }
        self.drop_target_row = None;
        String::new()
    }

    pub fn clear_drop_target(&mut self) {
        self.drop_target_row = None;
    }

    #[must_use]
    pub fn drives(&self) -> &[DriveMetadata] {
        &self.drives
    }

    /// Exports UIA descriptors for Sidebar tree and visible items.
    pub fn collect_uia_nodes(
        &self,
        root_key: UiaNodeKey,
        out_nodes: &mut Vec<UiaNodeDescriptor>,
    ) -> UiaNodeKey {
        let scope = uia_hash_str("sidebar:nav");
        let tree_key = UiaNodeKey::new(UiaSurfaceNamespace::Sidebar, scope, 0);
        let active_row = self.find_active_row_index();
        let sb = self.compute_scrollbar_geometry(self.last_bounds);
        let mut children = Vec::new();

        for (row_idx, vr) in self.rows.iter().enumerate() {
            let node = &self.nodes[vr.node_id];
            if node.row_kind != RowKind::Item {
                continue;
            }
            let geom = self.compute_row_geometry(row_idx, self.last_bounds, sb.visible);
            let item_hash = uia_hash_str(&format!(
                "{:?}:{}:{}",
                node.item.kind, node.item.label, node.item.path
            ));
            let key = UiaNodeKey::new(UiaSurfaceNamespace::Sidebar, scope, item_hash);
            children.push(key);
            out_nodes.push(UiaNodeDescriptor {
                key,
                control_type: UIA_TreeItemControlTypeId.0,
                name: node.item.label.clone(),
                automation_id: format!("Sidebar.Item.{row_idx}"),
                bounds_dip: geom.pill_rect,
                is_offscreen: geom.row_rect.bottom < self.last_bounds.top
                    || geom.row_rect.top > self.last_bounds.bottom,
                supports_selection_item: true,
                is_selected: active_row == Some(row_idx),
                supports_invoke: true,
                supports_expand_collapse: node.item.can_expand,
                expand_collapse_state: if !node.item.can_expand {
                    ExpandCollapseState_LeafNode
                } else if node.item.is_expanded {
                    ExpandCollapseState_Expanded
                } else {
                    ExpandCollapseState_Collapsed
                },
                parent: Some(tree_key),
                ..Default::default()
            });
        }

        out_nodes.push(UiaNodeDescriptor {
            key: tree_key,
            control_type: UIA_TreeControlTypeId.0,
            name: "Navigation Pane".to_owned(),
            automation_id: "Sidebar.Tree".to_owned(),
            bounds_dip: self.last_bounds,
            supports_selection: true,
            parent: Some(root_key),
            children,
            ..Default::default()
        });
        tree_key
    }

    /// Dispatches a COM UIA pattern mutation targeting a Sidebar item by `item_hash`.
    pub fn handle_uia_action(&mut self, item_hash: u64, kind: UiaNodeMutationKind) -> bool {
        let mut found = None;
        for (row_idx, vr) in self.rows.iter().enumerate() {
            let node = &self.nodes[vr.node_id];
            if node.row_kind != RowKind::Item {
                continue;
            }
            let h = uia_hash_str(&format!(
                "{:?}:{}:{}",
                node.item.kind, node.item.label, node.item.path
            ));
            if h == item_hash {
                found = Some((row_idx, vr.node_id));
                break;
            }
        }
        let Some((row_idx, node_id)) = found else {
            return false;
        };
        match kind {
            UiaNodeMutationKind::ScrollIntoView => {
                self.ensure_row_visible(row_idx, self.last_bounds);
                true
            }
            UiaNodeMutationKind::SetFocus => {
                self.ensure_row_visible(row_idx, self.last_bounds);
                true
            }
            UiaNodeMutationKind::Expand => {
                if self.nodes[node_id].item.can_expand && !self.nodes[node_id].item.is_expanded {
                    self.toggle_expand_node(node_id)
                } else {
                    false
                }
            }
            UiaNodeMutationKind::Collapse => {
                if self.nodes[node_id].item.can_expand && self.nodes[node_id].item.is_expanded {
                    self.toggle_expand_node(node_id)
                } else {
                    false
                }
            }
            UiaNodeMutationKind::RemoveFromSelection => false,
            UiaNodeMutationKind::Select
            | UiaNodeMutationKind::AddToSelection
            | UiaNodeMutationKind::Invoke => {
                self.ensure_row_visible(row_idx, self.last_bounds);
                let item = self.nodes[node_id].item.clone();
                if let Some(ref cb) = self.on_navigate {
                    cb(&item);
                }
                true
            }
        }
    }

    // =========================================================================
    // Tree Building & Layout
    // =========================================================================

    fn rebuild_tree(&mut self, preserve_expanded: bool) {
        let mut expanded_paths: HashSet<String> = HashSet::new();
        if preserve_expanded {
            for n in &self.nodes {
                if n.row_kind == RowKind::Item && n.item.is_expanded && !n.item.path.is_empty() {
                    expanded_paths.insert(normalize_path_for_compare(&n.item.path));
                }
            }
        }

        // Drives come and go while the button is down. The press stays with its item.
        let pressed = self
            .pressed_row
            .take()
            .and_then(|row| self.rows.get(row))
            .map(|row| self.nodes[row.node_id].item.clone());

        self.nodes.clear();
        self.root_node_ids.clear();
        self.this_pc_node_id = None;

        // Top destinations: Home & Gallery
        self.add_root_item(
            SidebarItem {
                kind: SidebarItemKind::Home,
                view_kind: ExplorerViewKind::Home,
                label: "Home".to_owned(),
                ..Default::default()
            },
            K_GLYPH_HOME,
            false,
        );
        self.add_root_item(
            SidebarItem {
                kind: SidebarItemKind::Gallery,
                view_kind: ExplorerViewKind::Gallery,
                label: "Gallery".to_owned(),
                ..Default::default()
            },
            K_GLYPH_GALLERY,
            false,
        );
        self.add_separator();

        // Known folders (using KF_FLAG_DONT_VERIFY so cloud placeholders never hydrate!)
        let mut seen_pins: HashSet<String> = HashSet::new();
        let known_defs = [
            (&FOLDERID_Desktop, "Desktop", K_GLYPH_DESKTOP),
            (&FOLDERID_Downloads, "Downloads", K_GLYPH_DOWNLOADS),
            (&FOLDERID_Documents, "Documents", K_GLYPH_DOCUMENTS),
            (&FOLDERID_Pictures, "Pictures", K_GLYPH_PICTURES),
            (&FOLDERID_Music, "Music", K_GLYPH_MUSIC),
            (&FOLDERID_Videos, "Videos", K_GLYPH_VIDEOS),
        ];
        for (fid, label, glyph) in known_defs {
            let p = get_known_folder_path_safe(fid);
            if p.is_empty() {
                continue;
            }
            seen_pins.insert(normalize_path_for_compare(&p));
            self.add_root_item(
                SidebarItem {
                    kind: SidebarItemKind::PinnedFolder,
                    view_kind: ExplorerViewKind::Folder,
                    label: label.to_owned(),
                    path: p,
                    is_pinned: true,
                    ..Default::default()
                },
                glyph,
                false,
            );
        }

        for custom in &self.custom_pinned_paths.clone() {
            let clean = clean_display_path(custom);
            let norm = normalize_path_for_compare(&clean);
            if clean.is_empty() || !seen_pins.insert(norm) {
                continue;
            }
            let label = extract_leaf_name(&clean, &self.drives);
            self.add_root_item(
                SidebarItem {
                    kind: SidebarItemKind::PinnedFolder,
                    view_kind: ExplorerViewKind::Folder,
                    label,
                    path: clean,
                    is_pinned: true,
                    is_custom_pin: true,
                    ..Default::default()
                },
                K_GLYPH_FOLDER,
                true,
            );
        }

        self.add_separator();
        self.add_section_header("FASTFILES");
        self.add_root_item(
            SidebarItem {
                kind: SidebarItemKind::DiskMap,
                view_kind: ExplorerViewKind::DiskMap,
                label: "Disk Map".to_owned(),
                ..Default::default()
            },
            K_GLYPH_DISK_MAP,
            false,
        );
        self.add_root_item(
            SidebarItem {
                kind: SidebarItemKind::StorageAnalysis,
                view_kind: ExplorerViewKind::StorageAnalysis,
                label: "Storage Analysis".to_owned(),
                ..Default::default()
            },
            K_GLYPH_STORAGE_ANALYSIS,
            false,
        );

        self.add_separator();

        // This PC + Drives
        let tpc_id = self.add_root_item(
            SidebarItem {
                kind: SidebarItemKind::ThisPc,
                view_kind: ExplorerViewKind::ThisPc,
                label: "This PC".to_owned(),
                is_expanded: self.this_pc_expanded,
                can_expand: !self.drives.is_empty(),
                ..Default::default()
            },
            K_GLYPH_THIS_PC,
            false,
        );
        self.this_pc_node_id = Some(tpc_id);
        self.nodes[tpc_id].children_loaded = true;

        for drive in &self.drives.clone() {
            let d_norm = normalize_path_for_compare(&drive.root_path);
            let is_exp = expanded_paths.contains(&d_norm);
            let child_id = self.add_child_item(
                tpc_id,
                SidebarItem {
                    kind: SidebarItemKind::Drive,
                    view_kind: ExplorerViewKind::Folder,
                    label: drive.display_name(),
                    path: drive.root_path.clone(),
                    is_expanded: is_exp,
                    can_expand: drive.drive_type != DRIVE_CDROM_TYPE
                        && drive.drive_type != DRIVE_REMOTE_TYPE,
                    depth: 1,
                    drive_type: drive.drive_type,
                    drive_total_bytes: drive.total_bytes,
                    drive_used_bytes: drive.used_bytes,
                    drive_space_known: drive.space_known,
                    ..Default::default()
                },
                K_GLYPH_DRIVE,
                false,
            );
            if is_exp {
                self.restore_expanded_subtree(child_id, &expanded_paths);
            }
        }

        self.add_root_item(
            SidebarItem {
                kind: SidebarItemKind::Network,
                view_kind: ExplorerViewKind::Folder,
                label: "Network".to_owned(),
                path: K_NETWORK_SHELL_PATH.to_owned(),
                ..Default::default()
            },
            K_GLYPH_NETWORK,
            false,
        );
        self.add_root_item(
            SidebarItem {
                kind: SidebarItemKind::RecycleBin,
                view_kind: ExplorerViewKind::Folder,
                label: "Recycle Bin".to_owned(),
                path: K_RECYCLE_BIN_SHELL_PATH.to_owned(),
                ..Default::default()
            },
            K_GLYPH_RECYCLE_BIN,
            false,
        );

        self.rebuild_visible_rows();
        self.pressed_row = pressed.and_then(|pressed| {
            self.rows.iter().position(|row| {
                let item = &self.nodes[row.node_id].item;
                (item.kind, item.depth, &item.path) == (pressed.kind, pressed.depth, &pressed.path)
            })
        });
    }

    fn restore_expanded_subtree(&mut self, node_id: usize, expanded_paths: &HashSet<String>) {
        if self.nodes[node_id].item.depth >= K_MAX_TREE_DEPTH {
            return;
        }
        self.ensure_children_loaded(node_id);
        let child_ids = self.nodes[node_id].children.clone();
        for cid in child_ids {
            let norm = normalize_path_for_compare(&self.nodes[cid].item.path);
            if expanded_paths.contains(&norm) {
                self.nodes[cid].item.is_expanded = true;
                self.restore_expanded_subtree(cid, expanded_paths);
            }
        }
    }

    fn add_root_item(
        &mut self,
        item: SidebarItem,
        glyph: &'static str,
        use_folder_bitmap: bool,
    ) -> usize {
        let id = self.nodes.len();
        self.nodes.push(TreeNode {
            row_kind: RowKind::Item,
            item,
            glyph,
            use_folder_bitmap,
            children_loaded: false,
            children: Vec::new(),
        });
        self.root_node_ids.push(id);
        id
    }

    fn add_child_item(
        &mut self,
        parent_id: usize,
        item: SidebarItem,
        glyph: &'static str,
        use_folder_bitmap: bool,
    ) -> usize {
        let id = self.nodes.len();
        self.nodes.push(TreeNode {
            row_kind: RowKind::Item,
            item,
            glyph,
            use_folder_bitmap,
            children_loaded: false,
            children: Vec::new(),
        });
        self.nodes[parent_id].children.push(id);
        id
    }

    fn add_separator(&mut self) {
        let id = self.nodes.len();
        self.nodes.push(TreeNode {
            row_kind: RowKind::Separator,
            item: SidebarItem::default(),
            glyph: "",
            use_folder_bitmap: false,
            children_loaded: true,
            children: Vec::new(),
        });
        self.root_node_ids.push(id);
    }

    fn add_section_header(&mut self, title: &str) {
        let id = self.nodes.len();
        self.nodes.push(TreeNode {
            row_kind: RowKind::SectionHeader,
            item: SidebarItem {
                label: title.to_owned(),
                ..Default::default()
            },
            glyph: "",
            use_folder_bitmap: false,
            children_loaded: true,
            children: Vec::new(),
        });
        self.root_node_ids.push(id);
    }

    fn rebuild_visible_rows(&mut self) {
        self.rows.clear();
        let mut y = K_TOP_PADDING;
        let mut prev_was_item = false;
        for root_id in self.root_node_ids.clone() {
            self.append_visible_subtree(root_id, &mut y, &mut prev_was_item);
        }
        self.content_height = y + K_BOTTOM_PADDING;
        self.clamp_scroll(self.last_bounds);
    }

    fn append_visible_subtree(
        &mut self,
        node_id: usize,
        cursor_y: &mut f32,
        prev_was_item: &mut bool,
    ) {
        let row_kind = self.nodes[node_id].row_kind;
        let (is_expanded, children) = {
            let n = &self.nodes[node_id];
            (n.item.is_expanded, n.children.clone())
        };
        let height = match row_kind {
            RowKind::Separator => K_SEPARATOR_HEIGHT,
            RowKind::SectionHeader => K_SECTION_HEADER_HEIGHT,
            RowKind::Item => {
                if *prev_was_item {
                    *cursor_y += K_ITEM_ROW_GAP;
                }
                K_ITEM_ROW_HEIGHT
            }
        };
        self.rows.push(VisibleRow {
            node_id,
            top: *cursor_y,
            bottom: *cursor_y + height,
        });
        *cursor_y += height;
        *prev_was_item = row_kind == RowKind::Item;

        if row_kind == RowKind::Item && is_expanded {
            for cid in children {
                self.append_visible_subtree(cid, cursor_y, prev_was_item);
            }
        }
    }

    fn ensure_children_loaded(&mut self, node_id: usize) {
        if self.nodes[node_id].children_loaded {
            return;
        }
        self.nodes[node_id].children_loaded = true;
        let parent_depth = self.nodes[node_id].item.depth;
        if parent_depth >= K_MAX_TREE_DEPTH {
            self.nodes[node_id].item.can_expand = false;
            self.nodes[node_id].item.is_expanded = false;
            return;
        }
        let parent_path = self.nodes[node_id].item.path.clone();
        let subfolders = enumerate_immediate_subfolders(&parent_path);
        if subfolders.is_empty() {
            self.nodes[node_id].item.can_expand = false;
            self.nodes[node_id].item.is_expanded = false;
            return;
        }
        for (name, child_path) in subfolders {
            self.add_child_item(
                node_id,
                SidebarItem {
                    kind: SidebarItemKind::Folder,
                    view_kind: ExplorerViewKind::Folder,
                    label: name,
                    path: child_path,
                    can_expand: parent_depth + 1 < K_MAX_TREE_DEPTH,
                    depth: parent_depth + 1,
                    ..Default::default()
                },
                K_GLYPH_FOLDER,
                true,
            );
        }
    }

    fn toggle_expand_node(&mut self, node_id: usize) -> bool {
        if !self.nodes[node_id].item.can_expand {
            return false;
        }
        let next_expanded = !self.nodes[node_id].item.is_expanded;
        self.nodes[node_id].item.is_expanded = next_expanded;
        if self.nodes[node_id].item.kind == SidebarItemKind::ThisPc {
            self.this_pc_expanded = next_expanded;
        }
        if next_expanded {
            self.ensure_children_loaded(node_id);
        }
        self.rebuild_visible_rows();
        true
    }

    fn clamp_scroll(&mut self, bounds: RectF) {
        let view_h = bounds.height().max(0.0);
        let max_scroll = (self.content_height - view_h).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, max_scroll);
    }

    fn ensure_row_visible(&mut self, row_index: usize, bounds: RectF) {
        let Some(row) = self.rows.get(row_index) else {
            return;
        };
        let view_h = bounds.height().max(0.0);
        if view_h <= 1.0 {
            return;
        }
        if row.top < self.scroll_y {
            self.scroll_y = (row.top - 4.0).max(0.0);
        } else if row.bottom > self.scroll_y + view_h {
            self.scroll_y = row.bottom - view_h + 4.0;
        }
        self.clamp_scroll(bounds);
    }

    fn compute_scrollbar_geometry(&self, bounds: RectF) -> ScrollbarGeometry {
        let view_h = bounds.height().max(0.0);
        if view_h <= 1.0 || self.content_height <= view_h + 0.5 {
            return ScrollbarGeometry::default();
        }
        let max_scroll = self.content_height - view_h;
        let hit_rect = RectF::new(
            bounds.right - K_SCROLLBAR_HIT_WIDTH,
            bounds.top + 4.0,
            bounds.right,
            bounds.bottom - 4.0,
        );
        let track_h = hit_rect.height().max(1.0);
        let thumb_h = ((view_h / self.content_height) * track_h)
            .max(K_SCROLLBAR_MIN_THUMB)
            .min(track_h);
        let thumb_travel = (track_h - thumb_h).max(0.0);
        let thumb_top = hit_rect.top + (self.scroll_y / max_scroll) * thumb_travel;
        let bar_w = if self.dragging_scrollbar || self.scrollbar_hovered {
            K_SCROLLBAR_HOVER_WIDTH
        } else {
            K_SCROLLBAR_REST_WIDTH
        };
        let bar_right = bounds.right - 3.0;
        ScrollbarGeometry {
            visible: true,
            max_scroll,
            hit_rect,
            track_rect: RectF::new(bar_right - bar_w, hit_rect.top, bar_right, hit_rect.bottom),
            thumb_rect: RectF::new(bar_right - bar_w, thumb_top, bar_right, thumb_top + thumb_h),
            thumb_hit_rect: RectF::new(
                hit_rect.left,
                thumb_top - 4.0,
                hit_rect.right,
                thumb_top + thumb_h + 4.0,
            ),
        }
    }

    fn compute_row_geometry(
        &self,
        row_index: usize,
        bounds: RectF,
        scrollbar_visible: bool,
    ) -> RowGeometry {
        let row = self.rows[row_index];
        let node = &self.nodes[row.node_id];
        let y0 = bounds.top + row.top - self.scroll_y;
        let y1 = bounds.top + row.bottom - self.scroll_y;
        let row_rect = RectF::new(bounds.left, y0, bounds.right, y1);
        let right_margin = if scrollbar_visible {
            K_PILL_MARGIN_RIGHT_SCROLL
        } else {
            K_PILL_MARGIN_RIGHT
        };
        let pill_rect = RectF::new(
            bounds.left + K_PILL_MARGIN_LEFT,
            y0,
            (bounds.right - right_margin).max(bounds.left + K_PILL_MARGIN_LEFT + 20.0),
            y1,
        );

        let depth = node.item.depth.min(K_MAX_VISUAL_INDENT_DEPTH);
        let mut x = pill_rect.left + 8.0 + (depth as f32) * K_INDENT_STEP;
        let chevron_rect = if is_tree_item_kind(node.item.kind) {
            let r = RectF::new(x, y0, x + K_CHEVRON_WIDTH, y1);
            x += K_CHEVRON_WIDTH + 2.0;
            r
        } else {
            RectF::default()
        };

        let icon_top = y0 + (K_ITEM_ROW_HEIGHT - K_ICON_SIZE) * 0.5;
        let icon_rect = RectF::new(x, icon_top, x + K_ICON_SIZE, icon_top + K_ICON_SIZE);
        x += K_ICON_SIZE + 10.0;

        let pin_rect = if node.item.is_pinned {
            RectF::new(pill_rect.right - 22.0, y0, pill_rect.right - 6.0, y1)
        } else {
            RectF::default()
        };
        let text_right = if node.item.is_pinned {
            pin_rect.left - 4.0
        } else {
            pill_rect.right - 8.0
        };
        let is_drive = node.item.kind == SidebarItemKind::Drive && node.item.drive_space_known;
        let text_rect = RectF::new(
            x,
            y0,
            text_right.max(x + 12.0),
            if is_drive { y1 - 5.0 } else { y1 },
        );
        let drive_bar_track = if is_drive {
            RectF::new(x, y1 - 5.0, (text_right - 4.0).max(x + 12.0), y1 - 3.0)
        } else {
            RectF::default()
        };

        RowGeometry {
            row_rect,
            pill_rect,
            chevron_rect,
            icon_rect,
            text_rect,
            pin_rect,
            drive_bar_track,
        }
    }

    fn hit_test_row(&self, x_dip: f32, y_dip: f32, bounds: RectF) -> Option<usize> {
        if !bounds.contains(x_dip, y_dip) {
            return None;
        }
        let sb = self.compute_scrollbar_geometry(bounds);
        if sb.visible && sb.hit_rect.contains(x_dip, y_dip) {
            return None;
        }
        for (i, vr) in self.rows.iter().enumerate() {
            let y0 = bounds.top + vr.top - self.scroll_y;
            let y1 = bounds.top + vr.bottom - self.scroll_y;
            if y_dip >= y0 && y_dip < y1 && self.nodes[vr.node_id].row_kind == RowKind::Item {
                return Some(i);
            }
        }
        None
    }

    fn find_active_row_index(&self) -> Option<usize> {
        if let Some(last_id) = self.last_activated_node_id
            && let Some(pos) = self.rows.iter().position(|r| r.node_id == last_id)
        {
            let node = &self.nodes[last_id];
            if node.item.view_kind == self.active_view_kind
                && (self.active_view_kind != ExplorerViewKind::Folder
                    || normalize_path_for_compare(&node.item.path) == self.active_path_normalized)
            {
                return Some(pos);
            }
        }

        for (i, vr) in self.rows.iter().enumerate() {
            let node = &self.nodes[vr.node_id];
            if node.row_kind != RowKind::Item {
                continue;
            }
            match self.active_view_kind {
                ExplorerViewKind::Home if node.item.kind == SidebarItemKind::Home => {
                    return Some(i);
                }
                ExplorerViewKind::Gallery if node.item.kind == SidebarItemKind::Gallery => {
                    return Some(i);
                }
                ExplorerViewKind::ThisPc if node.item.kind == SidebarItemKind::ThisPc => {
                    return Some(i);
                }
                ExplorerViewKind::DiskMap if node.item.kind == SidebarItemKind::DiskMap => {
                    return Some(i);
                }
                ExplorerViewKind::StorageAnalysis
                    if node.item.kind == SidebarItemKind::StorageAnalysis =>
                {
                    return Some(i);
                }
                ExplorerViewKind::Folder
                    if node.item.view_kind == ExplorerViewKind::Folder
                        && !self.active_path_normalized.is_empty()
                        && normalize_path_for_compare(&node.item.path)
                            == self.active_path_normalized =>
                {
                    return Some(i);
                }
                _ => {}
            }
        }
        None
    }
}

pub(crate) fn is_shell_uri(path: &str) -> bool {
    path.get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("shell:"))
}

fn clean_display_path(path: &str) -> String {
    if path.is_empty() || is_shell_uri(path) {
        return path.to_owned();
    }
    let stripped = strip_extended_length_prefix(path);
    normalize_folder_path(&stripped)
}

fn normalize_path_for_compare(path: &str) -> String {
    clean_display_path(path).to_lowercase()
}

fn extract_leaf_name(path: &str, drives: &[DriveMetadata]) -> String {
    let clean = clean_display_path(path);
    if clean.len() == 3 && clean.as_bytes()[0].is_ascii_alphabetic() && clean.as_bytes()[1] == b':'
    {
        if let Some(d) = find_drive_metadata_for_path(drives, &clean) {
            return d.display_name();
        }
        return clean[..2].to_owned();
    }
    match clean.rfind('\\') {
        Some(pos) if pos + 1 < clean.len() => clean[pos + 1..].to_owned(),
        _ => clean,
    }
}

fn is_tree_item_kind(kind: SidebarItemKind) -> bool {
    matches!(
        kind,
        SidebarItemKind::ThisPc | SidebarItemKind::Drive | SidebarItemKind::Folder
    )
}

fn is_valid_drop_target_node(node: &TreeNode) -> bool {
    node.row_kind == RowKind::Item
        && !node.item.path.is_empty()
        && !is_shell_uri(&node.item.path)
        && matches!(
            node.item.kind,
            SidebarItemKind::PinnedFolder | SidebarItemKind::Drive | SidebarItemKind::Folder
        )
}

fn enumerate_immediate_subfolders(directory_path: &str) -> Vec<(String, String)> {
    let mut subfolders = Vec::new();
    if directory_path.is_empty() || is_shell_uri(directory_path) {
        return subfolders;
    }
    let clean_dir = clean_display_path(directory_path);
    let mut ext_str = String::from_utf16_lossy(&{
        let mut w = extended_length_path_wide(&clean_dir);
        w.pop();
        w
    });
    if ext_str.is_empty() {
        return subfolders;
    }
    if !ext_str.ends_with('\\') {
        ext_str.push('\\');
    }
    ext_str.push('*');
    let pattern_wide: Vec<u16> = ext_str.encode_utf16().chain(std::iter::once(0)).collect();

    let _err_guard = ThreadErrorModeGuard::new(K_SEM_FAILCRITICALERRORS | K_SEM_NOOPENFILEERRORBOX);
    let mut ffd = WIN32_FIND_DATAW::default();
    // SAFETY: Enumerating immediate child directories with `FindExInfoBasic`.
    let h_find = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern_wide.as_ptr()),
            FindExInfoBasic,
            (&raw mut ffd).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
        .or_else(|_| {
            FindFirstFileExW(
                PCWSTR(pattern_wide.as_ptr()),
                FindExInfoBasic,
                (&raw mut ffd).cast(),
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_FLAGS(0),
            )
        })
    };

    if let Ok(handle) = h_find
        && !handle.is_invalid()
    {
        let mut scanned = 0usize;
        loop {
            scanned += 1;
            if scanned > K_MAX_SCAN_ENTRIES {
                break;
            }
            let attrs = ffd.dwFileAttributes;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let is_hidden_sys = (attrs & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0)) != 0;
            if is_dir && !is_hidden_sys {
                let name = from_wide_null(&ffd.cFileName);
                if name != "." && name != ".." {
                    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
                    let is_cloud_tag = (ffd.dwReserved0 & 0xFFFF_F000) == 0x9000_0000
                        || ff_ui_core::preview_model::is_cloud_folder_tag(ffd.dwReserved0);
                    if !is_reparse || is_cloud_tag {
                        let child_path = join_path(&clean_dir, &name);
                        subfolders.push((name, child_path));
                        if subfolders.len() >= K_MAX_EXPANDED_CHILD_FOLDERS {
                            break;
                        }
                    }
                }
            }
            // SAFETY: `handle` is valid and `ffd` is stack storage.
            if unsafe { FindNextFileW(handle, &mut ffd).is_err() } {
                break;
            }
        }
        // SAFETY: Closing `handle` returned by `FindFirstFileExW`.
        unsafe {
            let _ = FindClose(handle);
        }
    }

    subfolders.sort_by(|a, b| compare_ordinal_ignore_case(&a.0, &b.0));
    subfolders
}

fn draw_glyph(
    ctx: &ID2D1DeviceContext,
    renderer: &mut D2DRenderer,
    style: TextStyle,
    glyph: &str,
    rect: RectF,
    color: ColorF,
) {
    if glyph.is_empty() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let Some(fmt) = renderer.get_text_format(style).cloned() else {
        return;
    };
    let Some(b) = renderer.solid_brush(to_d2d_color(color)) else {
        return;
    };
    let Ok(brush) = b.cast::<ID2D1Brush>() else {
        return;
    };
    let wide = to_wide(glyph);
    let d2d_r = to_d2d_rect(rect);
    // SAFETY: Drawing icon glyph clipped to `rect`.
    unsafe {
        ctx.DrawText(
            &wide,
            &fmt,
            &d2d_r,
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

fn draw_leading_text(
    ctx: &ID2D1DeviceContext,
    renderer: &mut D2DRenderer,
    style: TextStyle,
    text: &str,
    rect: RectF,
    color: ColorF,
) {
    if text.is_empty() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let Some(fmt) = renderer.get_text_format(style).cloned() else {
        return;
    };
    let Some(b) = renderer.solid_brush(to_d2d_color(color)) else {
        return;
    };
    let Ok(brush) = b.cast::<ID2D1Brush>() else {
        return;
    };
    let wide = to_wide(text);
    let d2d_r = to_d2d_rect(rect);
    // SAFETY: Drawing leading-aligned text clipped to `rect`.
    unsafe {
        let prev = fmt.GetTextAlignment();
        if prev != DWRITE_TEXT_ALIGNMENT_LEADING {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
        }
        ctx.DrawText(
            &wide,
            &fmt,
            &d2d_r,
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
        if prev != DWRITE_TEXT_ALIGNMENT_LEADING {
            let _ = fmt.SetTextAlignment(prev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_very_short_sidebar_still_lays_out_its_scrollbar() {
        let mut sidebar = ExplorerSidebar::new();
        sidebar.content_height = 900.0;
        for height in 0..60 {
            let bar =
                sidebar.compute_scrollbar_geometry(RectF::new(0.0, 0.0, 200.0, height as f32));
            assert!(bar.thumb_rect.height() <= bar.hit_rect.height().max(1.0) + 0.01);
        }
    }

    #[test]
    fn a_drive_that_appears_during_a_press_does_not_change_what_opens() {
        use std::sync::{Arc, Mutex};
        let bounds = RectF::new(0.0, 0.0, 240.0, 4000.0);
        let mut sidebar = ExplorerSidebar::new();
        let opened = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&opened);
        sidebar.on_navigate = Some(Box::new(move |item: &SidebarItem| {
            sink.lock().unwrap().push(item.label.clone());
        }));
        sidebar.last_bounds = bounds;
        sidebar.set_drives(Vec::new());
        let middle_of = |sidebar: &ExplorerSidebar, label: &str| {
            let row = sidebar
                .rows
                .iter()
                .position(|row| sidebar.nodes[row.node_id].item.label == label)
                .expect("row");
            let rect = sidebar.compute_row_geometry(row, bounds, false).row_rect;
            (
                rect.left + rect.width() * 0.8,
                (rect.top + rect.bottom) / 2.0,
            )
        };
        let drive = DriveMetadata {
            root_path: r"Q:\".to_owned(),
            ..Default::default()
        };

        let (x, y) = middle_of(&sidebar, "Network");
        assert!(sidebar.on_lbutton_down(x, y, bounds));
        sidebar.this_pc_expanded = true;
        sidebar.set_drives(vec![drive]);
        sidebar.on_lbutton_up(x, y);
        assert!(
            opened.lock().unwrap().is_empty(),
            "another row is there now"
        );

        // An unrelated refresh does not swallow the click.
        let (x, y) = middle_of(&sidebar, "Home");
        assert!(sidebar.on_lbutton_down(x, y, bounds));
        sidebar.set_drives(Vec::new());
        sidebar.on_lbutton_up(x, y);
        assert_eq!(*opened.lock().unwrap(), ["Home"]);
    }
}
