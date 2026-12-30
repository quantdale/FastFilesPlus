//! Virtualized 60-120 FPS Direct2D file surface (`FileListView.*`).
//!
//! Supports `Details` (default with resizable/sortable headers & proportional
//! folder size bars), `ExtraLargeIcons`, `LargeIcons`, `MediumIcons`,
//! `SmallIcons`, `List`, and `Tiles`; multi-term search highlight; draggable
//! scrollbar; rubber-band marquee; inline F2 `EDIT` rename; Unicode type-ahead;
//! OLE drag initiation & drop-target highlighting; and UIA node export.

use crate::app_messages::K_WM_APP_RENAME_EDIT_ACTION;
use std::collections::{BTreeSet, HashMap};

use ff_ui_core::explorer_types::{
    ExplorerFileItem, ExplorerSortField, FileDisplayMode, SearchMatchTier,
};
use ff_ui_core::preview_model::K_CLOUD_PLACEHOLDER_ATTRIBUTES;
use ff_ui_core::seams::uia_identity::{uia_hash_str, uia_item_identity_hash};
use ff_ui_core::selection_model::{
    apply_keyboard_focus_move, apply_selection_click, list_focus_target, select_all_items,
};
use ff_ui_core::ui_theme::{ColorF, RectF, UiMetrics, UiTheme};
use ff_ui_win32::d2d_renderer::{D2DRenderer, TextStyle};
use ff_ui_win32::guards::{OwnedHbrush, OwnedHfont, SubclassGuard};
use ff_ui_win32::ui_style::{
    draw_rounded_rect, draw_text_centered, fill_rounded_rect, to_colorref, to_d2d_color,
    to_d2d_rect,
};
use ff_ui_win32::uia_bridge::{
    UiaActionBinding, UiaNodeDescriptor, UiaNodeKey, UiaSurfaceNamespace,
};
use ff_ui_win32::util::{from_wide_null, to_wide, to_wide_null};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_DRAW_TEXT_OPTIONS_CLIP, ID2D1Brush, ID2D1DeviceContext,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Gdi::{
    CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
    FF_DONTCARE, FW_NORMAL, HDC, OUT_DEFAULT_PRECIS, PROOF_QUALITY, SetBkColor, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ExpandCollapseState_LeafNode, UIA_ButtonControlTypeId,
    UIA_ListControlTypeId, UIA_ListItemControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, SetFocus, VK_BACK, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, ES_AUTOHSCROLL, ES_CENTER, ES_LEFT, GetWindowTextLengthW,
    GetWindowTextW, HCURSOR, HMENU, IDC_ARROW, IDC_SIZEWE, IsWindow, LoadCursorW, MoveWindow,
    PostMessageW, SW_SHOW, SendMessageW, ShowWindow, WM_CHAR, WM_GETDLGCODE, WM_KEYDOWN,
    WM_KILLFOCUS, WM_SETFONT, WS_BORDER, WS_CHILD, WS_VISIBLE,
};
use windows_core::{HSTRING, Interface, PCWSTR};

use crate::shell::explorer_chrome::ScreenPoint;
use crate::shell::helpers::{
    K_GLYPH_FILE, K_GLYPH_FOLDER, NaturalSortKey, fit_rect, format_filetime, format_size,
    is_thumbnail_eligible_extension, shared_natural_prefix,
};
use crate::shell::icon_cache::{IconCache, K_FOLDER_ICON_KEY, icon_key_for_extension};
use crate::shell::thumbnail_cache::{ContentRevision, ThumbnailCache};

const K_ROW_HORIZONTAL_INSET: f32 = 6.0;
const K_ROW_VERTICAL_INSET: f32 = 1.0;
const K_ROW_CORNER_RADIUS: f32 = UiMetrics::RADIUS_CONTROL;
const K_ROW_HEIGHT_COMPACT: f32 = 28.0;
const K_CHECKBOX_COL_WIDTH: f32 = 28.0;
const K_CHECKBOX_SIZE: f32 = 16.0;
const K_SCROLLBAR_TRACK_WIDTH: f32 = 14.0;
const K_SCROLLBAR_MIN_THUMB: f32 = 28.0;
const K_DRAG_THRESHOLD_DIP: f32 = 6.0;
const K_MARQUEE_THRESHOLD_DIP: f32 = 4.0;
const K_DIVIDER_HIT_HALF_WIDTH: f32 = 4.0;
const K_MARQUEE_AUTO_SCROLL_MARGIN: f32 = 28.0;
const K_TYPE_AHEAD_TIMEOUT_MS: u64 = 1100;
/// Timer the list starts on its parent window while text typed ahead is shown. The parent then
/// calls [`FileListView::clear_expired_type_ahead`].
pub const K_TIMER_TYPE_AHEAD: usize = 6;
const K_RENAME_SUBCLASS_ID: usize = 0xFF22;
const EM_SETSEL_MSG: u32 = 0x00B1;
const DLGC_WANTALLKEYS_VAL: isize = 0x0004;

const K_COL_PREFERRED_WIDTHS: [f32; 5] = [340.0, 156.0, 136.0, 108.0, 240.0];
const K_COL_MIN_WIDTHS: [f32; 5] = [140.0, 110.0, 80.0, 76.0, 120.0];
const K_COL_MAX_WIDTH: f32 = 1200.0;

#[derive(Debug, Clone, Copy, Default)]
struct GridMetrics {
    cell_width: f32,
    cell_height: f32,
    gap_x: f32,
    gap_y: f32,
    pad_x: f32,
    pad_y: f32,
    columns: usize,
    content_height: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct ColumnLayout {
    visible_count: usize,
    left: [f32; 5],
    right: [f32; 5],
    checkbox_left: f32,
    checkbox_right: f32,
}

impl ColumnLayout {
    fn is_shown(&self, column: usize) -> bool {
        self.right[column] > self.left[column]
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ScrollbarGeometry {
    visible: bool,
    track: RectF,
    thumb: RectF,
    max_scroll_y: f32,
}

#[derive(Clone, Copy)]
enum RenameEditAction {
    Commit,
    Cancel,
}

#[derive(Clone)]
struct RenameSubclassState {
    owner_hwnd: isize,
    action_tx: std::sync::mpsc::Sender<RenameEditAction>,
    handled: bool,
}

/// Callbacks emitted by [`FileListView`] to [`WindowShell`].
#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct FileListCallbacks {
    pub on_activate_item: Option<Box<dyn Fn(&ExplorerFileItem)>>,
    pub on_selection_changed: Option<Box<dyn Fn()>>,
    pub on_sort_changed: Option<Box<dyn Fn(ExplorerSortField, bool)>>,
    pub on_start_drag: Option<Box<dyn Fn(&[String])>>,
    pub on_context_menu: Option<Box<dyn Fn(Option<usize>, ScreenPoint)>>,
    pub on_navigate_up: Option<Box<dyn Fn()>>,
    pub on_rename_item: Option<Box<dyn Fn(&ExplorerFileItem, &str)>>,
    pub on_search_everywhere: Option<Box<dyn Fn()>>,
    pub on_empty_action: Option<Box<dyn Fn()>>,
    pub on_request_repaint: Option<Box<dyn Fn()>>,
}

/// Stable identity for preserving selection, focus, anchor, and active inline rename
/// across same-folder refreshes without ever retargeting a replacement at the same path (R1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowIdentity {
    Indexed {
        volume_row_id: i64,
        frn: u64,
        frn_high: u64,
    },
    Path(String),
}

fn has_index_identity(item: &ExplorerFileItem) -> bool {
    item.volume_row_id != 0 && (item.frn != 0 || item.frn_high != 0)
}

impl RowIdentity {
    #[must_use]
    pub fn from_item(item: &ExplorerFileItem) -> Self {
        if has_index_identity(item) {
            Self::Indexed {
                volume_row_id: item.volume_row_id,
                frn: item.frn,
                frn_high: item.frn_high,
            }
        } else {
            Self::Path(item.full_path.to_lowercase())
        }
    }
}

/// Distinguishes full navigation (reset scroll/selection/edit) from same-folder refresh
/// (preserve surviving interaction state by stable identity) (R1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListReplaceMode {
    Navigation,
    SameFolderRefresh,
}

/// Outcome of a list replacement so callers can synchronize inspector/UIA/commands accurately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListRefreshOutcome {
    pub selection_changed: bool,
    pub focus_changed: bool,
    pub rename_cancelled: bool,
    pub rename_reindexed: bool,
}

/// Cached O(1) list and selection summary maintained incrementally across mutations (R3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileListSummary {
    pub total_items: usize,
    pub total_files: usize,
    pub total_folders: usize,
    pub total_file_bytes: u64,
    pub total_known_folder_bytes: u64,
    pub total_unknown_folder_count: usize,
    pub selected_count: usize,
    pub selected_files: usize,
    pub selected_folders: usize,
    pub selected_file_bytes: u64,
    pub selected_known_folder_bytes: u64,
    pub selected_unknown_folder_count: usize,
}

/// Virtualized 60-120 FPS Direct2D file list and icon grid view.
pub struct FileListView {
    pub callbacks: FileListCallbacks,

    items: Vec<ExplorerFileItem>,
    path_to_index: HashMap<String, usize>,
    max_folder_size_bytes: u64,
    summary: FileListSummary,
    /// Selected as soon as a listing contains it.
    awaited_selection: Option<String>,
    replacement_count: u64,
    uia_structure_revision: u64,

    display_mode: FileDisplayMode,
    compact_mode: bool,
    show_checkboxes: bool,
    show_folder_size_bars: bool,
    sort_field: ExplorerSortField,
    sort_ascending: bool,
    folders_first: bool,
    natural_sort: bool,
    search_mode: bool,
    search_query: String,
    search_scope_everywhere: bool,
    highlight_terms: Vec<String>,
    loading: bool,
    is_focused: bool,
    custom_empty_headline: String,
    custom_empty_action_label: String,

    col_widths: [f32; 5],
    user_resized_columns: bool,
    resizing_column: Option<usize>,
    resize_start_x: f32,
    resize_start_width: f32,

    selected: BTreeSet<usize>,
    anchor_index: Option<usize>,
    focused_index: Option<usize>,
    drop_target_index: Option<usize>,

    hovered_index: Option<usize>,
    hovered_checkbox: bool,
    hovered_header_checkbox: bool,
    hovered_header_col: Option<usize>,
    hovered_divider_col: Option<usize>,
    hovered_scrollbar: bool,
    hovered_empty_action: bool,
    pressed_empty_action: bool,

    scroll_y: f32,
    scrollbar_dragging: bool,
    scrollbar_drag_offset_y: f32,

    pending_drag: bool,
    pending_drag_index: Option<usize>,
    deferred_collapse_index: Option<usize>,
    /// Row of the last left press. A double-click only opens this row.
    clicked_index: Option<usize>,
    drag_start_x: f32,
    drag_start_y: f32,

    marquee_pending: bool,
    marquee_active: bool,
    marquee_ctrl: bool,
    marquee_shift: bool,
    marquee_clicked_row: Option<usize>,
    marquee_start_x: f32,
    marquee_start_content_y: f32,
    marquee_current_x: f32,
    marquee_current_y: f32,
    marquee_current_content_y: f32,
    marquee_base_selection: BTreeSet<usize>,

    type_ahead_buffer: String,
    type_ahead_timestamp_ms: u64,

    parent_hwnd: isize,
    last_bounds: RectF,
    last_dpi_scale: f32,
    last_dark_theme: bool,

    rename_edit: isize,
    _rename_subclass: Option<SubclassGuard<RenameSubclassState>>,
    rename_action_rx: Option<std::sync::mpsc::Receiver<RenameEditAction>>,
    rename_font: Option<OwnedHfont>,
    rename_bg_brush: Option<OwnedHbrush>,
    rename_bg_color: u32,
    rename_index: Option<usize>,
    rename_identity: Option<RowIdentity>,
    rename_created_time: u64,
    rename_is_directory: bool,
    rename_draft_text: Option<String>,
    in_rename_transition: bool,

    dwrite_factory: Option<IDWriteFactory>,
    body_left_format: Option<IDWriteTextFormat>,
    body_right_format: Option<IDWriteTextFormat>,
    caption_right_format: Option<IDWriteTextFormat>,
    icon_label_wrap_format: Option<IDWriteTextFormat>,
    empty_title_format: Option<IDWriteTextFormat>,
}

impl Default for FileListView {
    fn default() -> Self {
        Self::new()
    }
}

impl FileListView {
    #[must_use]
    pub fn new() -> Self {
        Self {
            callbacks: FileListCallbacks::default(),
            items: Vec::new(),
            path_to_index: HashMap::new(),
            max_folder_size_bytes: 0,
            summary: FileListSummary::default(),
            replacement_count: 0,
            awaited_selection: None,
            uia_structure_revision: 0,
            display_mode: FileDisplayMode::Details,
            compact_mode: false,
            show_checkboxes: false,
            show_folder_size_bars: true,
            sort_field: ExplorerSortField::Name,
            sort_ascending: true,
            folders_first: true,
            natural_sort: true,
            search_mode: false,
            search_query: String::new(),
            search_scope_everywhere: false,
            highlight_terms: Vec::new(),
            loading: false,
            is_focused: true,
            custom_empty_headline: String::new(),
            custom_empty_action_label: String::new(),
            col_widths: K_COL_PREFERRED_WIDTHS,
            user_resized_columns: false,
            resizing_column: None,
            resize_start_x: 0.0,
            resize_start_width: 0.0,
            selected: BTreeSet::new(),
            anchor_index: None,
            focused_index: None,
            drop_target_index: None,
            hovered_index: None,
            hovered_checkbox: false,
            hovered_header_checkbox: false,
            hovered_header_col: None,
            hovered_divider_col: None,
            hovered_scrollbar: false,
            hovered_empty_action: false,
            pressed_empty_action: false,
            scroll_y: 0.0,
            scrollbar_dragging: false,
            scrollbar_drag_offset_y: 0.0,
            pending_drag: false,
            pending_drag_index: None,
            deferred_collapse_index: None,
            clicked_index: None,
            drag_start_x: 0.0,
            drag_start_y: 0.0,
            marquee_pending: false,
            marquee_active: false,
            marquee_ctrl: false,
            marquee_shift: false,
            marquee_clicked_row: None,
            marquee_start_x: 0.0,
            marquee_start_content_y: 0.0,
            marquee_current_x: 0.0,
            marquee_current_y: 0.0,
            marquee_current_content_y: 0.0,
            marquee_base_selection: BTreeSet::new(),
            type_ahead_buffer: String::new(),
            type_ahead_timestamp_ms: 0,
            parent_hwnd: 0,
            last_bounds: RectF::default(),
            last_dpi_scale: 1.0,
            last_dark_theme: false,
            rename_edit: 0,
            _rename_subclass: None,
            rename_action_rx: None,
            rename_font: None,
            rename_bg_brush: None,
            rename_bg_color: 0,
            rename_index: None,
            rename_identity: None,
            rename_created_time: 0,
            rename_is_directory: false,
            rename_draft_text: None,
            in_rename_transition: false,
            dwrite_factory: None,
            body_left_format: None,
            body_right_format: None,
            caption_right_format: None,
            icon_label_wrap_format: None,
            empty_title_format: None,
        }
    }

    /// Parses whitespace/quote-delimited highlight terms, ignoring structured filter prefixes.
    #[must_use]
    pub fn parse_highlight_terms(query: &str) -> Vec<String> {
        let mut terms = Vec::new();
        let chars: Vec<char> = query.chars().collect();
        let n = chars.len();
        let mut i = 0usize;
        while i < n {
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            if i >= n {
                break;
            }
            let mut token = String::new();
            if chars[i] == '"' {
                i += 1;
                while i < n && chars[i] != '"' {
                    token.push(chars[i]);
                    i += 1;
                }
                if i < n && chars[i] == '"' {
                    i += 1;
                }
            } else {
                while i < n && !chars[i].is_whitespace() {
                    token.push(chars[i]);
                    i += 1;
                }
                if is_structured_filter_token(&token) {
                    continue;
                }
            }
            let trimmed = token.trim_matches(['*', '?']).to_owned();
            if !trimmed.is_empty() {
                terms.push(trimmed);
            }
        }
        terms
    }

    /// Computes merged UTF-16 code-unit highlight spans `(start, len)` in `text`.
    #[must_use]
    pub fn find_highlight_spans(text: &str, terms: &[String]) -> Vec<(usize, usize)> {
        if text.is_empty() || terms.is_empty() {
            return Vec::new();
        }
        let text_u16: Vec<u16> = text.encode_utf16().collect();
        let mut raw_spans: Vec<(usize, usize)> = Vec::new();
        for term in terms {
            if term.is_empty() {
                continue;
            }
            let term_u16: Vec<u16> = term.encode_utf16().collect();
            if term_u16.is_empty() || term_u16.len() > text_u16.len() {
                continue;
            }
            let mut pos = 0usize;
            while pos + term_u16.len() <= text_u16.len() {
                if ff_search::needle::ordinal_equal_u16(
                    &text_u16[pos..pos + term_u16.len()],
                    &term_u16,
                ) {
                    raw_spans.push((pos, pos + term_u16.len()));
                    pos += term_u16.len();
                } else {
                    pos += 1;
                }
            }
        }
        if raw_spans.is_empty() {
            return Vec::new();
        }
        raw_spans.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw_spans.len());
        for (s, e) in raw_spans {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        merged
            .into_iter()
            .map(|(s, e)| (s, e.saturating_sub(s)))
            .collect()
    }

    pub fn set_items(&mut self, items: Vec<ExplorerFileItem>, preserve_selection: bool) {
        let mode = if preserve_selection {
            ListReplaceMode::SameFolderRefresh
        } else {
            ListReplaceMode::Navigation
        };
        let _ = self.replace_items(items, mode);
    }

    /// Replaces the displayed items using explicit navigation vs. same-folder refresh
    /// semantics, preserving surviving selection, anchor, focus, scroll offset, and
    /// active inline rename by stable identity on same-folder refresh (R1).
    pub fn replace_items(
        &mut self,
        items: Vec<ExplorerFileItem>,
        mode: ListReplaceMode,
    ) -> ListRefreshOutcome {
        let outcome = self.replace_items_only(items, mode);
        if let Some(path) = self.awaited_selection.take() {
            if self.path_to_index.contains_key(&path.to_lowercase()) {
                self.select_by_path(&path, true);
            } else if self.items.is_empty() || mode == ListReplaceMode::SameFolderRefresh {
                self.awaited_selection = Some(path);
            }
        }
        outcome
    }

    /// Selects `full_path` now if it is listed, otherwise once a listing brings it.
    pub fn select_when_listed(&mut self, full_path: &str) {
        self.awaited_selection = None;
        if self.path_to_index.contains_key(&full_path.to_lowercase()) {
            self.select_by_path(full_path, true);
        } else {
            self.awaited_selection = Some(full_path.to_owned());
        }
    }

    /// Forgets the last press, so that neither its release, a later move nor a second click
    /// acts on a row other than the pressed one.
    fn forget_press(&mut self) {
        self.pending_drag = false;
        self.pending_drag_index = None;
        self.deferred_collapse_index = None;
        self.clicked_index = None;
    }

    fn replace_items_only(
        &mut self,
        items: Vec<ExplorerFileItem>,
        mode: ListReplaceMode,
    ) -> ListRefreshOutcome {
        self.replacement_count = self.replacement_count.saturating_add(1);
        self.uia_structure_revision = self.uia_structure_revision.wrapping_add(1);
        let mut outcome = ListRefreshOutcome::default();

        let preserve = mode == ListReplaceMode::SameFolderRefresh;
        if mode == ListReplaceMode::Navigation {
            self.type_ahead_buffer.clear();
        }
        let prev_selected_ids: Vec<RowIdentity> = if preserve && !self.selected.is_empty() {
            self.selected
                .iter()
                .filter_map(|&idx| self.items.get(idx).map(RowIdentity::from_item))
                .collect()
        } else {
            Vec::new()
        };
        let prev_anchor_id = if preserve {
            self.anchor_index
                .and_then(|idx| self.items.get(idx).map(RowIdentity::from_item))
        } else {
            None
        };
        let prev_focus_id = if preserve {
            self.focused_index
                .and_then(|idx| self.items.get(idx).map(RowIdentity::from_item))
        } else {
            None
        };
        let row_id = |idx: usize| self.items.get(idx).map(RowIdentity::from_item);
        let prev_clicked_id = self.clicked_index.and_then(row_id);
        let prev_marquee_base_ids: Vec<RowIdentity> = if preserve {
            self.marquee_base_selection
                .iter()
                .filter_map(|&idx| row_id(idx))
                .collect()
        } else {
            Vec::new()
        };
        let prev_rename_active = self.is_renaming();
        let prev_rename_idx = self.rename_index;
        let prev_rename_id = if preserve && prev_rename_active {
            self.rename_identity.clone().or_else(|| {
                prev_rename_idx.and_then(|idx| self.items.get(idx).map(RowIdentity::from_item))
            })
        } else {
            None
        };
        let prev_rename_created = self.rename_created_time;
        let prev_rename_is_dir = self.rename_is_directory;

        if !preserve && prev_rename_active {
            self.cancel_inline_rename();
            outcome.rename_cancelled = true;
        }

        let prev_selected_count = self.selected.len();
        let prev_focused = self.focused_index;

        // Rows read from disk have no index identity. Where such a row takes the place of an
        // indexed one, the path has to do, unless it is plainly another item.
        let prev_facts: HashMap<RowIdentity, (String, bool, u64)> =
            if preserve && items.iter().any(|item| !has_index_identity(item)) {
                self.selected
                    .iter()
                    .chain(&self.anchor_index)
                    .chain(&self.focused_index)
                    .chain(&self.clicked_index)
                    .chain(&self.marquee_base_selection)
                    .chain(&self.rename_index)
                    .filter_map(|&idx| self.items.get(idx))
                    .filter(|item| has_index_identity(item))
                    .map(|item| {
                        (
                            RowIdentity::from_item(item),
                            (
                                item.full_path.to_lowercase(),
                                item.is_directory,
                                item.created_time,
                            ),
                        )
                    })
                    .collect()
            } else {
                HashMap::new()
            };

        // A rename is remembered by the identity it began with, which its row may have lost before.
        let mut prev_facts = prev_facts;
        if let (Some(id), Some(item)) = (
            &prev_rename_id,
            prev_rename_idx.and_then(|idx| self.items.get(idx)),
        ) {
            prev_facts.entry(id.clone()).or_insert_with(|| {
                (
                    item.full_path.to_lowercase(),
                    item.is_directory,
                    item.created_time,
                )
            });
        }

        self.items = items;
        self.path_to_index.clear();
        self.path_to_index.reserve(self.items.len());
        self.max_folder_size_bytes = 0;

        let need_id_map = !prev_selected_ids.is_empty()
            || prev_anchor_id.is_some()
            || prev_focus_id.is_some()
            || prev_clicked_id.is_some()
            || !prev_marquee_base_ids.is_empty()
            || prev_rename_id.is_some();
        let mut indexed_to_pos: HashMap<(i64, u64, u64), usize> = if need_id_map {
            HashMap::with_capacity(self.items.len())
        } else {
            HashMap::new()
        };

        let mut summary = FileListSummary {
            total_items: self.items.len(),
            ..Default::default()
        };

        for (i, item) in self.items.iter().enumerate() {
            self.path_to_index.insert(item.full_path.to_lowercase(), i);
            if need_id_map && has_index_identity(item) {
                indexed_to_pos.insert((item.volume_row_id, item.frn, item.frn_high), i);
            }
            if item.is_directory {
                summary.total_folders += 1;
                if item.folder_size_known {
                    summary.total_known_folder_bytes = summary
                        .total_known_folder_bytes
                        .saturating_add(item.folder_size_bytes);
                    if item.folder_size_bytes > self.max_folder_size_bytes {
                        self.max_folder_size_bytes = item.folder_size_bytes;
                    }
                } else {
                    summary.total_unknown_folder_count += 1;
                }
            } else {
                summary.total_files += 1;
                summary.total_file_bytes = summary.total_file_bytes.saturating_add(item.size_bytes);
            }
        }

        let resolve_identity = |id: &RowIdentity| -> Option<usize> {
            match id {
                RowIdentity::Indexed {
                    volume_row_id,
                    frn,
                    frn_high,
                } => indexed_to_pos
                    .get(&(*volume_row_id, *frn, *frn_high))
                    .copied()
                    .or_else(|| {
                        let (path, is_directory, created) = prev_facts.get(id)?;
                        let idx = *self.path_to_index.get(path)?;
                        let row = &self.items[idx];
                        (!has_index_identity(row)
                            && row.is_directory == *is_directory
                            && *created != 0
                            && row.created_time == *created)
                            .then_some(idx)
                    }),
                RowIdentity::Path(p) => self.path_to_index.get(p).copied(),
            }
        };

        let prev_selected_set = if preserve {
            Some(std::mem::take(&mut self.selected))
        } else {
            self.selected.clear();
            None
        };
        self.anchor_index = None;
        self.focused_index = None;
        self.hovered_index = None;
        self.drop_target_index = None;

        let clicked_index = prev_clicked_id.as_ref().and_then(resolve_identity);
        self.marquee_base_selection = prev_marquee_base_ids
            .iter()
            .filter_map(resolve_identity)
            .collect();
        if !preserve {
            self.marquee_pending = false;
            self.marquee_active = false;
        }

        if preserve {
            for id in &prev_selected_ids {
                if let Some(idx) = resolve_identity(id)
                    && self.selected.insert(idx)
                {
                    add_item_to_selection_summary(&mut summary, &self.items[idx]);
                }
            }
            self.anchor_index = prev_anchor_id.as_ref().and_then(resolve_identity);
            self.focused_index = prev_focus_id.as_ref().and_then(resolve_identity);
            if self.focused_index.is_none() {
                self.focused_index = self
                    .anchor_index
                    .or_else(|| self.selected.iter().next().copied());
            }
            if self.anchor_index.is_none() {
                self.anchor_index = self.focused_index;
            }

            if prev_rename_active {
                let matched_rename_idx = prev_rename_id.as_ref().and_then(|id| match id {
                    RowIdentity::Indexed { .. } => resolve_identity(id),
                    RowIdentity::Path(p) => self.path_to_index.get(p).copied().filter(|&idx| {
                        let candidate = &self.items[idx];
                        // Never transfer a degraded-path rename onto an indexed or replaced entry.
                        candidate.volume_row_id == 0
                            && candidate.is_directory == prev_rename_is_dir
                            && candidate.created_time == prev_rename_created
                    }),
                });
                if let Some(new_idx) = matched_rename_idx {
                    if prev_rename_idx != Some(new_idx) {
                        outcome.rename_reindexed = true;
                    }
                    self.rename_index = Some(new_idx);
                    if self.rename_edit != 0 {
                        self.update_inline_rename_bounds(self.last_bounds, self.last_dpi_scale);
                    }
                } else {
                    self.cancel_inline_rename();
                    outcome.rename_cancelled = true;
                }
            }

            self.clamp_scroll_y(self.last_bounds);
            let surviving_changed = prev_selected_set.as_ref() != Some(&self.selected)
                || prev_selected_ids.len() != self.selected.len();
            outcome.selection_changed = surviving_changed;
            outcome.focus_changed = prev_focused != self.focused_index;
        } else {
            self.scroll_y = 0.0;
            outcome.selection_changed = prev_selected_count > 0;
            outcome.focus_changed = prev_focused.is_some();
        }

        if preserve && clicked_index.is_some() {
            self.pending_drag_index = self.pending_drag_index.and(clicked_index);
            self.deferred_collapse_index = self.deferred_collapse_index.and(clicked_index);
        } else {
            self.forget_press();
        }
        self.clicked_index = clicked_index;

        self.summary = summary;
        outcome
    }

    /// Sorts the displayed items in place via index permutation without cloning a
    /// single `ExplorerFileItem`, preserving selection, anchor, focus, and active
    /// inline rename at their new row indices (R3).
    pub fn sort_in_place(&mut self, field: ExplorerSortField, ascending: bool) {
        self.sort_field = field;
        self.sort_ascending = ascending;
        let len = self.items.len();
        if len <= 1 {
            return;
        }
        self.uia_structure_revision = self.uia_structure_revision.wrapping_add(1);

        let mut order: Vec<u32> = compute_sort_permutation(
            &self.items,
            field,
            ascending,
            self.folders_first,
            self.natural_sort,
        );
        let mut inv = vec![0u32; len];
        for (dst, &src) in order.iter().enumerate() {
            inv[src as usize] = dst as u32;
        }

        apply_permutation_in_place(&mut self.items, &mut order);

        for idx in self.path_to_index.values_mut() {
            *idx = inv[*idx] as usize;
        }
        if !self.selected.is_empty() {
            let mut remapped = BTreeSet::new();
            for &old_idx in &self.selected {
                remapped.insert(inv[old_idx] as usize);
            }
            self.selected = remapped;
        }
        if let Some(a) = self.anchor_index {
            self.anchor_index = Some(inv[a] as usize);
        }
        if let Some(f) = self.focused_index {
            self.focused_index = Some(inv[f] as usize);
        }
        for index in [
            &mut self.clicked_index,
            &mut self.pending_drag_index,
            &mut self.deferred_collapse_index,
        ] {
            *index = index.map(|i| inv[i] as usize);
        }
        self.marquee_base_selection = self
            .marquee_base_selection
            .iter()
            .map(|&i| inv[i] as usize)
            .collect();
        if let Some(r) = self.rename_index {
            let new_r = inv[r] as usize;
            self.rename_index = Some(new_r);
            if self.rename_edit != 0 {
                self.update_inline_rename_bounds(self.last_bounds, self.last_dpi_scale);
            }
        }
        self.hovered_index = None;
        self.drop_target_index = None;
    }

    #[must_use]
    pub const fn summary(&self) -> FileListSummary {
        self.summary
    }

    #[must_use]
    pub const fn replacement_count(&self) -> u64 {
        self.replacement_count
    }

    #[must_use]
    pub const fn uia_structure_revision(&self) -> u64 {
        self.uia_structure_revision
    }

    #[must_use]
    pub const fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    pub fn set_scroll_y_for_test(&mut self, y: f32) {
        self.scroll_y = y.max(0.0);
    }

    #[must_use]
    pub const fn anchor_index(&self) -> Option<usize> {
        self.anchor_index
    }

    #[must_use]
    pub const fn rename_index(&self) -> Option<usize> {
        self.rename_index
    }

    #[must_use]
    pub fn single_selected_item(&self) -> Option<&ExplorerFileItem> {
        if self.selected.len() != 1 {
            return None;
        }
        self.selected
            .iter()
            .next()
            .and_then(|&idx| self.items.get(idx))
    }

    /// Recomputes [`FileListSummary`] from scratch for invariant verification tests.
    #[must_use]
    pub fn recompute_summary_oracle(&self) -> FileListSummary {
        let mut s = FileListSummary {
            total_items: self.items.len(),
            ..Default::default()
        };
        for (idx, item) in self.items.iter().enumerate() {
            if item.is_directory {
                s.total_folders += 1;
                if item.folder_size_known {
                    s.total_known_folder_bytes = s
                        .total_known_folder_bytes
                        .saturating_add(item.folder_size_bytes);
                } else {
                    s.total_unknown_folder_count += 1;
                }
            } else {
                s.total_files += 1;
                s.total_file_bytes = s.total_file_bytes.saturating_add(item.size_bytes);
            }
            if self.selected.contains(&idx) {
                add_item_to_selection_summary(&mut s, item);
            }
        }
        s
    }

    /// Starts a headless inline rename draft on the single selected item for deterministic
    /// unit tests without creating a Win32 `EDIT` HWND.
    #[cfg(test)]
    pub fn begin_inline_rename_draft_for_test(&mut self, draft: &str) -> bool {
        let Some(&idx) = self.selected.iter().next() else {
            return false;
        };
        if self.selected.len() != 1 || idx >= self.items.len() {
            return false;
        }
        self.rename_index = Some(idx);
        self.rename_identity = Some(RowIdentity::from_item(&self.items[idx]));
        self.rename_created_time = self.items[idx].created_time;
        self.rename_is_directory = self.items[idx].is_directory;
        self.rename_draft_text = Some(draft.to_owned());
        true
    }

    #[cfg(test)]
    #[must_use]
    pub fn rename_draft_text_for_test(&self) -> Option<&str> {
        self.rename_draft_text.as_deref()
    }

    pub fn update_folder_size(
        &mut self,
        full_path: &str,
        folder_size_bytes: u64,
        item_count: u64,
    ) -> bool {
        let Some(&idx) = self.path_to_index.get(&full_path.to_lowercase()) else {
            return false;
        };
        let Some(item) = self.items.get_mut(idx) else {
            return false;
        };
        if !item.is_directory {
            return false;
        }
        let was_known = item.folder_size_known;
        let prev_bytes = item.folder_size_bytes;
        item.folder_size_known = true;
        item.folder_size_bytes = folder_size_bytes;
        item.folder_item_count = item_count;
        if folder_size_bytes > self.max_folder_size_bytes {
            self.max_folder_size_bytes = folder_size_bytes;
        }
        self.update_folder_size_summary_delta(idx, was_known, prev_bytes, folder_size_bytes);
        true
    }

    pub fn update_folder_size_for_identity(
        &mut self,
        full_path: &str,
        volume_row_id: i64,
        frn_low: u64,
        frn_high: u64,
        folder_size_bytes: u64,
        item_count: u64,
    ) -> bool {
        let Some(&idx) = self.path_to_index.get(&full_path.to_lowercase()) else {
            return false;
        };
        let Some(item) = self.items.get_mut(idx) else {
            return false;
        };
        if !item.is_directory
            || item.volume_row_id != volume_row_id
            || item.frn != frn_low
            || item.frn_high != frn_high
        {
            return false;
        }
        let was_known = item.folder_size_known;
        let prev_bytes = item.folder_size_bytes;
        item.folder_size_known = true;
        item.folder_size_bytes = folder_size_bytes;
        item.folder_item_count = item_count;
        if folder_size_bytes > self.max_folder_size_bytes {
            self.max_folder_size_bytes = folder_size_bytes;
        }
        self.update_folder_size_summary_delta(idx, was_known, prev_bytes, folder_size_bytes);
        true
    }

    #[must_use]
    pub fn items(&self) -> &[ExplorerFileItem] {
        &self.items
    }

    #[must_use]
    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    pub fn set_display_mode(&mut self, mode: FileDisplayMode) {
        if self.display_mode != mode {
            self.cancel_inline_rename();
            self.display_mode = mode;
            self.scroll_y = 0.0;
            self.uia_structure_revision = self.uia_structure_revision.wrapping_add(1);
        }
    }

    #[must_use]
    pub const fn display_mode(&self) -> FileDisplayMode {
        self.display_mode
    }

    pub fn set_compact_mode(&mut self, compact: bool) {
        if self.compact_mode != compact {
            self.compact_mode = compact;
            self.uia_structure_revision = self.uia_structure_revision.wrapping_add(1);
        }
    }

    pub fn set_show_checkboxes(&mut self, show: bool) {
        self.show_checkboxes = show;
    }

    pub fn set_show_folder_size_bars(&mut self, show: bool) {
        self.show_folder_size_bars = show;
    }

    pub fn set_sort(&mut self, field: ExplorerSortField, ascending: bool) {
        self.sort_field = field;
        self.sort_ascending = ascending;
    }

    /// Configures folder-grouping and natural-sort preferences committed from Settings (E2).
    /// Returns `true` if either preference changed.
    pub fn set_sort_options(&mut self, folders_first: bool, natural_sort: bool) -> bool {
        let changed = self.folders_first != folders_first || self.natural_sort != natural_sort;
        self.folders_first = folders_first;
        self.natural_sort = natural_sort;
        changed
    }

    #[must_use]
    pub const fn folders_first(&self) -> bool {
        self.folders_first
    }

    #[must_use]
    pub const fn natural_sort(&self) -> bool {
        self.natural_sort
    }

    #[must_use]
    pub const fn sort_field(&self) -> ExplorerSortField {
        self.sort_field
    }

    #[must_use]
    pub const fn sort_ascending(&self) -> bool {
        self.sort_ascending
    }

    /// Ends a mouse gesture whose button release will never arrive, without its click.
    pub fn cancel_pointer_gesture(&mut self) {
        self.resizing_column = None;
        self.scrollbar_dragging = false;
        self.pending_drag = false;
        self.pending_drag_index = None;
        self.pressed_empty_action = false;
        self.deferred_collapse_index = None;
        self.marquee_pending = false;
        self.marquee_active = false;
    }

    #[must_use]
    pub const fn is_marquee_or_scrollbar_dragging(&self) -> bool {
        self.marquee_active || self.scrollbar_dragging
    }

    pub fn sort_items(items: &mut [ExplorerFileItem], field: ExplorerSortField, ascending: bool) {
        Self::sort_items_with_options(items, field, ascending, true, true);
    }

    pub fn sort_items_with_options(
        items: &mut [ExplorerFileItem],
        field: ExplorerSortField,
        ascending: bool,
        folders_first: bool,
        natural_sort: bool,
    ) {
        if items.len() <= 1 {
            return;
        }
        // For larger lists, sort compact keys + indices so O(N log N) never moves 200+ byte
        // `ExplorerFileItem` structs, then apply the permutation in-place in O(N) swaps.
        if items.len() >= 128 && matches!(field, ExplorerSortField::Name | ExplorerSortField::Path)
        {
            let mut order =
                compute_text_sort_permutation(items, field, ascending, folders_first, natural_sort);
            apply_permutation_in_place(items, &mut order);
            return;
        }
        let order = ListSortOrder {
            field,
            ascending,
            folders_first,
            natural_sort,
        };
        items.sort_by(|a, b| order.compare(&SortRowRef::from(a), &SortRowRef::from(b)));
    }

    /// The complete order this list displays its rows in.
    #[must_use]
    pub const fn sort_order(&self) -> ListSortOrder {
        ListSortOrder {
            field: self.sort_field,
            ascending: self.sort_ascending,
            folders_first: self.folders_first,
            natural_sort: self.natural_sort,
        }
    }

    pub fn set_search_mode(&mut self, search_mode: bool, query_text: &str, scope_everywhere: bool) {
        if self.search_mode != search_mode {
            self.uia_structure_revision = self.uia_structure_revision.wrapping_add(1);
        }
        self.search_mode = search_mode;
        self.search_query = query_text.to_owned();
        self.search_scope_everywhere = scope_everywhere;
        if search_mode {
            self.highlight_terms = Self::parse_highlight_terms(query_text);
        } else {
            self.highlight_terms.clear();
        }
    }

    pub fn set_highlight_terms(&mut self, terms: Vec<String>) {
        self.highlight_terms = terms;
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether the keyboard position needs an outline of its own: Ctrl+arrows move it without
    /// selecting, and Enter and Ctrl+Space act on it. A single selected item shows it already.
    fn shows_focus_outline(&self, index: usize) -> bool {
        self.is_focused
            && self.focused_index == Some(index)
            && !(self.selected.len() == 1 && self.selected.contains(&index))
    }

    pub fn set_focused(&mut self, focused: bool) {
        self.is_focused = focused;
    }

    pub fn set_empty_state(&mut self, headline: &str, action_label: &str) {
        self.custom_empty_headline = headline.to_owned();
        self.custom_empty_action_label = action_label.to_owned();
    }

    #[must_use]
    pub fn empty_state(&self) -> (&str, &str) {
        (
            self.custom_empty_headline.as_str(),
            self.custom_empty_action_label.as_str(),
        )
    }

    pub fn trigger_empty_action(&self) -> bool {
        if self.custom_empty_action_label.is_empty() {
            return false;
        }
        if self.search_mode {
            if let Some(ref cb) = self.callbacks.on_search_everywhere {
                cb();
                return true;
            }
        } else if let Some(ref cb) = self.callbacks.on_empty_action {
            cb();
            return true;
        }
        false
    }

    #[must_use]
    pub fn selected_indices(&self) -> &BTreeSet<usize> {
        &self.selected
    }

    #[must_use]
    pub fn selected_paths(&self) -> Vec<String> {
        self.selected
            .iter()
            .filter_map(|&idx| self.items.get(idx).map(|it| it.full_path.clone()))
            .collect()
    }

    #[must_use]
    pub fn selected_items(&self) -> Vec<&ExplorerFileItem> {
        self.selected
            .iter()
            .filter_map(|&idx| self.items.get(idx))
            .collect()
    }

    #[must_use]
    pub fn selected_count(&self) -> usize {
        self.selected.len()
    }

    #[must_use]
    pub const fn focused_index(&self) -> Option<usize> {
        self.focused_index
    }

    #[must_use]
    pub const fn selected_total_bytes(&self) -> (u64, bool) {
        (
            self.summary
                .selected_file_bytes
                .saturating_add(self.summary.selected_known_folder_bytes),
            self.summary.selected_unknown_folder_count == 0,
        )
    }

    pub fn select_index(&mut self, index: usize, scroll_into_view: bool) {
        if index >= self.items.len() {
            return;
        }
        self.forget_press();
        self.selected.clear();
        self.selected.insert(index);
        self.clear_selection_summary();
        add_item_to_selection_summary(&mut self.summary, &self.items[index]);
        self.anchor_index = Some(index);
        self.focused_index = Some(index);
        if scroll_into_view {
            self.ensure_index_visible(index);
        }
        self.notify_selection_changed();
    }

    pub fn select_by_path(&mut self, full_path: &str, scroll_into_view: bool) {
        if let Some(&idx) = self.path_to_index.get(&full_path.to_lowercase()) {
            self.select_index(idx, scroll_into_view);
        }
    }

    pub fn add_to_selection(&mut self, index: usize) {
        if index < self.items.len() {
            if self.selected.insert(index) {
                add_item_to_selection_summary(&mut self.summary, &self.items[index]);
            }
            if self.anchor_index.is_none() {
                self.anchor_index = Some(index);
            }
            self.focused_index = Some(index);
            self.notify_selection_changed();
        }
    }

    pub fn remove_from_selection(&mut self, index: usize) {
        if self.selected.remove(&index) {
            if let Some(item) = self.items.get(index) {
                sub_item_from_selection_summary(&mut self.summary, item);
            }
            if self.focused_index == Some(index) {
                self.focused_index = self.selected.iter().next().copied();
            }
            self.notify_selection_changed();
        }
    }

    pub fn set_focus_index(&mut self, index: usize) {
        if index < self.items.len() {
            self.focused_index = Some(index);
            self.ensure_index_visible(index);
        }
    }

    pub fn invoke_index(&mut self, index: usize) {
        if let Some(item) = self.items.get(index).cloned() {
            self.select_index(index, true);
            if let Some(ref cb) = self.callbacks.on_activate_item {
                cb(&item);
            }
        }
    }

    pub fn sort_by_column_index(&mut self, col_idx: usize) {
        let field = sort_field_for_details_col(col_idx);
        let asc = if self.sort_field == field {
            !self.sort_ascending
        } else {
            true
        };
        self.sort_field = field;
        self.sort_ascending = asc;
        if let Some(ref cb) = self.callbacks.on_sort_changed {
            cb(field, asc);
        }
    }

    #[must_use]
    pub fn index_for_uia_identity(&self, item_hash: u64) -> Option<usize> {
        self.items.iter().position(|item| {
            uia_item_identity_hash(item.volume_row_id, item.frn, 0, &item.full_path) == item_hash
        })
    }

    pub fn select_all(&mut self) {
        select_all_items(
            &mut self.selected,
            &mut self.anchor_index,
            &mut self.focused_index,
            self.items.len(),
        );
        self.summary.selected_count = self.summary.total_items;
        self.summary.selected_files = self.summary.total_files;
        self.summary.selected_folders = self.summary.total_folders;
        self.summary.selected_file_bytes = self.summary.total_file_bytes;
        self.summary.selected_known_folder_bytes = self.summary.total_known_folder_bytes;
        self.summary.selected_unknown_folder_count = self.summary.total_unknown_folder_count;
        self.notify_selection_changed();
    }

    pub fn clear_selection(&mut self) {
        if !self.selected.is_empty() {
            self.selected.clear();
            self.clear_selection_summary();
            self.notify_selection_changed();
        }
    }

    pub fn ensure_index_visible(&mut self, index: usize) {
        if index >= self.items.len() || self.last_bounds.height() <= 1.0 {
            return;
        }
        let item_rect = self.get_item_rect(index, self.last_bounds);
        let top_limit = self.list_top(self.last_bounds);
        if item_rect.top < top_limit {
            self.scroll_y = (self.scroll_y - (top_limit - item_rect.top)).max(0.0);
        } else if item_rect.bottom > self.last_bounds.bottom {
            self.scroll_y += item_rect.bottom - self.last_bounds.bottom;
        }
        self.clamp_scroll_y(self.last_bounds);
    }

    #[must_use]
    pub fn get_item_rect(&self, index: usize, bounds: RectF) -> RectF {
        if index >= self.items.len() {
            return RectF::default();
        }
        let list_top = self.list_top(bounds);
        if self.display_mode == FileDisplayMode::Details {
            let rh = self.details_row_height();
            let top = list_top + (index as f32) * rh - self.scroll_y;
            let right = bounds.right
                - if self.compute_scrollbar(bounds).visible {
                    K_SCROLLBAR_TRACK_WIDTH
                } else {
                    0.0
                };
            return RectF::new(
                bounds.left + K_ROW_HORIZONTAL_INSET,
                top + K_ROW_VERTICAL_INSET,
                (right - K_ROW_HORIZONTAL_INSET).max(bounds.left + K_ROW_HORIZONTAL_INSET + 20.0),
                top + rh - K_ROW_VERTICAL_INSET,
            );
        }
        let gm = self.compute_grid_metrics(bounds);
        let row = index / gm.columns;
        let col = index % gm.columns;
        let x = bounds.left + gm.pad_x + (col as f32) * (gm.cell_width + gm.gap_x);
        let y = list_top + gm.pad_y + (row as f32) * (gm.cell_height + gm.gap_y) - self.scroll_y;
        RectF::new(x, y, x + gm.cell_width, y + gm.cell_height)
    }

    #[must_use]
    pub fn hit_test_item(&self, x: f32, y: f32, bounds: RectF) -> Option<usize> {
        let list_top = self.list_top(bounds);
        if y < list_top || y >= bounds.bottom || x < bounds.left || x >= bounds.right {
            return None;
        }
        let sb = self.compute_scrollbar(bounds);
        if sb.visible && sb.track.contains(x, y) {
            return None;
        }
        if self.display_mode == FileDisplayMode::Details {
            let rel_y = y - list_top + self.scroll_y;
            if rel_y < 0.0 {
                return None;
            }
            let idx = (rel_y / self.details_row_height()) as usize;
            if idx < self.items.len() {
                return Some(idx);
            }
            return None;
        }
        let gm = self.compute_grid_metrics(bounds);
        let rel_x = x - (bounds.left + gm.pad_x);
        let rel_y = y - list_top - gm.pad_y + self.scroll_y;
        if rel_x < 0.0 || rel_y < 0.0 {
            return None;
        }
        let stride_x = gm.cell_width + gm.gap_x;
        let stride_y = gm.cell_height + gm.gap_y;
        let col = (rel_x / stride_x) as usize;
        let row = (rel_y / stride_y) as usize;
        if col >= gm.columns
            || (rel_x % stride_x) > gm.cell_width
            || (rel_y % stride_y) > gm.cell_height
        {
            return None;
        }
        let idx = row * gm.columns + col;
        if idx < self.items.len() {
            Some(idx)
        } else {
            None
        }
    }

    pub fn set_drop_target_index(&mut self, index: Option<usize>) {
        self.drop_target_index = index;
    }

    #[must_use]
    pub fn hit_test_drop_folder(&self, x: f32, y: f32, bounds: RectF) -> Option<usize> {
        let idx = self.hit_test_item(x, y, bounds)?;
        if self.items.get(idx).is_some_and(|it| it.is_directory) {
            Some(idx)
        } else {
            None
        }
    }

    #[must_use]
    pub fn has_active_type_ahead(&self) -> bool {
        !self.type_ahead_buffer.is_empty()
    }

    pub fn clear_expired_type_ahead(&mut self, now_ms: u64) -> bool {
        if !self.type_ahead_buffer.is_empty()
            && now_ms.saturating_sub(self.type_ahead_timestamp_ms) >= K_TYPE_AHEAD_TIMEOUT_MS
        {
            self.type_ahead_buffer.clear();
            return true;
        }
        false
    }

    pub fn attach_parent_hwnd(&mut self, parent: HWND) {
        self.parent_hwnd = parent.0 as isize;
    }

    pub fn process_pending_rename_actions(&mut self) {
        let mut actions = Vec::new();
        if let Some(ref rx) = self.rename_action_rx {
            while let Ok(a) = rx.try_recv() {
                actions.push(a);
            }
        }
        for a in actions {
            match a {
                RenameEditAction::Commit => {
                    self.commit_inline_rename();
                }
                RenameEditAction::Cancel => {
                    self.cancel_inline_rename();
                }
            }
        }
    }

    pub fn begin_inline_rename(
        &mut self,
        parent: HWND,
        bounds: RectF,
        dpi_scale: f32,
        dark_theme: bool,
    ) -> bool {
        self.parent_hwnd = parent.0 as isize;
        self.last_bounds = bounds;
        self.last_dpi_scale = dpi_scale.max(0.5);
        self.last_dark_theme = dark_theme;

        let Some(&idx) = self.selected.iter().next() else {
            return false;
        };
        if self.selected.len() != 1 || idx >= self.items.len() {
            return false;
        }
        self.cancel_inline_rename();
        self.ensure_index_visible(idx);

        let rect = self.compute_inline_rename_rect(idx, bounds);
        let scale = self.last_dpi_scale;
        let x = (rect.left * scale).round() as i32;
        let y = (rect.top * scale).round() as i32;
        let w = (rect.width().max(48.0) * scale).round() as i32;
        let h = (rect.height().max(22.0) * scale).round() as i32;

        // SAFETY: Obtaining module handle and creating inline rename `EDIT` control.
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let edit_cls = to_wide_null("EDIT");
        let item_name = crate::shell::helpers::file_name_of(&self.items[idx].full_path);
        let init_name = if item_name.is_empty() {
            self.items[idx].name.clone()
        } else {
            item_name
        };
        let wide_text = to_wide_null(&init_name);
        let align = if self.display_mode != FileDisplayMode::Details
            && self.display_mode != FileDisplayMode::List
            && self.display_mode != FileDisplayMode::Tiles
        {
            ES_CENTER as u32
        } else {
            ES_LEFT as u32
        };
        let style = windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
            WS_CHILD.0 | WS_VISIBLE.0 | WS_BORDER.0 | (ES_AUTOHSCROLL as u32) | align,
        );

        // SAFETY: Creating child `EDIT` window owned by `parent`.
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(edit_cls.as_ptr()),
                PCWSTR(wide_text.as_ptr()),
                style,
                x,
                y,
                w,
                h,
                Some(parent),
                Some(HMENU(K_RENAME_SUBCLASS_ID as *mut core::ffi::c_void)),
                Some(HINSTANCE(hinst.0)),
                None,
            )
            .unwrap_or_default()
        };
        if hwnd.0.is_null() {
            return false;
        }

        let px_h = -((13.5 * scale + 0.5).round() as i32).max(11);
        let fam = to_wide_null("Segoe UI Variable Text");
        // SAFETY: Creating GDI font for inline rename `EDIT`.
        let hfont = unsafe {
            CreateFontW(
                px_h,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                PROOF_QUALITY,
                DEFAULT_PITCH.0 as u32 | FF_DONTCARE.0 as u32,
                PCWSTR(fam.as_ptr()),
            )
        };
        self.rename_font = OwnedHfont::from_raw(hfont);
        if let Some(ref f) = self.rename_font {
            // SAFETY: Setting font on `hwnd`.
            unsafe {
                let _ = SendMessageW(
                    hwnd,
                    WM_SETFONT,
                    Some(WPARAM(f.as_raw().0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }

        let theme = ff_ui_core::ui_theme::get_ui_theme(dark_theme);
        self.rename_bg_color = to_colorref(theme.surface_elevated).0;
        // SAFETY: Creating cached background brush for `WM_CTLCOLOREDIT`.
        self.rename_bg_brush =
            unsafe { OwnedHbrush::from_raw(CreateSolidBrush(COLORREF(self.rename_bg_color))) };

        let (tx, rx) = std::sync::mpsc::channel();
        self.rename_action_rx = Some(rx);
        self.rename_edit = hwnd.0 as isize;
        self.rename_index = Some(idx);
        self.rename_identity = Some(RowIdentity::from_item(&self.items[idx]));
        self.rename_created_time = self.items[idx].created_time;
        self.rename_is_directory = self.items[idx].is_directory;
        self.rename_draft_text = None;
        self._rename_subclass = SubclassGuard::attach(
            hwnd,
            K_RENAME_SUBCLASS_ID,
            RenameSubclassState {
                owner_hwnd: self.parent_hwnd,
                action_tx: tx,
                handled: false,
            },
            Self::rename_subclass_proc,
        );

        let sel_end = if !self.items[idx].is_directory {
            init_name
                .rfind('.')
                .filter(|&d| d > 0)
                .map_or(init_name.encode_utf16().count(), |d| {
                    init_name[..d].encode_utf16().count()
                })
        } else {
            init_name.encode_utf16().count()
        };

        // SAFETY: Showing, focusing, and selecting stem of `hwnd`.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetFocus(Some(hwnd));
            let _ = SendMessageW(
                hwnd,
                EM_SETSEL_MSG,
                Some(WPARAM(0)),
                Some(LPARAM(sel_end as isize)),
            );
        }
        true
    }

    pub fn commit_inline_rename(&mut self) -> bool {
        if self.in_rename_transition || self.rename_edit == 0 {
            return false;
        }
        let Some(idx) = self.rename_index else {
            return false;
        };
        let hwnd = HWND(self.rename_edit as *mut core::ffi::c_void);
        let new_name = read_window_text(hwnd).trim().to_owned();
        let item = self.items.get(idx).cloned();
        self.cancel_inline_rename();
        if let Some(it) = item
            && !new_name.is_empty()
            && let Some(ref cb) = self.callbacks.on_rename_item
        {
            cb(&it, &new_name);
            return true;
        }
        false
    }

    pub fn cancel_inline_rename(&mut self) {
        if self.in_rename_transition {
            return;
        }
        let was_renaming = self.rename_edit != 0
            || self.rename_index.is_some()
            || self.rename_draft_text.is_some();
        if !was_renaming {
            return;
        }
        self.in_rename_transition = true;
        self._rename_subclass = None;
        // SAFETY: `GetFocus` takes no arguments and only reads this thread's focus window.
        let focus = unsafe { GetFocus() };
        // When the rename ended because the user went to another control, the focus stays there.
        // Without any focus (another program is in front) the list gets it for the return.
        let take_focus = focus.0.is_null() || focus.0 as isize == self.rename_edit;
        if self.rename_edit != 0 {
            let hwnd = HWND(self.rename_edit as *mut core::ffi::c_void);
            self.rename_edit = 0;
            // SAFETY: Validating and destroying owned inline rename `EDIT`.
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        self.rename_index = None;
        self.rename_identity = None;
        self.rename_created_time = 0;
        self.rename_is_directory = false;
        self.rename_draft_text = None;
        self.rename_font = None;
        self.rename_action_rx = None;
        if take_focus && self.parent_hwnd != 0 {
            let p = HWND(self.parent_hwnd as *mut core::ffi::c_void);
            // SAFETY: Returning focus to parent shell window only when ending an active rename.
            unsafe {
                if IsWindow(Some(p)).as_bool() {
                    let _ = SetFocus(Some(p));
                }
            }
        }
        self.in_rename_transition = false;
    }

    #[must_use]
    pub const fn is_renaming(&self) -> bool {
        (self.rename_edit != 0 || self.rename_draft_text.is_some()) && self.rename_index.is_some()
    }

    #[must_use]
    pub fn rename_edit_hwnd(&self) -> HWND {
        HWND(self.rename_edit as *mut core::ffi::c_void)
    }

    pub fn handle_ctl_color_edit(
        &mut self,
        hdc: HDC,
        hwnd_edit: HWND,
        dark_theme: bool,
    ) -> Option<isize> {
        if self.rename_edit == 0 || hwnd_edit.0 as isize != self.rename_edit {
            return None;
        }
        let theme = ff_ui_core::ui_theme::get_ui_theme(dark_theme);
        let bg = to_colorref(theme.surface_elevated).0;
        if self.rename_bg_brush.is_none() || self.rename_bg_color != bg {
            self.rename_bg_color = bg;
            // SAFETY: Creating solid brush for rename `EDIT`.
            self.rename_bg_brush = unsafe { OwnedHbrush::from_raw(CreateSolidBrush(COLORREF(bg))) };
        }
        let br = self.rename_bg_brush.as_ref()?;
        // SAFETY: Setting text & background color on `hdc`.
        unsafe {
            let _ = SetTextColor(hdc, COLORREF(to_colorref(theme.text).0));
            let _ = SetBkColor(hdc, COLORREF(bg));
        }
        Some(br.as_raw().0 as isize)
    }

    pub fn update_inline_rename_bounds(&self, bounds: RectF, dpi_scale: f32) {
        let Some(idx) = self.rename_index else {
            return;
        };
        if self.rename_edit == 0 {
            return;
        }
        let mut r = self.compute_inline_rename_rect(idx, bounds);
        let center = (r.top + r.bottom) * 0.5;
        if center < self.list_top(bounds) || center > bounds.bottom {
            // Scrolled out of the list: moved away rather than hidden, so that it keeps the
            // focus and the text typed so far.
            let height = r.height();
            (r.top, r.bottom) = (-10_000.0, -10_000.0 + height);
        }
        let scale = dpi_scale.max(0.5);
        let hwnd = HWND(self.rename_edit as *mut core::ffi::c_void);
        // SAFETY: Repositioning live inline rename `EDIT`.
        unsafe {
            let _ = MoveWindow(
                hwnd,
                (r.left * scale).round() as i32,
                (r.top * scale).round() as i32,
                (r.width().max(48.0) * scale).round() as i32,
                (r.height().max(22.0) * scale).round() as i32,
                true,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        bounds: RectF,
        theme: &UiTheme,
        icon_cache: Option<&mut IconCache>,
        thumbnail_cache: Option<&mut ThumbnailCache>,
        dark_theme: bool,
    ) {
        self.last_bounds = bounds;
        self.last_dpi_scale = renderer.dpi_scale().max(0.5);
        self.last_dark_theme = dark_theme;
        self.clamp_scroll_y(bounds);

        if bounds.width() <= 1.0 || bounds.height() <= 1.0 {
            return;
        }

        if let Some(dw) = renderer.dwrite_factory().cloned() {
            self.ensure_text_formats(&dw);
        }

        let clip = to_d2d_rect(bounds);
        // SAFETY: Clipping FileListView drawing to `bounds`.
        unsafe {
            ctx.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
        }

        if self.display_mode == FileDisplayMode::Details {
            let cols = self.compute_details_columns(bounds);
            self.render_details_header(renderer, ctx, bounds, &cols, theme);
            if self.items.is_empty() {
                self.render_empty_state(renderer, ctx, bounds, theme);
            } else {
                self.render_details_rows(
                    renderer, ctx, bounds, &cols, theme, icon_cache, dark_theme,
                );
            }
        } else if self.items.is_empty() {
            self.render_empty_state(renderer, ctx, bounds, theme);
        } else {
            self.render_grid_items(
                renderer,
                ctx,
                bounds,
                theme,
                icon_cache,
                thumbnail_cache,
                dark_theme,
            );
        }

        if self.marquee_active {
            self.render_marquee(renderer, ctx, bounds, theme);
        }

        let sb = self.compute_scrollbar(bounds);
        if sb.visible {
            self.render_scrollbar(renderer, ctx, &sb, theme);
        }

        if !self.type_ahead_buffer.is_empty() {
            self.render_type_ahead_pill(renderer, ctx, bounds, theme);
        }

        // SAFETY: Popping FileListView clip rect.
        unsafe {
            ctx.PopAxisAlignedClip();
        }
    }

    pub fn on_device_lost(&mut self) {
        // Formats are device-independent; nothing device-bound cached beyond IconCache/ThumbnailCache.
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32, bounds: RectF, wparam: usize) -> bool {
        self.last_bounds = bounds;
        if let Some(col) = self.resizing_column {
            let delta = x - self.resize_start_x;
            let min_w = K_COL_MIN_WIDTHS.get(col).copied().unwrap_or(80.0);
            self.adopt_shown_column_widths(bounds);
            self.col_widths[col] = (self.resize_start_width + delta).clamp(min_w, K_COL_MAX_WIDTH);
            self.user_resized_columns = true;
            return true;
        }
        if self.scrollbar_dragging {
            let sb = self.compute_scrollbar(bounds);
            let span = (sb.track.height() - sb.thumb.height()).max(1.0);
            let top = (y - sb.track.top - self.scrollbar_drag_offset_y).clamp(0.0, span);
            self.scroll_y = (top / span) * sb.max_scroll_y;
            self.update_inline_rename_bounds(bounds, self.last_dpi_scale);
            return true;
        }
        if self.pending_drag && (wparam & 0x0001) != 0 {
            let dx = x - self.drag_start_x;
            let dy = y - self.drag_start_y;
            if dx * dx + dy * dy >= K_DRAG_THRESHOLD_DIP * K_DRAG_THRESHOLD_DIP {
                self.pending_drag = false;
                self.deferred_collapse_index = None;
                let paths = self.selected_paths();
                if !paths.is_empty()
                    && let Some(ref cb) = self.callbacks.on_start_drag
                {
                    cb(&paths);
                }
                return true;
            }
        }
        if (self.marquee_pending || self.marquee_active) && (wparam & 0x0001) != 0 {
            let list_top = self.list_top(bounds);
            let content_y = y - list_top + self.scroll_y;
            if !self.marquee_active {
                let dx = x - self.marquee_start_x;
                let dy = content_y - self.marquee_start_content_y;
                if dx * dx + dy * dy >= K_MARQUEE_THRESHOLD_DIP * K_MARQUEE_THRESHOLD_DIP {
                    self.marquee_active = true;
                    self.marquee_pending = false;
                    self.deferred_collapse_index = None;
                }
            }
            if self.marquee_active {
                self.marquee_current_x = x;
                self.marquee_current_y = y;
                self.marquee_current_content_y = content_y;
                self.update_marquee_selection(bounds);
                return true;
            }
        }

        let sb = self.compute_scrollbar(bounds);
        let sb_hov = sb.visible && sb.track.contains(x, y);
        let mut dirty = sb_hov != self.hovered_scrollbar;
        self.hovered_scrollbar = sb_hov;

        if self.display_mode == FileDisplayMode::Details {
            let (hdr_col, div_col) = self.hit_test_details_header(x, y, bounds);
            if hdr_col != self.hovered_header_col || div_col != self.hovered_divider_col {
                self.hovered_header_col = hdr_col;
                self.hovered_divider_col = div_col;
                dirty = true;
            }
        } else {
            self.hovered_header_col = None;
            self.hovered_divider_col = None;
        }

        let next_idx = if sb_hov {
            None
        } else {
            self.hit_test_item(x, y, bounds)
        };
        if next_idx != self.hovered_index {
            self.hovered_index = next_idx;
            dirty = true;
        }

        let mut next_cb = false;
        let mut next_hdr_cb = false;
        if self.display_mode == FileDisplayMode::Details && self.show_checkboxes && !sb_hov {
            let cols = self.compute_details_columns(bounds);
            let hcb = self.compute_header_checkbox_rect(bounds, &cols);
            next_hdr_cb = hcb.contains(x, y);
            if let Some(idx) = next_idx {
                let r = self.get_item_rect(idx, bounds);
                next_cb = self.compute_checkbox_rect(&r, &cols).contains(x, y);
            }
        }
        if next_cb != self.hovered_checkbox || next_hdr_cb != self.hovered_header_checkbox {
            self.hovered_checkbox = next_cb;
            self.hovered_header_checkbox = next_hdr_cb;
            dirty = true;
        }

        if self.items.is_empty() && !self.custom_empty_action_label.is_empty() {
            let action_rect = self.compute_empty_action_rect(bounds);
            let hov_act = action_rect.contains(x, y);
            if hov_act != self.hovered_empty_action {
                self.hovered_empty_action = hov_act;
                dirty = true;
            }
        }
        dirty
    }

    pub fn on_mouse_leave(&mut self) {
        self.hovered_index = None;
        self.hovered_checkbox = false;
        self.hovered_header_checkbox = false;
        self.hovered_header_col = None;
        self.hovered_divider_col = None;
        self.hovered_scrollbar = false;
        self.hovered_empty_action = false;
    }

    pub fn on_lbutton_down(
        &mut self,
        x: f32,
        y: f32,
        bounds: RectF,
        ctrl: bool,
        shift: bool,
    ) -> bool {
        self.last_bounds = bounds;
        self.forget_press();
        if self.items.is_empty() && !self.custom_empty_action_label.is_empty() {
            let r = self.compute_empty_action_rect(bounds);
            if r.contains(x, y) {
                self.pressed_empty_action = true;
                return true;
            }
        }

        let sb = self.compute_scrollbar(bounds);
        if sb.visible && sb.track.contains(x, y) {
            if sb.thumb.contains(x, y) {
                self.scrollbar_dragging = true;
                self.scrollbar_drag_offset_y = y - sb.thumb.top;
            } else {
                let ratio = ((y - sb.track.top - sb.thumb.height() * 0.5)
                    / (sb.track.height() - sb.thumb.height()).max(1.0))
                .clamp(0.0, 1.0);
                self.scroll_y = ratio * sb.max_scroll_y;
                self.update_inline_rename_bounds(bounds, self.last_dpi_scale);
            }
            return true;
        }

        if self.display_mode == FileDisplayMode::Details {
            let cols = self.compute_details_columns(bounds);
            if self.show_checkboxes {
                let hcb = self.compute_header_checkbox_rect(bounds, &cols);
                if hcb.contains(x, y) {
                    if self.selected.len() == self.items.len() && !self.items.is_empty() {
                        self.clear_selection();
                    } else {
                        self.select_all();
                    }
                    return true;
                }
            }
            let (hdr_col, div_col) = self.hit_test_details_header(x, y, bounds);
            if let Some(dcol) = div_col {
                self.resizing_column = Some(dcol);
                self.resize_start_x = x;
                self.resize_start_width = cols.right[dcol] - cols.left[dcol];
                return true;
            }
            if let Some(hcol) = hdr_col {
                let field = sort_field_for_details_col(hcol);
                let asc = if self.sort_field == field {
                    !self.sort_ascending
                } else {
                    true
                };
                self.sort_field = field;
                self.sort_ascending = asc;
                if let Some(ref cb) = self.callbacks.on_sort_changed {
                    cb(field, asc);
                }
                return true;
            }
        }

        let hit = self.hit_test_item(x, y, bounds);
        if let Some(idx) = hit {
            if self.display_mode == FileDisplayMode::Details && self.show_checkboxes {
                let cols = self.compute_details_columns(bounds);
                let r = self.get_item_rect(idx, bounds);
                let cb_rect = self.compute_checkbox_rect(&r, &cols);
                if cb_rect.contains(x, y) {
                    apply_selection_click(
                        &mut self.selected,
                        &mut self.anchor_index,
                        &mut self.focused_index,
                        idx,
                        true,
                        false,
                    );
                    self.recompute_selection_summary();
                    self.notify_selection_changed();
                    return true;
                }
            }
            if self.selected.contains(&idx) && !ctrl && !shift && self.selected.len() > 1 {
                self.deferred_collapse_index = Some(idx);
            } else {
                let was_selected = self.selected.contains(&idx);
                apply_selection_click(
                    &mut self.selected,
                    &mut self.anchor_index,
                    &mut self.focused_index,
                    idx,
                    ctrl,
                    shift,
                );
                if !shift && !ctrl {
                    self.clear_selection_summary();
                    add_item_to_selection_summary(&mut self.summary, &self.items[idx]);
                } else if ctrl && !shift {
                    if was_selected {
                        sub_item_from_selection_summary(&mut self.summary, &self.items[idx]);
                    } else {
                        add_item_to_selection_summary(&mut self.summary, &self.items[idx]);
                    }
                } else {
                    self.recompute_selection_summary();
                }
                self.notify_selection_changed();
            }
            self.pending_drag = true;
            self.pending_drag_index = Some(idx);
            self.clicked_index = Some(idx);
            self.drag_start_x = x;
            self.drag_start_y = y;
            return true;
        }

        // Empty space click -> begin marquee selection
        let list_top = self.list_top(bounds);
        let content_y = (y - list_top + self.scroll_y).max(0.0);
        self.marquee_pending = true;
        self.marquee_active = false;
        self.marquee_ctrl = ctrl;
        self.marquee_shift = shift;
        self.marquee_clicked_row = None;
        self.marquee_start_x = x;
        self.marquee_start_content_y = content_y;
        self.marquee_current_x = x;
        self.marquee_current_y = y;
        self.marquee_current_content_y = content_y;
        self.marquee_base_selection = if ctrl || shift {
            self.selected.clone()
        } else {
            BTreeSet::new()
        };
        if !ctrl && !shift && !self.selected.is_empty() {
            self.selected.clear();
            self.clear_selection_summary();
            self.notify_selection_changed();
        }
        true
    }

    pub fn on_lbutton_up(
        &mut self,
        x: f32,
        y: f32,
        bounds: RectF,
        _ctrl: bool,
        _shift: bool,
    ) -> bool {
        self.resizing_column = None;
        self.scrollbar_dragging = false;
        self.pending_drag = false;
        self.pending_drag_index = None;

        if self.pressed_empty_action {
            self.pressed_empty_action = false;
            if self.compute_empty_action_rect(bounds).contains(x, y) {
                let _ = self.trigger_empty_action();
            }
            return true;
        }

        if let Some(collapse_idx) = self.deferred_collapse_index.take() {
            apply_selection_click(
                &mut self.selected,
                &mut self.anchor_index,
                &mut self.focused_index,
                collapse_idx,
                false,
                false,
            );
            self.clear_selection_summary();
            if let Some(item) = self.items.get(collapse_idx) {
                add_item_to_selection_summary(&mut self.summary, item);
            }
            self.notify_selection_changed();
            return true;
        }

        let was_marquee = self.marquee_active || self.marquee_pending;
        self.marquee_pending = false;
        self.marquee_active = false;
        was_marquee
    }

    /// Opens the double-clicked row. Returns `false` when the first click was not on that row,
    /// for example because the list was refreshed in between; the click is then a plain press.
    pub fn on_lbutton_dblclk(&mut self, x: f32, y: f32, bounds: RectF) -> bool {
        if self.display_mode == FileDisplayMode::Details {
            let (_hdr, div) = self.hit_test_details_header(x, y, bounds);
            if let Some(dcol) = div {
                self.auto_fit_details_column(dcol, bounds);
                return true;
            }
        }
        if let Some(idx) = self.hit_test_item(x, y, bounds)
            && self.clicked_index == Some(idx)
            && let Some(item) = self.items.get(idx).cloned()
        {
            if let Some(ref cb) = self.callbacks.on_activate_item {
                cb(&item);
            }
            return true;
        }
        false
    }

    pub fn on_rbutton_down(&mut self, x: f32, y: f32, bounds: RectF) -> bool {
        self.last_bounds = bounds;
        if let Some(idx) = self.hit_test_item(x, y, bounds) {
            if !self.selected.contains(&idx) {
                self.select_index(idx, false);
            }
            return true;
        }
        self.clear_selection();
        true
    }

    pub fn on_rbutton_up(&mut self, x: f32, y: f32, bounds: RectF, screen_pt: ScreenPoint) -> bool {
        let hit = self.hit_test_item(x, y, bounds);
        if let Some(ref cb) = self.callbacks.on_context_menu {
            cb(hit, screen_pt);
        }
        true
    }

    pub fn on_mouse_wheel(&mut self, wheel_delta: i32, _x: f32, _y: f32, bounds: RectF) -> bool {
        self.last_bounds = bounds;
        let max_scroll = self.compute_max_scroll_y(bounds);
        if max_scroll <= 0.5 {
            return false;
        }
        let step = -(wheel_delta as f32 / 120.0) * 96.0;
        let next = (self.scroll_y + step).clamp(0.0, max_scroll);
        if (next - self.scroll_y).abs() > 0.1 {
            self.scroll_y = next;
            self.update_inline_rename_bounds(bounds, self.last_dpi_scale);
            return true;
        }
        false
    }

    pub fn on_key_down(&mut self, vk: u16, ctrl: bool, shift: bool) -> bool {
        if self.items.is_empty() {
            if vk == VK_BACK.0
                && let Some(ref cb) = self.callbacks.on_navigate_up
            {
                cb();
                return true;
            }
            return false;
        }

        if ctrl && vk == b'A' as u16 {
            self.select_all();
            return true;
        }
        if vk == VK_RETURN.0 {
            if let Some(idx) = self
                .focused_index
                .or_else(|| self.selected.iter().next().copied())
                && let Some(item) = self.items.get(idx).cloned()
                && let Some(ref cb) = self.callbacks.on_activate_item
            {
                cb(&item);
                return true;
            }
            return false;
        }
        if vk == VK_BACK.0 {
            // While a name is being typed, this corrects it.
            if self.type_ahead_buffer.pop().is_some() {
                // SAFETY: `GetTickCount64` takes no pointers.
                self.type_ahead_timestamp_ms = unsafe { GetTickCount64() };
                return true;
            }
            if let Some(ref cb) = self.callbacks.on_navigate_up {
                cb();
                return true;
            }
            return false;
        }
        if vk == VK_SPACE.0 && ctrl {
            if let Some(idx) = self.focused_index {
                let was_selected = self.selected.contains(&idx);
                apply_selection_click(
                    &mut self.selected,
                    &mut self.anchor_index,
                    &mut self.focused_index,
                    idx,
                    true,
                    false,
                );
                if let Some(item) = self.items.get(idx) {
                    if was_selected {
                        sub_item_from_selection_summary(&mut self.summary, item);
                    } else {
                        add_item_to_selection_summary(&mut self.summary, item);
                    }
                }
                self.notify_selection_changed();
                return true;
            }
            return false;
        }

        let cols = if self.display_mode == FileDisplayMode::Details {
            1isize
        } else {
            self.compute_grid_metrics(self.last_bounds).columns.max(1) as isize
        };
        let page_rows = if self.display_mode == FileDisplayMode::Details {
            ((self.last_bounds.height() / self.details_row_height()).floor() as isize).max(1)
        } else {
            cols * 3
        };

        let delta: Option<isize> = if vk == VK_UP.0 {
            Some(-cols)
        } else if vk == VK_DOWN.0 {
            Some(cols)
        } else if vk == VK_LEFT.0 && cols > 1 {
            Some(-1)
        } else if vk == VK_RIGHT.0 && cols > 1 {
            Some(1)
        } else if vk == VK_PRIOR.0 {
            Some(-page_rows)
        } else if vk == VK_NEXT.0 {
            Some(page_rows)
        } else if vk == VK_HOME.0 {
            Some(isize::MIN)
        } else if vk == VK_END.0 {
            Some(isize::MAX)
        } else {
            None
        };

        if let Some(d) = delta {
            let target = match d {
                isize::MIN => (!self.items.is_empty()).then_some(0),
                isize::MAX => self.items.len().checked_sub(1),
                _ => list_focus_target(self.focused_index, self.items.len(), d),
            };
            apply_keyboard_focus_move(
                &mut self.selected,
                &mut self.anchor_index,
                &mut self.focused_index,
                target,
                ctrl,
                shift,
            );
            if !ctrl && !shift {
                self.clear_selection_summary();
                if let Some(t) = target
                    && let Some(item) = self.items.get(t)
                {
                    add_item_to_selection_summary(&mut self.summary, item);
                }
            } else if shift {
                self.recompute_selection_summary();
            }
            if let Some(t) = target {
                self.ensure_index_visible(t);
            }
            self.notify_selection_changed();
            return true;
        }
        false
    }

    pub fn on_char(&mut self, ch: char) -> bool {
        if self.items.is_empty() || ch.is_control() {
            return false;
        }
        // SAFETY: `GetTickCount64` takes no pointers.
        let now = unsafe { GetTickCount64() };
        if now.saturating_sub(self.type_ahead_timestamp_ms) >= K_TYPE_AHEAD_TIMEOUT_MS {
            self.type_ahead_buffer.clear();
        }
        self.type_ahead_timestamp_ms = now;
        if self.parent_hwnd != 0 {
            // SAFETY: Restarting a message timer of the owning window on its thread.
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetTimer(
                    Some(HWND(self.parent_hwnd as *mut core::ffi::c_void)),
                    K_TIMER_TYPE_AHEAD,
                    K_TYPE_AHEAD_TIMEOUT_MS as u32 + 50,
                    None,
                );
            }
        }

        let lower: String = ch.to_lowercase().collect();
        let single_char_repeat =
            !self.type_ahead_buffer.is_empty() && self.type_ahead_buffer == lower;
        if !single_char_repeat {
            self.type_ahead_buffer.push_str(&lower);
        }

        let start = if self.type_ahead_buffer.chars().count() == 1 {
            self.focused_index.map_or(0, |i| (i + 1) % self.items.len())
        } else {
            0
        };
        for offset in 0..self.items.len() {
            let idx = (start + offset) % self.items.len();
            if self.items[idx]
                .name
                .to_lowercase()
                .starts_with(&self.type_ahead_buffer)
            {
                self.select_index(idx, true);
                return true;
            }
        }
        // Multi-char miss: reset to the newly typed character and retry from next item, repainting on miss.
        if !single_char_repeat && self.type_ahead_buffer != lower {
            self.type_ahead_buffer = lower;
            let next_start = self.focused_index.map_or(0, |i| (i + 1) % self.items.len());
            for offset in 0..self.items.len() {
                let idx = (next_start + offset) % self.items.len();
                if self.items[idx]
                    .name
                    .to_lowercase()
                    .starts_with(&self.type_ahead_buffer)
                {
                    self.select_index(idx, true);
                    return true;
                }
            }
        }
        true
    }

    #[must_use]
    pub fn get_cursor_for_point(&self, x: f32, y: f32, bounds: RectF) -> HCURSOR {
        if self.resizing_column.is_some() {
            // SAFETY: Loading standard `IDC_SIZEWE` system cursor.
            return unsafe { LoadCursorW(None, IDC_SIZEWE).unwrap_or_default() };
        }
        if self.display_mode == FileDisplayMode::Details {
            let (_hdr, div) = self.hit_test_details_header(x, y, bounds);
            if div.is_some() {
                // SAFETY: Loading standard `IDC_SIZEWE` system cursor.
                return unsafe { LoadCursorW(None, IDC_SIZEWE).unwrap_or_default() };
            }
        }
        // SAFETY: Loading standard `IDC_ARROW` system cursor.
        unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() }
    }

    pub fn tick_marquee_auto_scroll(&mut self, bounds: RectF) -> bool {
        if !self.marquee_active {
            return false;
        }
        let top_limit = self.list_top(bounds) + K_MARQUEE_AUTO_SCROLL_MARGIN;
        let bottom_limit = bounds.bottom - K_MARQUEE_AUTO_SCROLL_MARGIN;
        let max_scroll = self.compute_max_scroll_y(bounds);
        let mut delta = 0.0;
        if self.marquee_current_y < top_limit {
            delta = -((top_limit - self.marquee_current_y) * 0.4).clamp(4.0, 28.0);
        } else if self.marquee_current_y > bottom_limit {
            delta = ((self.marquee_current_y - bottom_limit) * 0.4).clamp(4.0, 28.0);
        }
        if delta != 0.0 {
            let next = (self.scroll_y + delta).clamp(0.0, max_scroll);
            if (next - self.scroll_y).abs() > 0.1 {
                self.scroll_y = next;
                self.marquee_current_content_y =
                    self.marquee_current_y - self.list_top(bounds) + self.scroll_y;
                self.update_marquee_selection(bounds);
                return true;
            }
        }
        false
    }

    #[must_use]
    pub const fn is_capturing_pointer(&self) -> bool {
        self.marquee_pending
            || self.marquee_active
            || self.scrollbar_dragging
            || self.resizing_column.is_some()
            || self.pending_drag
    }

    /// Canonical UIA scope hash shared by tree publication, focus resolution,
    /// and action dispatch validation so folder, search, and dual-pane identities
    /// stay consistent and never collide across panes.
    #[must_use]
    pub fn uia_scope_hash(&self, pane_idx: i32, container_path: &str) -> u64 {
        let base = uia_hash_str(if self.search_mode {
            "search:results"
        } else if container_path.is_empty() {
            "folder:list"
        } else {
            container_path
        });
        let mixed = base ^ (pane_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        mixed.wrapping_mul(0x0000_0100_0000_01B3)
    }

    /// Canonical UIA container key for this list view.
    #[must_use]
    pub fn uia_list_key(&self, pane_idx: i32, container_path: &str) -> UiaNodeKey {
        UiaNodeKey::new(
            UiaSurfaceNamespace::Browse,
            self.uia_scope_hash(pane_idx, container_path),
            0,
        )
    }

    /// Canonical UIA item key for `item` within this list view.
    #[must_use]
    pub fn uia_item_key(
        &self,
        pane_idx: i32,
        container_path: &str,
        item: &ExplorerFileItem,
    ) -> UiaNodeKey {
        let scope = self.uia_scope_hash(pane_idx, container_path);
        let item_hash = uia_item_identity_hash(item.volume_row_id, item.frn, 0, &item.full_path);
        UiaNodeKey::new(UiaSurfaceNamespace::Browse, scope, item_hash)
    }

    /// Canonical UIA key for the currently focused row, or `None` if no valid row is focused.
    #[must_use]
    pub fn uia_focused_key(&self, pane_idx: i32, container_path: &str) -> Option<UiaNodeKey> {
        let idx = self.focused_index?;
        let item = self.items.get(idx)?;
        Some(self.uia_item_key(pane_idx, container_path, item))
    }

    /// Canonical UIA keys for currently selected rows (O(|selected|), never scans the full list).
    #[must_use]
    pub fn uia_selected_keys(&self, pane_idx: i32, container_path: &str) -> Vec<UiaNodeKey> {
        let scope = self.uia_scope_hash(pane_idx, container_path);
        let mut out = Vec::with_capacity(self.selected.len());
        for &idx in &self.selected {
            if let Some(item) = self.items.get(idx) {
                let item_hash =
                    uia_item_identity_hash(item.volume_row_id, item.frn, 0, &item.full_path);
                out.push(UiaNodeKey::new(
                    UiaSurfaceNamespace::Browse,
                    scope,
                    item_hash,
                ));
            }
        }
        out
    }

    /// Exports UIA descriptors for the active FileListView container and items.
    pub fn collect_uia_nodes(
        &self,
        root_key: UiaNodeKey,
        pane_idx: i32,
        container_path: &str,
        out_nodes: &mut Vec<UiaNodeDescriptor>,
    ) -> UiaNodeKey {
        let scope = self.uia_scope_hash(pane_idx, container_path);
        let list_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, scope, 0);
        let mut children = Vec::with_capacity(self.items.len() + 5);

        if self.display_mode == FileDisplayMode::Details {
            let cols = self.compute_details_columns(self.last_bounds);
            let hdr_names = ["Name", "Date modified", "Type", "Size", "Path"];
            for (col_idx, name) in hdr_names.iter().enumerate().take(cols.visible_count) {
                if !cols.is_shown(col_idx) {
                    continue;
                }
                let col_hash = uia_hash_str(&format!("header:{col_idx}"));
                let col_key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, scope, col_hash);
                children.push(col_key);
                out_nodes.push(UiaNodeDescriptor {
                    key: col_key,
                    control_type: UIA_ButtonControlTypeId.0,
                    name: (*name).to_owned(),
                    automation_id: format!("FileList.Header.{col_idx}"),
                    bounds_dip: RectF::new(
                        cols.left[col_idx],
                        self.last_bounds.top,
                        cols.right[col_idx],
                        self.list_top(self.last_bounds),
                    ),
                    supports_invoke: true,
                    parent: Some(list_key),
                    action_binding: UiaActionBinding::ListHeader {
                        index: col_idx,
                        identity: col_hash,
                    },
                    ..Default::default()
                });
            }
        }

        for (idx, item) in self.items.iter().enumerate() {
            let item_hash =
                uia_item_identity_hash(item.volume_row_id, item.frn, 0, &item.full_path);
            let key = UiaNodeKey::new(UiaSurfaceNamespace::Browse, scope, item_hash);
            let rect = self.get_item_rect(idx, self.last_bounds);
            let offscreen =
                rect.bottom < self.list_top(self.last_bounds) || rect.top > self.last_bounds.bottom;
            children.push(key);
            out_nodes.push(UiaNodeDescriptor {
                key,
                control_type: UIA_ListItemControlTypeId.0,
                name: item.name.clone(),
                automation_id: format!("FileList.Item.{idx}"),
                item_type: if item.is_directory {
                    "Folder".to_owned()
                } else {
                    item.type_label.clone()
                },
                bounds_dip: rect,
                is_offscreen: offscreen,
                is_keyboard_focusable: true,
                has_keyboard_focus: self.is_focused && self.focused_index == Some(idx),
                supports_selection_item: true,
                is_selected: self.selected.contains(&idx),
                supports_invoke: true,
                supports_scroll_item: true,
                supports_expand_collapse: item.is_directory,
                expand_collapse_state: if item.is_directory {
                    ExpandCollapseState_Collapsed
                } else {
                    ExpandCollapseState_LeafNode
                },
                parent: Some(list_key),
                action_binding: if self.search_mode {
                    UiaActionBinding::SearchItem {
                        pane: pane_idx,
                        scope_hash: scope,
                        index: idx,
                        identity: item_hash,
                    }
                } else {
                    UiaActionBinding::Browse {
                        pane: pane_idx,
                        column: 0,
                        row: idx as i32,
                        path_hash: scope,
                        item_hash,
                    }
                },
                ..Default::default()
            });
        }

        out_nodes.push(UiaNodeDescriptor {
            key: list_key,
            control_type: UIA_ListControlTypeId.0,
            name: if self.search_mode {
                "Search Results".to_owned()
            } else {
                "Items View".to_owned()
            },
            automation_id: "FileList.Root".to_owned(),
            bounds_dip: self.last_bounds,
            supports_selection: true,
            can_select_multiple: true,
            parent: Some(root_key),
            children,
            ..Default::default()
        });
        list_key
    }

    // =========================================================================
    // Layout & Rendering Helpers
    // =========================================================================

    fn list_top(&self, bounds: RectF) -> f32 {
        if self.display_mode == FileDisplayMode::Details {
            bounds.top + UiMetrics::EXPLORER_HEADER_HEIGHT
        } else {
            bounds.top
        }
    }

    fn details_row_height(&self) -> f32 {
        if self.compact_mode {
            K_ROW_HEIGHT_COMPACT
        } else {
            UiMetrics::EXPLORER_ROW_HEIGHT
        }
    }

    fn compute_grid_metrics(&self, bounds: RectF) -> GridMetrics {
        let sb_w = K_SCROLLBAR_TRACK_WIDTH;
        let avail_w = (bounds.width() - sb_w).max(60.0);
        let (cell_w, cell_h, gap_x, gap_y, pad_x, pad_y) = match self.display_mode {
            FileDisplayMode::ExtraLargeIcons => (160.0, 184.0, 14.0, 14.0, 16.0, 14.0),
            FileDisplayMode::LargeIcons => (116.0, 136.0, 12.0, 12.0, 16.0, 12.0),
            FileDisplayMode::MediumIcons => (86.0, 104.0, 10.0, 10.0, 14.0, 10.0),
            FileDisplayMode::SmallIcons => (164.0, 32.0, 8.0, 4.0, 12.0, 8.0),
            FileDisplayMode::List => (230.0, 28.0, 10.0, 4.0, 12.0, 8.0),
            FileDisplayMode::Tiles => (264.0, 62.0, 12.0, 10.0, 14.0, 12.0),
            FileDisplayMode::Details => (avail_w, self.details_row_height(), 0.0, 0.0, 0.0, 0.0),
        };
        let usable_w = (avail_w - pad_x * 2.0).max(cell_w);
        let columns = (((usable_w + gap_x) / (cell_w + gap_x)).floor() as usize).max(1);
        let total_rows = self.items.len().div_ceil(columns);
        let content_height = if total_rows == 0 {
            0.0
        } else {
            pad_y * 2.0
                + (total_rows as f32) * cell_h
                + ((total_rows.saturating_sub(1)) as f32) * gap_y
        };
        GridMetrics {
            cell_width: cell_w,
            cell_height: cell_h,
            gap_x,
            gap_y,
            pad_x,
            pad_y,
            columns,
            content_height,
        }
    }

    fn compute_content_height(&self, bounds: RectF) -> f32 {
        if self.display_mode == FileDisplayMode::Details {
            (self.items.len() as f32) * self.details_row_height() + 8.0
        } else {
            self.compute_grid_metrics(bounds).content_height
        }
    }

    fn compute_max_scroll_y(&self, bounds: RectF) -> f32 {
        let view_h = (bounds.bottom - self.list_top(bounds)).max(0.0);
        (self.compute_content_height(bounds) - view_h).max(0.0)
    }

    fn clamp_scroll_y(&mut self, bounds: RectF) {
        let max_scroll = self.compute_max_scroll_y(bounds);
        self.scroll_y = self.scroll_y.clamp(0.0, max_scroll);
    }

    fn compute_scrollbar(&self, bounds: RectF) -> ScrollbarGeometry {
        let top = self.list_top(bounds);
        let view_h = (bounds.bottom - top).max(0.0);
        let content_h = self.compute_content_height(bounds);
        if view_h <= 1.0 || content_h <= view_h + 0.5 {
            return ScrollbarGeometry::default();
        }
        let max_scroll = content_h - view_h;
        let track = RectF::new(
            bounds.right - K_SCROLLBAR_TRACK_WIDTH,
            top + 2.0,
            bounds.right - 2.0,
            bounds.bottom - 2.0,
        );
        let track_h = track.height().max(1.0);
        let thumb_h = ((view_h / content_h) * track_h)
            .max(K_SCROLLBAR_MIN_THUMB)
            .min(track_h);
        let travel = (track_h - thumb_h).max(0.0);
        let thumb_top = track.top + (self.scroll_y / max_scroll) * travel;
        let bar_w = if self.scrollbar_dragging || self.hovered_scrollbar {
            7.0
        } else {
            4.0
        };
        ScrollbarGeometry {
            visible: true,
            track,
            thumb: RectF::new(
                track.right - bar_w,
                thumb_top,
                track.right,
                thumb_top + thumb_h,
            ),
            max_scroll_y: max_scroll,
        }
    }

    fn compute_details_columns(&self, bounds: RectF) -> ColumnLayout {
        let mut layout = ColumnLayout {
            visible_count: if self.search_mode { 5 } else { 4 },
            ..Default::default()
        };
        let mut x = bounds.left + K_ROW_HORIZONTAL_INSET + 6.0;
        if self.show_checkboxes {
            layout.checkbox_left = x;
            layout.checkbox_right = x + K_CHECKBOX_COL_WIDTH;
            x = layout.checkbox_right;
        }
        let avail_right = bounds.right - K_SCROLLBAR_TRACK_WIDTH - K_ROW_HORIZONTAL_INSET;
        let total_avail = (avail_right - x).max(200.0);

        let mut widths = self.col_widths;
        // Before its first layout the pane has no width that columns could be fitted to.
        if !self.user_resized_columns && bounds.width() > 0.0 {
            fit_column_widths(&mut widths[..layout.visible_count], total_avail);
        } else {
            restore_dropped_columns(&mut widths[..layout.visible_count], total_avail);
        }

        for (i, &w) in widths.iter().enumerate().take(layout.visible_count) {
            layout.left[i] = x;
            if w <= 0.0 {
                layout.right[i] = x;
                continue;
            }
            layout.right[i] = (x + w).min(avail_right.max(x + 40.0));
            x = layout.right[i];
        }
        layout
    }

    fn compute_checkbox_rect(&self, item_rect: &RectF, cols: &ColumnLayout) -> RectF {
        let cy = (item_rect.top + item_rect.bottom) * 0.5;
        let cx = (cols.checkbox_left + cols.checkbox_right) * 0.5;
        RectF::new(
            cx - K_CHECKBOX_SIZE * 0.5,
            cy - K_CHECKBOX_SIZE * 0.5,
            cx + K_CHECKBOX_SIZE * 0.5,
            cy + K_CHECKBOX_SIZE * 0.5,
        )
    }

    fn compute_header_checkbox_rect(&self, bounds: RectF, cols: &ColumnLayout) -> RectF {
        let cy = bounds.top + UiMetrics::EXPLORER_HEADER_HEIGHT * 0.5;
        let cx = (cols.checkbox_left + cols.checkbox_right) * 0.5;
        RectF::new(
            cx - K_CHECKBOX_SIZE * 0.5,
            cy - K_CHECKBOX_SIZE * 0.5,
            cx + K_CHECKBOX_SIZE * 0.5,
            cy + K_CHECKBOX_SIZE * 0.5,
        )
    }

    fn compute_empty_action_rect(&self, bounds: RectF) -> RectF {
        let cx = (bounds.left + bounds.right) * 0.5;
        let cy = (bounds.top + bounds.bottom) * 0.5 + 34.0;
        RectF::new(cx - 88.0, cy - 16.0, cx + 88.0, cy + 16.0)
    }

    fn compute_inline_rename_rect(&self, index: usize, bounds: RectF) -> RectF {
        let item_rect = self.get_item_rect(index, bounds);
        if self.display_mode == FileDisplayMode::Details {
            let cols = self.compute_details_columns(bounds);
            let left = (cols.left[0] + 28.0).min(cols.right[0] - 40.0);
            return RectF::new(
                left,
                item_rect.top + 2.0,
                cols.right[0] - 6.0,
                item_rect.bottom - 2.0,
            );
        }
        RectF::new(
            item_rect.left + 4.0,
            (item_rect.bottom - 28.0).max(item_rect.top),
            item_rect.right - 4.0,
            item_rect.bottom - 2.0,
        )
    }

    fn hit_test_details_header(
        &self,
        x: f32,
        y: f32,
        bounds: RectF,
    ) -> (Option<usize>, Option<usize>) {
        if y < bounds.top || y >= bounds.top + UiMetrics::EXPLORER_HEADER_HEIGHT {
            return (None, None);
        }
        let cols = self.compute_details_columns(bounds);
        for i in (0..cols.visible_count).filter(|&i| cols.is_shown(i)) {
            if (x - cols.right[i]).abs() <= K_DIVIDER_HIT_HALF_WIDTH {
                return (None, Some(i));
            }
            if x >= cols.left[i] && x < cols.right[i] {
                return (Some(i), None);
            }
        }
        (None, None)
    }

    /// Until the user sizes a column, the shown widths are fitted to the pane and `col_widths`
    /// only holds the preferred ones. Sizing one column starts from what is shown, so that the
    /// others stay as they are.
    fn adopt_shown_column_widths(&mut self, bounds: RectF) {
        if !self.user_resized_columns && bounds.width() > 0.0 {
            let cols = self.compute_details_columns(bounds);
            for i in 0..cols.visible_count {
                self.col_widths[i] = cols.right[i] - cols.left[i];
            }
        }
    }

    fn auto_fit_details_column(&mut self, col_index: usize, bounds: RectF) {
        if col_index >= 5 {
            return;
        }
        let mut max_w = K_COL_MIN_WIDTHS[col_index];
        if col_index == 0 {
            for item in &self.items {
                max_w = max_w.max(40.0 + (item.name.len() as f32) * 7.8);
            }
        } else if col_index == 2 {
            for item in &self.items {
                max_w = max_w.max(20.0 + (item.type_label.len() as f32) * 7.2);
            }
        }
        self.adopt_shown_column_widths(bounds);
        self.col_widths[col_index] = max_w.clamp(K_COL_MIN_WIDTHS[col_index], 520.0);
        self.user_resized_columns = true;
    }

    fn ensure_text_formats(&mut self, dw: &IDWriteFactory) {
        if self.dwrite_factory.is_some() && self.body_left_format.is_some() {
            return;
        }
        self.dwrite_factory = Some(dw.clone());
        let family = ff_ui_win32::d2d_renderer::resolve_ui_text_font_family(Some(dw));
        let fam_h = HSTRING::from(family);
        let locale = HSTRING::from("");

        let make_fmt = |size: f32,
                        weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
                        align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
                        wrap: bool|
         -> Option<IDWriteTextFormat> {
            // SAFETY: Creating cached `IDWriteTextFormat`.
            unsafe {
                let fmt = dw
                    .CreateTextFormat(
                        &fam_h,
                        None,
                        weight,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        size,
                        &locale,
                    )
                    .ok()?;
                let _ = fmt.SetWordWrapping(if wrap {
                    DWRITE_WORD_WRAPPING_WRAP
                } else {
                    DWRITE_WORD_WRAPPING_NO_WRAP
                });
                let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                let _ = fmt.SetTextAlignment(align);
                if !wrap && let Ok(ellipsis) = dw.CreateEllipsisTrimmingSign(&fmt) {
                    let trim = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = fmt.SetTrimming(&trim, &ellipsis);
                }
                Some(fmt)
            }
        };

        self.body_left_format = make_fmt(
            13.5,
            DWRITE_FONT_WEIGHT_REGULAR,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            false,
        );
        self.body_right_format = make_fmt(
            13.5,
            DWRITE_FONT_WEIGHT_REGULAR,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            false,
        );
        self.caption_right_format = make_fmt(
            12.0,
            DWRITE_FONT_WEIGHT_REGULAR,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            false,
        );
        self.icon_label_wrap_format = make_fmt(
            12.5,
            DWRITE_FONT_WEIGHT_REGULAR,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            true,
        );
        self.empty_title_format = make_fmt(
            16.0,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            false,
        );
    }

    fn render_details_header(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        bounds: RectF,
        cols: &ColumnLayout,
        theme: &UiTheme,
    ) {
        let hdr_rect = RectF::new(
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.top + UiMetrics::EXPLORER_HEADER_HEIGHT,
        );
        if self.show_checkboxes {
            let hcb = self.compute_header_checkbox_rect(bounds, cols);
            let all_sel = !self.items.is_empty() && self.selected.len() == self.items.len();
            self.render_checkbox(
                renderer,
                ctx,
                hcb,
                all_sel,
                self.hovered_header_checkbox,
                theme,
            );
        }

        for i in (0..cols.visible_count).filter(|&i| cols.is_shown(i)) {
            let cell = RectF::new(
                cols.left[i],
                hdr_rect.top + 2.0,
                cols.right[i] - 2.0,
                hdr_rect.bottom - 2.0,
            );
            if self.hovered_header_col == Some(i)
                && let Some(b) = renderer.solid_brush(to_d2d_color(theme.hover_overlay))
            {
                let brush: ID2D1Brush = b.cast().expect("solid brush");
                fill_rounded_rect(ctx, to_d2d_rect(cell), &brush, 4.0);
            }
            let field = sort_field_for_details_col(i);
            let label = header_label_for_details_col(i);
            let text_rect = RectF::new(cell.left + 8.0, cell.top, cell.right - 8.0, cell.bottom);
            if i == 3 {
                if let Some(fmt) = self.caption_right_format.as_ref() {
                    draw_fmt_text(ctx, renderer, fmt, label, text_rect, theme.text_secondary);
                }
            } else if let Some(fmt) = renderer.get_text_format(TextStyle::Caption).cloned() {
                draw_fmt_text(ctx, renderer, &fmt, label, text_rect, theme.text_secondary);
            }
            if self.sort_field == field {
                let arrow = if self.sort_ascending {
                    "\u{E70E}"
                } else {
                    "\u{E70D}"
                };
                let arrow_rect =
                    RectF::new(cell.right - 20.0, cell.top, cell.right - 4.0, cell.bottom);
                if let Some(fmt) = renderer.get_text_format(TextStyle::Icon10).cloned() {
                    draw_fmt_text(ctx, renderer, &fmt, arrow, arrow_rect, theme.accent);
                }
            }
            let div_x = cols.right[i].floor() + 0.5;
            let div_col = if self.hovered_divider_col == Some(i) {
                theme.accent
            } else {
                theme.divider_subtle
            };
            if let Some(b) = renderer.solid_brush(to_d2d_color(div_col)) {
                let hr = D2D_RECT_F {
                    left: div_x,
                    top: hdr_rect.top + 7.0,
                    right: div_x + 1.0,
                    bottom: hdr_rect.bottom - 7.0,
                };
                // SAFETY: Drawing column header divider.
                unsafe {
                    ctx.FillRectangle(&hr, b);
                }
            }
        }

        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
            let y = hdr_rect.bottom.floor();
            let hr = D2D_RECT_F {
                left: bounds.left,
                top: y,
                right: bounds.right,
                bottom: y + 1.0,
            };
            // SAFETY: Drawing header bottom hairline.
            unsafe {
                ctx.FillRectangle(&hr, b);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_details_rows(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        bounds: RectF,
        cols: &ColumnLayout,
        theme: &UiTheme,
        mut icon_cache: Option<&mut IconCache>,
        dark_theme: bool,
    ) {
        let list_top = self.list_top(bounds);
        let rh = self.details_row_height();
        let sb_visible = self.compute_scrollbar(bounds).visible;
        let row_left = bounds.left + K_ROW_HORIZONTAL_INSET;
        let row_right = (bounds.right
            - if sb_visible {
                K_SCROLLBAR_TRACK_WIDTH
            } else {
                0.0
            }
            - K_ROW_HORIZONTAL_INSET)
            .max(row_left + 20.0);
        let first_idx = ((self.scroll_y / rh).floor().max(0.0)) as usize;
        let visible_rows = (((bounds.bottom - list_top) / rh).ceil().max(1.0) as usize) + 2;
        let end_idx = (first_idx + visible_rows).min(self.items.len());

        for idx in first_idx..end_idx {
            let item = &self.items[idx];
            let top = list_top + (idx as f32) * rh - self.scroll_y;
            let row_rect = RectF::new(
                row_left,
                top + K_ROW_VERTICAL_INSET,
                row_right,
                top + rh - K_ROW_VERTICAL_INSET,
            );
            let is_sel = self.selected.contains(&idx);
            let is_hov = self.hovered_index == Some(idx);
            let is_drop = self.drop_target_index == Some(idx);

            if is_sel || is_hov || is_drop {
                let bg = if is_drop {
                    theme.selection_soft
                } else if is_sel {
                    if self.is_focused {
                        theme.selection_fill
                    } else {
                        theme.selection_soft
                    }
                } else {
                    theme.hover_overlay
                };
                if let Some(brush) = renderer.solid_brush_base(to_d2d_color(bg)) {
                    fill_rounded_rect(ctx, to_d2d_rect(row_rect), brush, K_ROW_CORNER_RADIUS);
                }
            }
            if is_sel
                && self.is_focused
                && let Some(brush) = renderer.solid_brush_base(to_d2d_color(theme.selection_stroke))
            {
                draw_rounded_rect(ctx, to_d2d_rect(row_rect), brush, K_ROW_CORNER_RADIUS, 1.0);
            }
            if self.shows_focus_outline(idx)
                && let Some(brush) = renderer.solid_brush_base(to_d2d_color(theme.focus_stroke))
            {
                draw_rounded_rect(ctx, to_d2d_rect(row_rect), brush, K_ROW_CORNER_RADIUS, 1.0);
            }
            if is_drop
                && let Some(brush) =
                    renderer.solid_brush_base(to_d2d_color(theme.drop_target_stroke))
            {
                draw_rounded_rect(ctx, to_d2d_rect(row_rect), brush, K_ROW_CORNER_RADIUS, 1.5);
            }

            if self.show_checkboxes && (is_sel || is_hov) {
                let cb_rect = self.compute_checkbox_rect(&row_rect, cols);
                self.render_checkbox(renderer, ctx, cb_rect, is_sel, false, theme);
            }

            // Icon
            let icon_y = (row_rect.top + row_rect.bottom) * 0.5 - 8.0;
            let icon_rect = RectF::new(
                cols.left[0] + 6.0,
                icon_y,
                cols.left[0] + 22.0,
                icon_y + 16.0,
            );
            self.render_item_visual(
                renderer,
                ctx,
                item,
                icon_rect,
                16,
                false,
                theme,
                icon_cache.as_deref_mut(),
                None,
            );

            // Name with search highlight
            let name_rect = RectF::new(
                (cols.left[0] + 28.0).min(cols.right[0]),
                row_rect.top,
                (cols.right[0] - 8.0).max(cols.left[0] + 28.0),
                row_rect.bottom,
            );
            let mut text_col = theme.text;
            if item.is_hidden {
                text_col.a *= 0.65;
            }
            if let Some(fmt) = self.body_left_format.as_ref() {
                self.render_highlighted_text(
                    renderer, ctx, fmt, &item.name, name_rect, text_col, theme, dark_theme,
                );
            }

            // Date modified
            if cols.visible_count > 1 && cols.right[1] > cols.left[1] + 10.0 {
                let date_str = format_filetime(item.modified_time);
                let r = RectF::new(
                    cols.left[1] + 8.0,
                    row_rect.top,
                    cols.right[1] - 8.0,
                    row_rect.bottom,
                );
                if let Some(fmt) = self.body_left_format.as_ref() {
                    draw_fmt_text(ctx, renderer, fmt, &date_str, r, theme.text_secondary);
                }
            }

            // Type
            if cols.visible_count > 2 && cols.right[2] > cols.left[2] + 10.0 {
                let r = RectF::new(
                    cols.left[2] + 8.0,
                    row_rect.top,
                    cols.right[2] - 8.0,
                    row_rect.bottom,
                );
                if let Some(fmt) = self.body_left_format.as_ref() {
                    draw_fmt_text(
                        ctx,
                        renderer,
                        fmt,
                        &item.type_label,
                        r,
                        theme.text_secondary,
                    );
                }
            }

            // Size (+ proportional folder size bar!)
            if cols.visible_count > 3 && cols.right[3] > cols.left[3] + 10.0 {
                let size_rect = RectF::new(
                    cols.left[3] + 6.0,
                    row_rect.top,
                    cols.right[3] - 8.0,
                    row_rect.bottom,
                );
                if item.is_directory {
                    if item.folder_size_known {
                        if self.show_folder_size_bars
                            && self.max_folder_size_bytes > 0
                            && item.folder_size_bytes > 0
                        {
                            let ratio = (item.folder_size_bytes as f32
                                / self.max_folder_size_bytes as f32)
                                .clamp(0.04, 1.0);
                            let bar_w = size_rect.width() * ratio;
                            let bar_rect = RectF::new(
                                size_rect.right - bar_w,
                                row_rect.top + 4.0,
                                size_rect.right,
                                row_rect.bottom - 4.0,
                            );
                            let mut bar_col = theme.accent;
                            bar_col.a = 0.18;
                            if let Some(b) = renderer.solid_brush(to_d2d_color(bar_col)) {
                                let brush: ID2D1Brush = b.cast().expect("solid brush");
                                fill_rounded_rect(ctx, to_d2d_rect(bar_rect), &brush, 3.0);
                            }
                        }
                        let sz = format_size(item.folder_size_bytes);
                        if let Some(fmt) = self.body_right_format.as_ref() {
                            draw_fmt_text(ctx, renderer, fmt, &sz, size_rect, theme.text_secondary);
                        }
                    }
                } else {
                    let sz = format_size(item.size_bytes);
                    if let Some(fmt) = self.body_right_format.as_ref() {
                        draw_fmt_text(ctx, renderer, fmt, &sz, size_rect, theme.text_secondary);
                    }
                }
            }

            // Location (Search mode)
            if cols.visible_count > 4 && cols.right[4] > cols.left[4] + 10.0 {
                let r = RectF::new(
                    cols.left[4] + 8.0,
                    row_rect.top,
                    cols.right[4] - 8.0,
                    row_rect.bottom,
                );
                if let Some(fmt) = self.body_left_format.as_ref() {
                    draw_fmt_text(
                        ctx,
                        renderer,
                        fmt,
                        &item.parent_path,
                        r,
                        theme.text_tertiary,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_grid_items(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        bounds: RectF,
        theme: &UiTheme,
        mut icon_cache: Option<&mut IconCache>,
        mut thumbnail_cache: Option<&mut ThumbnailCache>,
        dark_theme: bool,
    ) {
        let gm = self.compute_grid_metrics(bounds);
        let list_top = self.list_top(bounds);
        let stride_y = gm.cell_height + gm.gap_y;
        let first_row = (((self.scroll_y - gm.pad_y) / stride_y).floor().max(0.0)) as usize;
        let vis_rows = (((bounds.bottom - list_top) / stride_y).ceil().max(1.0) as usize) + 2;
        let first_idx = (first_row * gm.columns).min(self.items.len());
        let end_idx = ((first_row + vis_rows) * gm.columns).min(self.items.len());

        let (thumb_px, icon_size_dip, is_icon_grid) = match self.display_mode {
            FileDisplayMode::ExtraLargeIcons => (128u32, 96.0, true),
            FileDisplayMode::LargeIcons => (96u32, 64.0, true),
            FileDisplayMode::MediumIcons => (64u32, 44.0, true),
            FileDisplayMode::SmallIcons => (24u32, 16.0, false),
            FileDisplayMode::List => (24u32, 16.0, false),
            FileDisplayMode::Tiles => (48u32, 40.0, false),
            FileDisplayMode::Details => (16u32, 16.0, false),
        };
        let scale = renderer.dpi_scale().max(1.0);
        let scaled_thumb_px = ((thumb_px as f32) * scale).round() as u32;

        let stride_x = gm.cell_width + gm.gap_x;
        for idx in first_idx..end_idx {
            let item = &self.items[idx];
            let row = idx / gm.columns;
            let col = idx % gm.columns;
            let cell_x = bounds.left + gm.pad_x + (col as f32) * stride_x;
            let cell_y = list_top + gm.pad_y + (row as f32) * stride_y - self.scroll_y;
            let cell = RectF::new(
                cell_x,
                cell_y,
                cell_x + gm.cell_width,
                cell_y + gm.cell_height,
            );
            let is_sel = self.selected.contains(&idx);
            let is_hov = self.hovered_index == Some(idx);
            let is_drop = self.drop_target_index == Some(idx);

            if is_sel || is_hov || is_drop {
                let bg = if is_drop {
                    theme.selection_soft
                } else if is_sel {
                    if self.is_focused {
                        theme.selection_fill
                    } else {
                        theme.selection_soft
                    }
                } else {
                    theme.hover_overlay
                };
                if let Some(brush) = renderer.solid_brush_base(to_d2d_color(bg)) {
                    fill_rounded_rect(ctx, to_d2d_rect(cell), brush, 6.0);
                }
            }
            if is_sel
                && self.is_focused
                && let Some(brush) = renderer.solid_brush_base(to_d2d_color(theme.selection_stroke))
            {
                draw_rounded_rect(ctx, to_d2d_rect(cell), brush, 6.0, 1.0);
            }
            if self.shows_focus_outline(idx)
                && let Some(brush) = renderer.solid_brush_base(to_d2d_color(theme.focus_stroke))
            {
                draw_rounded_rect(ctx, to_d2d_rect(cell), brush, 6.0, 1.0);
            }

            if is_icon_grid {
                let cx = (cell.left + cell.right) * 0.5;
                let icon_top = cell.top + 10.0;
                let icon_rect = RectF::new(
                    cx - icon_size_dip * 0.5,
                    icon_top,
                    cx + icon_size_dip * 0.5,
                    icon_top + icon_size_dip,
                );
                self.render_item_visual(
                    renderer,
                    ctx,
                    item,
                    icon_rect,
                    scaled_thumb_px,
                    true,
                    theme,
                    icon_cache.as_deref_mut(),
                    thumbnail_cache.as_deref_mut(),
                );
                let label_rect = RectF::new(
                    cell.left + 6.0,
                    icon_rect.bottom + 6.0,
                    cell.right - 6.0,
                    cell.bottom - 4.0,
                );
                if let Some(fmt) = self.icon_label_wrap_format.as_ref() {
                    draw_fmt_text(ctx, renderer, fmt, &item.name, label_rect, theme.text);
                }
            } else if self.display_mode == FileDisplayMode::Tiles {
                let icon_top = (cell.top + cell.bottom) * 0.5 - icon_size_dip * 0.5;
                let icon_rect = RectF::new(
                    cell.left + 10.0,
                    icon_top,
                    cell.left + 10.0 + icon_size_dip,
                    icon_top + icon_size_dip,
                );
                self.render_item_visual(
                    renderer,
                    ctx,
                    item,
                    icon_rect,
                    scaled_thumb_px,
                    true,
                    theme,
                    icon_cache.as_deref_mut(),
                    thumbnail_cache.as_deref_mut(),
                );
                let name_r = RectF::new(
                    icon_rect.right + 10.0,
                    cell.top + 6.0,
                    cell.right - 8.0,
                    cell.top + 28.0,
                );
                let sub_r = RectF::new(
                    icon_rect.right + 10.0,
                    cell.top + 28.0,
                    cell.right - 8.0,
                    cell.bottom - 6.0,
                );
                if let Some(fmt) = self.body_left_format.as_ref() {
                    self.render_highlighted_text(
                        renderer, ctx, fmt, &item.name, name_r, theme.text, theme, dark_theme,
                    );
                    let sub = if item.is_directory {
                        item.type_label.clone()
                    } else {
                        format!(
                            "{}  \u{2022}  {}",
                            item.type_label,
                            format_size(item.size_bytes)
                        )
                    };
                    draw_fmt_text(ctx, renderer, fmt, &sub, sub_r, theme.text_secondary);
                }
            } else {
                // SmallIcons / List
                let icon_top = (cell.top + cell.bottom) * 0.5 - 8.0;
                let icon_rect =
                    RectF::new(cell.left + 8.0, icon_top, cell.left + 24.0, icon_top + 16.0);
                self.render_item_visual(
                    renderer,
                    ctx,
                    item,
                    icon_rect,
                    16,
                    false,
                    theme,
                    icon_cache.as_deref_mut(),
                    None,
                );
                let name_r = RectF::new(
                    icon_rect.right + 8.0,
                    cell.top,
                    cell.right - 8.0,
                    cell.bottom,
                );
                if let Some(fmt) = self.body_left_format.as_ref() {
                    self.render_highlighted_text(
                        renderer, ctx, fmt, &item.name, name_r, theme.text, theme, dark_theme,
                    );
                }
            }
        }
    }

    fn render_checkbox(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        box_rect: RectF,
        checked: bool,
        hovered: bool,
        theme: &UiTheme,
    ) {
        let bg = if checked {
            theme.accent
        } else if hovered {
            theme.hover_overlay
        } else {
            ColorF::new(0.0, 0.0, 0.0, 0.0)
        };
        if bg.a > 0.0
            && let Some(b) = renderer.solid_brush(to_d2d_color(bg))
        {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(box_rect), &brush, 3.0);
        }
        let stroke = if checked {
            theme.accent
        } else {
            theme.control_stroke
        };
        if let Some(b) = renderer.solid_brush(to_d2d_color(stroke)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_rounded_rect(ctx, to_d2d_rect(box_rect), &brush, 3.0, 1.0);
        }
        if checked && let Some(fmt) = renderer.get_text_format(TextStyle::Icon10).cloned() {
            draw_fmt_text(
                ctx,
                renderer,
                &fmt,
                "\u{E73E}",
                box_rect,
                theme.text_on_accent,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_item_visual(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        item: &ExplorerFileItem,
        icon_rect: RectF,
        thumb_px: u32,
        allow_thumbnail: bool,
        theme: &UiTheme,
        icon_cache: Option<&mut IconCache>,
        thumbnail_cache: Option<&mut ThumbnailCache>,
    ) {
        if allow_thumbnail
            && !item.is_directory
            && !is_cloud_online_only(item)
            && is_thumbnail_eligible_extension(&item.extension)
            && let Some(tc) = thumbnail_cache
        {
            let rev = ContentRevision::from_item(item);
            tc.prefetch_with_revision(&item.full_path, thumb_px, rev);
            if let Some(bmp) = tc.get_with_revision(ctx, &item.full_path, thumb_px, rev) {
                // SAFETY: Drawing cached thumbnail bitmap inside `icon_rect`.
                unsafe {
                    let size = bmp.GetSize();
                    let dest = to_d2d_rect(fit_rect(icon_rect, size.width, size.height));
                    ctx.DrawBitmap(
                        &bmp,
                        Some(&dest),
                        1.0,
                        windows::Win32::Graphics::Direct2D::D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                }
                return;
            }
        }

        let key = if item.is_directory {
            K_FOLDER_ICON_KEY.to_owned()
        } else {
            icon_key_for_extension(&item.extension)
        };
        if let Some(ic) = icon_cache {
            ic.prefetch(&key);
            if let Some(bmp) = ic.get(ctx, &key) {
                let dest = to_d2d_rect(icon_rect);
                // SAFETY: Drawing cached file/folder icon bitmap into `icon_rect`.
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
                return;
            }
        }

        let (glyph, col) = if item.is_directory {
            (K_GLYPH_FOLDER, theme.folder_glyph)
        } else {
            (K_GLYPH_FILE, theme.file_glyph)
        };
        if let Some(fmt) = renderer.get_text_format(TextStyle::Icon16).cloned() {
            draw_fmt_text(ctx, renderer, &fmt, glyph, icon_rect, col);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_highlighted_text(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        format: &IDWriteTextFormat,
        text: &str,
        rect: RectF,
        text_color: ColorF,
        theme: &UiTheme,
        dark_theme: bool,
    ) {
        if self.highlight_terms.is_empty() || text.is_empty() {
            draw_fmt_text(ctx, renderer, format, text, rect, text_color);
            return;
        }
        let spans = Self::find_highlight_spans(text, &self.highlight_terms);
        if spans.is_empty() {
            draw_fmt_text(ctx, renderer, format, text, rect, text_color);
            return;
        }
        if let Some(dw) = self.dwrite_factory.as_ref() {
            let wide = to_wide(text);
            // SAFETY: Creating transient `IDWriteTextLayout` to hit-test matched highlight spans.
            if let Ok(layout) = unsafe {
                dw.CreateTextLayout(&wide, format, rect.width().max(1.0), rect.height().max(1.0))
            } {
                let mut hi_col = theme.accent;
                hi_col.a = if dark_theme { 0.30 } else { 0.22 };
                for (start, len) in spans {
                    let mut metrics =
                        [windows::Win32::Graphics::DirectWrite::DWRITE_HIT_TEST_METRICS::default();
                            4];
                    let mut actual = 0u32;
                    // SAFETY: Querying text range metrics for highlight pill.
                    let ok = unsafe {
                        layout
                            .HitTestTextRange(
                                start as u32,
                                len as u32,
                                0.0,
                                0.0,
                                Some(&mut metrics),
                                &mut actual,
                            )
                            .is_ok()
                    };
                    if ok {
                        for m in metrics.iter().take(actual as usize) {
                            let pill = RectF::new(
                                (rect.left + m.left).max(rect.left),
                                rect.top + 4.0,
                                (rect.left + m.left + m.width).min(rect.right),
                                rect.bottom - 4.0,
                            );
                            if pill.width() > 1.0
                                && let Some(brush) = renderer.solid_brush_base(to_d2d_color(hi_col))
                            {
                                fill_rounded_rect(ctx, to_d2d_rect(pill), brush, 3.0);
                            }
                        }
                    }
                }
                if let Some(brush) = renderer.solid_brush_base(to_d2d_color(text_color)) {
                    let mut origin =
                        windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE::default().point;
                    origin.x = rect.left;
                    origin.y = rect.top;
                    // SAFETY: Drawing already-shaped `IDWriteTextLayout` directly avoids a second layout pass.
                    unsafe {
                        ctx.DrawTextLayout(origin, &layout, brush, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                    }
                    return;
                }
            }
        }
        draw_fmt_text(ctx, renderer, format, text, rect, text_color);
    }

    fn render_marquee(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        bounds: RectF,
        theme: &UiTheme,
    ) {
        let list_top = self.list_top(bounds);
        let y1 = self.marquee_start_content_y - self.scroll_y + list_top;
        let y2 = self.marquee_current_content_y - self.scroll_y + list_top;
        let rect = RectF::new(
            self.marquee_start_x
                .min(self.marquee_current_x)
                .max(bounds.left),
            y1.min(y2).max(list_top),
            self.marquee_start_x
                .max(self.marquee_current_x)
                .min(bounds.right),
            y1.max(y2).min(bounds.bottom),
        );
        if rect.width() < 1.0 || rect.height() < 1.0 {
            return;
        }
        let mut fill = theme.accent;
        fill.a = 0.16;
        if let Some(b) = renderer.solid_brush(to_d2d_color(fill)) {
            let d2d_r = to_d2d_rect(rect);
            // SAFETY: Filling marquee selection rectangle.
            unsafe {
                ctx.FillRectangle(&d2d_r, b);
            }
        }
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.accent)) {
            let d2d_r = to_d2d_rect(rect);
            // SAFETY: Outlining marquee selection rectangle.
            unsafe {
                ctx.DrawRectangle(&d2d_r, b, 1.0, None);
            }
        }
    }

    fn render_scrollbar(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        sb: &ScrollbarGeometry,
        theme: &UiTheme,
    ) {
        let mut col = if self.scrollbar_dragging || self.hovered_scrollbar {
            theme.text_secondary
        } else {
            theme.text_tertiary
        };
        col.a = if self.scrollbar_dragging {
            0.70
        } else if self.hovered_scrollbar {
            0.55
        } else {
            0.35
        };
        if let Some(b) = renderer.solid_brush(to_d2d_color(col)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(sb.thumb), &brush, sb.thumb.width() * 0.5);
        }
    }

    fn render_empty_state(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        bounds: RectF,
        theme: &UiTheme,
    ) {
        let headline = if self.loading {
            if self.search_mode {
                "Searching\u{2026}"
            } else {
                "Loading\u{2026}"
            }
        } else if !self.custom_empty_headline.is_empty() {
            self.custom_empty_headline.as_str()
        } else if self.search_mode {
            "No matching items found."
        } else {
            "This folder is empty."
        };
        let cy = (bounds.top + bounds.bottom) * 0.5;
        let rect = RectF::new(
            bounds.left + 24.0,
            cy - 20.0,
            bounds.right - 24.0,
            cy + 16.0,
        );
        if let Some(fmt) = self.empty_title_format.as_ref() {
            draw_fmt_text(ctx, renderer, fmt, headline, rect, theme.text_secondary);
        }
        if !self.loading && !self.custom_empty_action_label.is_empty() {
            let action_r = self.compute_empty_action_rect(bounds);
            let bg = if self.hovered_empty_action {
                theme.control_hover
            } else {
                theme.control_fill
            };
            if let Some(b) = renderer.solid_brush(to_d2d_color(bg)) {
                let brush: ID2D1Brush = b.cast().expect("solid brush");
                fill_rounded_rect(ctx, to_d2d_rect(action_r), &brush, 6.0);
            }
            if let Some(fmt) = renderer.get_text_format(TextStyle::Body).cloned()
                && let Some(b) = renderer.solid_brush(to_d2d_color(theme.accent))
            {
                let brush: ID2D1Brush = b.cast().expect("solid brush");
                draw_text_centered(
                    ctx,
                    &fmt,
                    &self.custom_empty_action_label,
                    to_d2d_rect(action_r),
                    &brush,
                );
            }
        }
    }

    fn render_type_ahead_pill(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        bounds: RectF,
        theme: &UiTheme,
    ) {
        let w = ((self.type_ahead_buffer.len() as f32) * 8.0 + 28.0).clamp(64.0, 220.0);
        let pill = RectF::new(
            bounds.right - 24.0 - w,
            bounds.bottom - 38.0,
            bounds.right - 24.0,
            bounds.bottom - 12.0,
        );
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.surface_elevated)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(pill), &brush, 6.0);
        }
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.accent)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_rounded_rect(ctx, to_d2d_rect(pill), &brush, 6.0, 1.0);
        }
        if let Some(fmt) = self.body_left_format.as_ref() {
            let text_r = RectF::new(pill.left + 10.0, pill.top, pill.right - 10.0, pill.bottom);
            draw_fmt_text(
                ctx,
                renderer,
                fmt,
                &self.type_ahead_buffer,
                text_r,
                theme.text,
            );
        }
    }

    fn update_marquee_selection(&mut self, bounds: RectF) {
        let marquee_content = RectF::new(
            self.marquee_start_x.min(self.marquee_current_x),
            self.marquee_start_content_y
                .min(self.marquee_current_content_y),
            self.marquee_start_x.max(self.marquee_current_x),
            self.marquee_start_content_y
                .max(self.marquee_current_content_y),
        );

        let mut next = if self.marquee_ctrl || self.marquee_shift {
            self.marquee_base_selection.clone()
        } else {
            BTreeSet::new()
        };

        if !self.items.is_empty() && marquee_content.bottom > 0.0 {
            if self.display_mode == FileDisplayMode::Details {
                let rh = self.details_row_height();
                let sb_visible = self.compute_scrollbar(bounds).visible;
                let row_left = bounds.left + K_ROW_HORIZONTAL_INSET;
                let row_right = (bounds.right
                    - if sb_visible {
                        K_SCROLLBAR_TRACK_WIDTH
                    } else {
                        0.0
                    }
                    - K_ROW_HORIZONTAL_INSET)
                    .max(row_left + 20.0);

                if marquee_content.left < row_right && marquee_content.right > row_left {
                    let first_idx = ((marquee_content.top / rh).floor().max(0.0) as usize)
                        .min(self.items.len());
                    let end_idx = ((marquee_content.bottom / rh).ceil().max(0.0) as usize)
                        .min(self.items.len());
                    for idx in first_idx..end_idx {
                        let content_top = (idx as f32) * rh + K_ROW_VERTICAL_INSET;
                        let content_bottom = (idx as f32 + 1.0) * rh - K_ROW_VERTICAL_INSET;
                        if content_top < marquee_content.bottom
                            && content_bottom > marquee_content.top
                        {
                            next.insert(idx);
                        }
                    }
                }
            } else {
                let gm = self.compute_grid_metrics(bounds);
                let stride_x = gm.cell_width + gm.gap_x;
                let stride_y = gm.cell_height + gm.gap_y;
                let total_rows = self.items.len().div_ceil(gm.columns);
                let origin_x = bounds.left + gm.pad_x;

                let rel_x0 = marquee_content.left - origin_x;
                let rel_x1 = marquee_content.right - origin_x;
                let rel_y0 = marquee_content.top - gm.pad_y;
                let rel_y1 = marquee_content.bottom - gm.pad_y;

                if rel_x1 > 0.0 && rel_y1 > 0.0 && stride_x > 0.0 && stride_y > 0.0 {
                    let first_col = ((rel_x0 / stride_x).floor().max(0.0) as usize).min(gm.columns);
                    let end_col = ((rel_x1 / stride_x).ceil().max(0.0) as usize).min(gm.columns);
                    let first_row = ((rel_y0 / stride_y).floor().max(0.0) as usize).min(total_rows);
                    let end_row = ((rel_y1 / stride_y).ceil().max(0.0) as usize).min(total_rows);

                    for row in first_row..end_row {
                        let cy0 = gm.pad_y + (row as f32) * stride_y;
                        let cy1 = cy0 + gm.cell_height;
                        if cy0 >= marquee_content.bottom || cy1 <= marquee_content.top {
                            continue;
                        }
                        let row_base = row * gm.columns;
                        for col in first_col..end_col {
                            let idx = row_base + col;
                            if idx >= self.items.len() {
                                break;
                            }
                            let cx0 = origin_x + (col as f32) * stride_x;
                            let cx1 = cx0 + gm.cell_width;
                            if cx0 < marquee_content.right && cx1 > marquee_content.left {
                                next.insert(idx);
                            }
                        }
                    }
                }
            }
        }
        if next != self.selected {
            self.selected = next;
            self.recompute_selection_summary();
            self.notify_selection_changed();
        }
    }

    fn clear_selection_summary(&mut self) {
        self.summary.selected_count = 0;
        self.summary.selected_files = 0;
        self.summary.selected_folders = 0;
        self.summary.selected_file_bytes = 0;
        self.summary.selected_known_folder_bytes = 0;
        self.summary.selected_unknown_folder_count = 0;
    }

    fn recompute_selection_summary(&mut self) {
        self.clear_selection_summary();
        for &idx in &self.selected {
            if let Some(item) = self.items.get(idx) {
                add_item_to_selection_summary(&mut self.summary, item);
            }
        }
    }

    fn update_folder_size_summary_delta(
        &mut self,
        idx: usize,
        was_known: bool,
        prev_bytes: u64,
        new_bytes: u64,
    ) {
        if was_known {
            self.summary.total_known_folder_bytes = self
                .summary
                .total_known_folder_bytes
                .saturating_sub(prev_bytes)
                .saturating_add(new_bytes);
        } else {
            self.summary.total_unknown_folder_count =
                self.summary.total_unknown_folder_count.saturating_sub(1);
            self.summary.total_known_folder_bytes = self
                .summary
                .total_known_folder_bytes
                .saturating_add(new_bytes);
        }
        if self.selected.contains(&idx) {
            if was_known {
                self.summary.selected_known_folder_bytes = self
                    .summary
                    .selected_known_folder_bytes
                    .saturating_sub(prev_bytes)
                    .saturating_add(new_bytes);
            } else {
                self.summary.selected_unknown_folder_count =
                    self.summary.selected_unknown_folder_count.saturating_sub(1);
                self.summary.selected_known_folder_bytes = self
                    .summary
                    .selected_known_folder_bytes
                    .saturating_add(new_bytes);
            }
        }
    }

    fn notify_selection_changed(&self) {
        if let Some(ref cb) = self.callbacks.on_selection_changed {
            cb();
        }
    }

    fn rename_subclass_proc(
        _hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        _lparam: LPARAM,
        state: &mut RenameSubclassState,
    ) -> Option<LRESULT> {
        let send_wake = |state: &mut RenameSubclassState, act: RenameEditAction| {
            state.handled = true;
            let _ = state.action_tx.send(act);
            if state.owner_hwnd != 0 {
                // SAFETY: Waking `WindowShell` message loop immediately so queued rename action runs.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(state.owner_hwnd as *mut core::ffi::c_void)),
                        K_WM_APP_RENAME_EDIT_ACTION,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        };
        if msg == WM_GETDLGCODE {
            return Some(LRESULT(DLGC_WANTALLKEYS_VAL));
        }
        if msg == WM_KEYDOWN {
            let vk = wparam.0 as u16;
            if vk == VK_RETURN.0 {
                if !state.handled {
                    send_wake(state, RenameEditAction::Commit);
                }
                return Some(LRESULT(0));
            }
            if vk == VK_ESCAPE.0 {
                if !state.handled {
                    send_wake(state, RenameEditAction::Cancel);
                }
                return Some(LRESULT(0));
            }
        }
        if msg == WM_CHAR
            && (wparam.0 == usize::from(VK_RETURN.0) || wparam.0 == usize::from(VK_ESCAPE.0))
        {
            return Some(LRESULT(0));
        }
        if msg == WM_KILLFOCUS && !state.handled {
            send_wake(state, RenameEditAction::Cancel);
        }
        None
    }
}

impl Drop for FileListView {
    fn drop(&mut self) {
        self.parent_hwnd = 0;
        self.cancel_inline_rename();
    }
}

fn add_item_to_selection_summary(summary: &mut FileListSummary, item: &ExplorerFileItem) {
    summary.selected_count += 1;
    if item.is_directory {
        summary.selected_folders += 1;
        if item.folder_size_known {
            summary.selected_known_folder_bytes = summary
                .selected_known_folder_bytes
                .saturating_add(item.folder_size_bytes);
        } else {
            summary.selected_unknown_folder_count += 1;
        }
    } else {
        summary.selected_files += 1;
        summary.selected_file_bytes = summary.selected_file_bytes.saturating_add(item.size_bytes);
    }
}

fn sub_item_from_selection_summary(summary: &mut FileListSummary, item: &ExplorerFileItem) {
    summary.selected_count = summary.selected_count.saturating_sub(1);
    if item.is_directory {
        summary.selected_folders = summary.selected_folders.saturating_sub(1);
        if item.folder_size_known {
            summary.selected_known_folder_bytes = summary
                .selected_known_folder_bytes
                .saturating_sub(item.folder_size_bytes);
        } else {
            summary.selected_unknown_folder_count =
                summary.selected_unknown_folder_count.saturating_sub(1);
        }
    } else {
        summary.selected_files = summary.selected_files.saturating_sub(1);
        summary.selected_file_bytes = summary.selected_file_bytes.saturating_sub(item.size_bytes);
    }
}

fn compare_sort_text(left: &str, right: &str, natural_sort: bool) -> std::cmp::Ordering {
    if natural_sort {
        super::helpers::compare_natural_wide(left, right)
    } else {
        // Case-insensitive lexicographical comparison (`file10` < `file2`) with exact-case tie-break.
        let mut li = left.chars().flat_map(char::to_lowercase);
        let mut ri = right.chars().flat_map(char::to_lowercase);
        loop {
            match (li.next(), ri.next()) {
                (Some(a), Some(b)) if a != b => return a.cmp(&b),
                (Some(_), Some(_)) => {}
                (None, None) => return left.cmp(right),
                (None, Some(_)) => return std::cmp::Ordering::Less,
                (Some(_), None) => return std::cmp::Ordering::Greater,
            }
        }
    }
}

/// The list ordering contract: every path that orders or caps explorer rows must
/// compare through this type so a preselected page agrees with the displayed sort.
///
/// Ties are deliberately left as `Equal`; callers keep them in input order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListSortOrder {
    pub field: ExplorerSortField,
    pub ascending: bool,
    pub folders_first: bool,
    pub natural_sort: bool,
}

/// The parts of a row that participate in ordering, borrowed so a candidate can be
/// ranked before an [`ExplorerFileItem`] is built for it.
#[derive(Debug, Clone, Copy)]
pub struct SortRowRef<'a> {
    pub is_directory: bool,
    pub match_tier: SearchMatchTier,
    pub name: &'a str,
    pub full_path: &'a str,
    pub type_label: &'a str,
    pub effective_size: u64,
    pub modified_time: u64,
}

impl<'a> From<&'a ExplorerFileItem> for SortRowRef<'a> {
    fn from(item: &'a ExplorerFileItem) -> Self {
        Self {
            is_directory: item.is_directory,
            match_tier: item.match_tier,
            name: &item.name,
            full_path: &item.full_path,
            type_label: &item.type_label,
            effective_size: if item.is_directory {
                item.folder_size_bytes
            } else {
                item.size_bytes
            },
            modified_time: item.modified_time,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Row comparisons made by the current thread, so tests can prove which thread sorts.
    pub(super) static ROW_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn note_row_comparison() {
    #[cfg(test)]
    ROW_COMPARISONS.set(ROW_COMPARISONS.get() + 1);
}

impl ListSortOrder {
    /// Sorts `items` stably into this order.
    pub fn sort(&self, items: &mut [ExplorerFileItem]) {
        FileListView::sort_items_with_options(
            items,
            self.field,
            self.ascending,
            self.folders_first,
            self.natural_sort,
        );
    }

    #[must_use]
    pub fn compare(&self, a: &SortRowRef<'_>, b: &SortRowRef<'_>) -> std::cmp::Ordering {
        note_row_comparison();
        let text = |l: &str, r: &str| compare_sort_text(l, r, self.natural_sort);
        if self.field == ExplorerSortField::Relevance {
            return (a.match_tier as u8)
                .cmp(&(b.match_tier as u8))
                .then_with(|| text(a.name, b.name));
        }
        if self.folders_first && a.is_directory != b.is_directory {
            return b.is_directory.cmp(&a.is_directory);
        }
        let ord = match self.field {
            ExplorerSortField::Name | ExplorerSortField::Relevance => text(a.name, b.name),
            ExplorerSortField::Path => text(a.full_path, b.full_path),
            ExplorerSortField::DateModified => a.modified_time.cmp(&b.modified_time),
            ExplorerSortField::Size => a.effective_size.cmp(&b.effective_size),
            ExplorerSortField::Type => {
                text(a.type_label, b.type_label).then_with(|| text(a.name, b.name))
            }
        };
        if self.ascending { ord } else { ord.reverse() }
    }
}

/// The stable order of `items` by name or by path.
fn compute_text_sort_permutation(
    items: &[ExplorerFileItem],
    field: ExplorerSortField,
    ascending: bool,
    folders_first: bool,
    natural_sort: bool,
) -> Vec<u32> {
    struct Row<'a> {
        key: Option<NaturalSortKey>,
        text: &'a str,
        index: u32,
        is_directory: bool,
    }
    fn text_of(item: &ExplorerFileItem, field: ExplorerSortField) -> &str {
        if field == ExplorerSortField::Path {
            &item.full_path
        } else {
            &item.name
        }
    }
    // Rows of one folder often start alike, and a key only covers about 16 characters, so it
    // begins where the texts start to differ.
    let skipped = if natural_sort {
        shared_natural_prefix(items.iter().map(|item| text_of(item, field)))
    } else {
        0
    };
    let mut rows: Vec<Row<'_>> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let text = text_of(item, field);
            Row {
                key: natural_sort.then(|| NaturalSortKey::new(&text[skipped..])),
                text,
                index: i as u32,
                is_directory: item.is_directory,
            }
        })
        .collect();
    rows.sort_unstable_by(|a, b| {
        note_row_comparison();
        if folders_first && a.is_directory != b.is_directory {
            return b.is_directory.cmp(&a.is_directory);
        }
        let ord = a
            .key
            .zip(b.key)
            .and_then(|(ka, kb)| ka.compare(&kb))
            .unwrap_or_else(|| compare_sort_text(a.text, b.text, natural_sort));
        let directed = if ascending { ord } else { ord.reverse() };
        directed.then_with(|| a.index.cmp(&b.index))
    });
    rows.into_iter().map(|row| row.index).collect()
}

fn compute_sort_permutation(
    items: &[ExplorerFileItem],
    field: ExplorerSortField,
    ascending: bool,
    folders_first: bool,
    natural_sort: bool,
) -> Vec<u32> {
    if matches!(field, ExplorerSortField::Name | ExplorerSortField::Path) {
        return compute_text_sort_permutation(items, field, ascending, folders_first, natural_sort);
    }

    let mut order: Vec<u32> = (0..items.len() as u32).collect();
    let sort_order = ListSortOrder {
        field,
        ascending,
        folders_first,
        natural_sort,
    };
    order.sort_unstable_by(|&ai, &bi| {
        sort_order
            .compare(
                &SortRowRef::from(&items[ai as usize]),
                &SortRowRef::from(&items[bi as usize]),
            )
            .then_with(|| ai.cmp(&bi))
    });
    order
}

fn apply_permutation_in_place<T>(slice: &mut [T], order: &mut [u32]) {
    // `order[dst] = src` means final `slice[dst]` must receive original `slice[src]`.
    // Cycle-chase each unvisited slot using `u32::MAX` as visited sentinel.
    for start in 0..order.len() {
        let mut src = order[start];
        if src == u32::MAX || src as usize == start {
            order[start] = u32::MAX;
            continue;
        }
        let mut dst = start;
        loop {
            order[dst] = u32::MAX;
            let next_src = order[src as usize];
            if next_src == u32::MAX || next_src as usize == start {
                slice.swap(dst, src as usize);
                order[src as usize] = u32::MAX;
                break;
            }
            slice.swap(dst, src as usize);
            dst = src as usize;
            src = next_src;
        }
    }
}

fn is_cloud_online_only(item: &ExplorerFileItem) -> bool {
    item.is_cloud_placeholder || (item.attributes & K_CLOUD_PLACEHOLDER_ATTRIBUTES) != 0
}

fn is_structured_filter_token(token: &str) -> bool {
    let trimmed = token.trim_start_matches(['-', '!']);
    let Some(colon) = trimmed.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let prefix = trimmed[..colon].to_ascii_lowercase();
    matches!(
        prefix.as_str(),
        "size"
            | "date"
            | "modified"
            | "dm"
            | "created"
            | "type"
            | "kind"
            | "ext"
            | "path"
            | "in"
            | "scope"
            | "is"
            | "ondisk"
            | "allocated"
    )
}

fn sort_field_for_details_col(col: usize) -> ExplorerSortField {
    match col {
        0 => ExplorerSortField::Name,
        1 => ExplorerSortField::DateModified,
        2 => ExplorerSortField::Type,
        3 => ExplorerSortField::Size,
        4 => ExplorerSortField::Path,
        _ => ExplorerSortField::Name,
    }
}

fn header_label_for_details_col(col: usize) -> &'static str {
    match col {
        0 => "Name",
        1 => "Date modified",
        2 => "Type",
        3 => "Size",
        4 => "Location",
        _ => "",
    }
}

#[cfg(test)]
fn rects_intersect(a: &RectF, b: &RectF) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn read_window_text(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    // SAFETY: Reading UTF-16 text from `hwnd`.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return String::new();
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return String::new();
        }
        from_wide_null(&buf[..=copied as usize])
    }
}

/// Shares `available` among the details columns, which hold their preferred widths. Name takes
/// what is left over. In a narrow pane the others shrink first, and then those that say least
/// give up their place (width 0) so that none is cut off.
fn fit_column_widths(widths: &mut [f32], available: f32) {
    const K_DROP_ORDER: [usize; 4] = [2, 1, 4, 3];
    let mut shown = [true; 5];
    let sum = |shown: &[bool; 5], width: &dyn Fn(usize) -> f32| -> f32 {
        (1..widths.len()).filter(|&i| shown[i]).map(width).sum()
    };
    for i in K_DROP_ORDER {
        if K_COL_MIN_WIDTHS[0] + sum(&shown, &|i| K_COL_MIN_WIDTHS[i]) <= available {
            break;
        }
        shown[i] = false;
    }
    let preferred = sum(&shown, &|i| widths[i]);
    let least = sum(&shown, &|i| K_COL_MIN_WIDTHS[i]);
    let room = (available - K_COL_MIN_WIDTHS[0]).clamp(least, preferred.max(least));
    let share = if preferred > least {
        (room - least) / (preferred - least)
    } else {
        0.0
    };
    for i in 1..widths.len() {
        widths[i] = if shown[i] {
            K_COL_MIN_WIDTHS[i] + (widths[i] - K_COL_MIN_WIDTHS[i]) * share
        } else {
            0.0
        };
    }
    widths[0] = (available - room).clamp(K_COL_MIN_WIDTHS[0], 680.0);
}

/// Brings back columns that had no room when the user began to size another one, as soon as
/// there is room for them.
fn restore_dropped_columns(widths: &mut [f32], available: f32) {
    for i in 1..widths.len() {
        let free = available - widths.iter().sum::<f32>();
        if widths[i] <= 0.0 && free >= K_COL_MIN_WIDTHS[i] {
            widths[i] = K_COL_PREFERRED_WIDTHS[i].min(free);
        }
    }
}

fn draw_fmt_text(
    ctx: &ID2D1DeviceContext,
    renderer: &mut D2DRenderer,
    fmt: &IDWriteTextFormat,
    text: &str,
    rect: RectF,
    color: ColorF,
) {
    if text.is_empty() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let Some(brush) = renderer.solid_brush_base(to_d2d_color(color)) else {
        return;
    };
    let wide = to_wide(text);
    let d2d_r = to_d2d_rect(rect);
    // SAFETY: Drawing text clipped to `rect`.
    unsafe {
        ctx.DrawText(
            &wide,
            fmt,
            &d2d_r,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
    let _ = (
        DWRITE_FACTORY_TYPE_SHARED,
        DWRITE_TEXT_METRICS::default(),
        DWriteCreateFactory::<IDWriteFactory>,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_columns_always_fit_the_pane() {
        let preferred = [340.0, 156.0, 136.0, 108.0, 240.0];
        for count in [4, 5] {
            for available in (200..1600).step_by(7) {
                let available = available as f32;
                let mut widths = preferred;
                fit_column_widths(&mut widths[..count], available);
                let used: f32 = widths[..count].iter().sum();
                assert!(
                    used <= available + 0.5,
                    "{count} at {available}: {widths:?}"
                );
                for i in 0..count {
                    assert!(
                        widths[i] == 0.0 || widths[i] >= K_COL_MIN_WIDTHS[i] - 0.01,
                        "{count} at {available}: {widths:?}"
                    );
                }
                assert!(widths[0] > 0.0);
            }
        }
        // With enough room, every column keeps its preferred width and Name gets the rest.
        let mut wide = preferred;
        fit_column_widths(&mut wide[..4], 900.0);
        assert_eq!(wide[..4], [500.0, 156.0, 136.0, 108.0]);
        // A narrow pane keeps the size and drops the type.
        let mut narrow = preferred;
        fit_column_widths(&mut narrow[..4], 290.0);
        assert!(narrow[2] == 0.0 && narrow[3] > 0.0, "{narrow:?}");
    }

    fn make_items(count: usize) -> Vec<ExplorerFileItem> {
        (0..count)
            .map(|i| ExplorerFileItem {
                name: format!("file_{i:04}.txt"),
                full_path: format!(r"C:\Dir\file_{i:04}.txt"),
                ..ExplorerFileItem::default()
            })
            .collect()
    }

    fn brute_force_marquee(view: &FileListView, bounds: RectF, marquee: RectF) -> BTreeSet<usize> {
        let list_top = view.list_top(bounds);
        let mut expected = BTreeSet::new();
        for idx in 0..view.items.len() {
            let screen_r = view.get_item_rect(idx, bounds);
            let content_r = RectF::new(
                screen_r.left,
                screen_r.top - list_top + view.scroll_y,
                screen_r.right,
                screen_r.bottom - list_top + view.scroll_y,
            );
            if rects_intersect(&content_r, &marquee) {
                expected.insert(idx);
            }
        }
        expected
    }

    #[test]
    fn marquee_selection_matches_brute_force_in_details_and_grid_modes() {
        let bounds = RectF::new(10.0, 20.0, 610.0, 420.0);
        for mode in [FileDisplayMode::Details, FileDisplayMode::LargeIcons] {
            let mut view = FileListView::new();
            view.set_display_mode(mode);
            view.set_items(make_items(200), false);
            view.scroll_y = 95.0;

            for (x0, y0, x1, y1) in [
                (20.0, 10.0, 300.0, 260.0),
                (150.0, 120.0, 520.0, 480.0),
                (0.0, 0.0, 5.0, 5.0),
                (50.0, 1000.0, 400.0, 1400.0),
            ] {
                view.marquee_start_x = x0;
                view.marquee_current_x = x1;
                view.marquee_start_content_y = y0;
                view.marquee_current_content_y = y1;
                view.marquee_ctrl = false;
                view.marquee_shift = false;
                view.update_marquee_selection(bounds);

                let marquee = RectF::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1));
                let expected = brute_force_marquee(&view, bounds, marquee);
                assert_eq!(
                    view.selected, expected,
                    "marquee mismatch in mode {mode:?} for ({x0},{y0})-({x1},{y1})"
                );
            }
        }
    }

    #[test]
    fn sort_items_indirect_permutation_matches_stable_reference() {
        let mut items: Vec<ExplorerFileItem> = (0..300usize)
            .map(|i| {
                let n = (i * 73) % 150; // intentional duplicate names to verify stability
                ExplorerFileItem {
                    name: format!("Item_{n}_v{}.rs", n % 5),
                    full_path: format!(r"C:\Dir\Item_{n}_v{}_{i}.rs", n % 5),
                    size_bytes: i as u64, // unique original index tag
                    is_directory: i % 11 == 0,
                    ..ExplorerFileItem::default()
                }
            })
            .collect();

        for (field, asc) in [
            (ExplorerSortField::Name, true),
            (ExplorerSortField::Name, false),
            (ExplorerSortField::Path, true),
            (ExplorerSortField::Path, false),
        ] {
            let mut expected = items.clone();
            expected.sort_by(|a, b| {
                let dir_cmp = b.is_directory.cmp(&a.is_directory);
                if dir_cmp != std::cmp::Ordering::Equal {
                    return dir_cmp;
                }
                let ord = if field == ExplorerSortField::Path {
                    super::super::helpers::compare_natural_wide(&a.full_path, &b.full_path)
                } else {
                    super::super::helpers::compare_natural_wide(&a.name, &b.name)
                };
                if asc { ord } else { ord.reverse() }
            });
            FileListView::sort_items(&mut items, field, asc);
            let actual_tags: Vec<u64> = items.iter().map(|it| it.size_bytes).collect();
            let expected_tags: Vec<u64> = expected.iter().map(|it| it.size_bytes).collect();
            assert_eq!(
                actual_tags, expected_tags,
                "mismatch for ({field:?}, {asc})"
            );
        }
    }

    /// A search or listing may come from the engine first and from the disk the next time.
    #[test]
    fn selection_survives_rows_that_lose_their_index_identity() {
        let row = |frn: u64, created: u64| ExplorerFileItem {
            name: "a.txt".to_owned(),
            full_path: r"C:\Work\a.txt".to_owned(),
            volume_row_id: i64::from(frn != 0),
            frn,
            created_time: created,
            ..Default::default()
        };
        for (next, kept) in [
            (row(0, 77), true),
            (row(0, 78), false), // Another file has the name now.
            (row(0, 0), false),
            (row(9, 77), false),
        ] {
            let mut list = FileListView::new();
            list.set_items(vec![row(8, 77)], false);
            list.select_by_path(r"C:\Work\a.txt", true);
            assert_eq!(list.selected_count(), 1);
            list.set_items(vec![next], true);
            assert_eq!(list.selected_count(), usize::from(kept));
        }

        // A rename in progress goes on through that refresh and the ones after it.
        let mut list = FileListView::new();
        list.set_items(vec![row(8, 77)], false);
        list.select_by_path(r"C:\Work\a.txt", true);
        assert!(list.begin_inline_rename_draft_for_test("b.txt"));
        for frn in [0, 0, 8, 0] {
            list.set_items(vec![row(frn, 77)], true);
            assert!(list.is_renaming());
        }
        list.set_items(vec![row(9, 77)], true);
        assert!(!list.is_renaming(), "another file");
    }

    #[test]
    fn r1_r3_same_folder_refresh_identity_rename_retargeting_and_summary_invariants() {
        let make_indexed = |name: &str, frn: u64, size: u64, is_dir: bool| ExplorerFileItem {
            name: name.to_owned(),
            full_path: format!(r"C:\Work\{name}"),
            parent_path: r"C:\Work".to_owned(),
            size_bytes: size,
            is_directory: is_dir,
            volume_row_id: 1,
            frn,
            frn_high: 0,
            ..ExplorerFileItem::default()
        };

        let mut view = FileListView::new();
        view.last_bounds = RectF::new(0.0, 0.0, 800.0, 400.0);
        let initial = vec![
            make_indexed("DirA", 10, 0, true),
            make_indexed("alpha.txt", 101, 100, false),
            make_indexed("beta.txt", 102, 250, false),
            make_indexed("gamma.txt", 103, 500, false),
        ];
        view.replace_items(initial, ListReplaceMode::Navigation);
        assert_eq!(view.summary(), view.recompute_summary_oracle());
        assert_eq!(view.summary().total_items, 4);
        assert_eq!(view.summary().total_file_bytes, 850);

        // Select beta.txt (FRN 102) and start an inline rename draft.
        view.select_index(2, false);
        assert_eq!(view.summary(), view.recompute_summary_oracle());
        assert!(view.begin_inline_rename_draft_for_test("beta_draft.txt"));
        assert!(view.is_renaming());
        assert_eq!(view.rename_index(), Some(2));
        view.set_scroll_y_for_test(12.0);

        // 1) Same-folder refresh that reorders rows (inserts aaa.txt before beta.txt):
        //    FRN 102 survives at index 3 -> draft, focus, anchor, selection all survive!
        let reordered = vec![
            make_indexed("DirA", 10, 0, true),
            make_indexed("aaa.txt", 100, 50, false),
            make_indexed("alpha.txt", 101, 100, false),
            make_indexed("beta.txt", 102, 250, false),
            make_indexed("gamma.txt", 103, 500, false),
        ];
        let out = view.replace_items(reordered, ListReplaceMode::SameFolderRefresh);
        assert!(view.is_renaming());
        assert!(out.rename_reindexed);
        assert!(!out.rename_cancelled);
        assert_eq!(view.rename_index(), Some(3));
        assert_eq!(view.rename_draft_text_for_test(), Some("beta_draft.txt"));
        assert_eq!(view.focused_index(), Some(3));
        assert_eq!(view.anchor_index(), Some(3));
        assert_eq!(
            view.selected_indices().iter().copied().collect::<Vec<_>>(),
            vec![3]
        );
        assert_eq!(view.summary(), view.recompute_summary_oracle());

        // 2) Same-path replacement: beta.txt is deleted and recreated with NEW FRN 999!
        //    Draft MUST cancel and NEVER retarget FRN 999; selection MUST NOT transfer to FRN 999!
        let replaced_same_name = vec![
            make_indexed("DirA", 10, 0, true),
            make_indexed("aaa.txt", 100, 50, false),
            make_indexed("alpha.txt", 101, 100, false),
            make_indexed("beta.txt", 999, 9999, false),
            make_indexed("gamma.txt", 103, 500, false),
        ];
        let out2 = view.replace_items(replaced_same_name, ListReplaceMode::SameFolderRefresh);
        assert!(
            !view.is_renaming(),
            "rename draft must cancel on same-path FRN replacement"
        );
        assert!(out2.rename_cancelled);
        assert!(
            view.selected_indices().is_empty(),
            "selection must not transfer to replacement FRN"
        );
        assert_eq!(view.summary(), view.recompute_summary_oracle());

        // 3) Multiselect + sort_in_place (zero clones) + folder size update + select_all + clear
        view.select_index(0, false); // DirA
        view.add_to_selection(2); // alpha.txt (100)
        view.add_to_selection(4); // gamma.txt (500)
        assert_eq!(view.summary(), view.recompute_summary_oracle());
        assert_eq!(view.summary().selected_count, 3);
        assert_eq!(view.summary().selected_files, 2);
        assert_eq!(view.summary().selected_folders, 1);
        assert_eq!(view.summary().selected_file_bytes, 600);

        let reps_before_sort = view.replacement_count();
        view.sort_in_place(ExplorerSortField::Size, false);
        assert_eq!(
            view.replacement_count(),
            reps_before_sort,
            "sort_in_place must NOT rebuild/replace the item list"
        );
        assert_eq!(view.summary(), view.recompute_summary_oracle());
        let selected_frns: BTreeSet<u64> =
            view.selected_items().into_iter().map(|it| it.frn).collect();
        assert_eq!(selected_frns, BTreeSet::from([10, 101, 103]));

        assert!(view.update_folder_size_for_identity(r"C:\Work\DirA", 1, 10, 0, 4096, 12));
        assert_eq!(view.summary(), view.recompute_summary_oracle());
        assert_eq!(view.selected_total_bytes(), (600 + 4096, true));

        view.select_all();
        assert_eq!(view.summary(), view.recompute_summary_oracle());
        assert_eq!(view.summary().selected_count, 5);

        view.remove_from_selection(1);
        assert_eq!(view.summary(), view.recompute_summary_oracle());

        view.clear_selection();
        assert_eq!(view.summary(), view.recompute_summary_oracle());
        assert_eq!(view.summary().selected_count, 0);
    }

    #[test]
    fn e2_folders_first_and_natural_sort_options_govern_mixed_and_file2_file10_order() {
        let make = |name: &str, is_dir: bool| ExplorerFileItem {
            name: name.to_owned(),
            full_path: format!(r"C:\Mix\{name}"),
            is_directory: is_dir,
            ..Default::default()
        };
        let base = vec![
            make("file10.txt", false),
            make("zeta_dir", true),
            make("file2.txt", false),
            make("alpha.txt", false),
            make("file1.txt", false),
            make("beta_dir", true),
        ];

        // 1. Default: folders_first=true, natural_sort=true
        let mut v1 = FileListView::new();
        v1.set_sort_options(true, true);
        v1.set_items(base.clone(), false);
        v1.sort_in_place(ExplorerSortField::Name, true);
        let names1: Vec<&str> = v1.items().iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names1,
            vec![
                "beta_dir",
                "zeta_dir",
                "alpha.txt",
                "file1.txt",
                "file2.txt",
                "file10.txt"
            ]
        );

        // 2. folders_first=false, natural_sort=true -> mixed files & folders, natural numbers
        let mut v2 = FileListView::new();
        v2.set_sort_options(false, true);
        v2.set_items(base.clone(), false);
        v2.sort_in_place(ExplorerSortField::Name, true);
        let names2: Vec<&str> = v2.items().iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names2,
            vec![
                "alpha.txt",
                "beta_dir",
                "file1.txt",
                "file2.txt",
                "file10.txt",
                "zeta_dir"
            ]
        );

        // 3. folders_first=false, natural_sort=false -> mixed files & folders, lexicographical (`file10` < `file2`)
        let mut v3 = FileListView::new();
        v3.set_sort_options(false, false);
        v3.set_items(base.clone(), false);
        v3.sort_in_place(ExplorerSortField::Name, true);
        let names3: Vec<&str> = v3.items().iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names3,
            vec![
                "alpha.txt",
                "beta_dir",
                "file1.txt",
                "file10.txt",
                "file2.txt",
                "zeta_dir"
            ]
        );

        // 4. folders_first=true, natural_sort=false -> grouped folders, lexicographical (`file10` < `file2`)
        let mut items4 = base;
        FileListView::sort_items_with_options(
            &mut items4,
            ExplorerSortField::Name,
            true,
            true,
            false,
        );
        let names4: Vec<&str> = items4.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names4,
            vec![
                "beta_dir",
                "zeta_dir",
                "alpha.txt",
                "file1.txt",
                "file10.txt",
                "file2.txt"
            ]
        );

        // 5. Large list (>= 128 items) uses the indirect permutation path and must also honor options.
        let mut large: Vec<ExplorerFileItem> = (0..140)
            .map(|i| make(&format!("item{i}.txt"), i % 10 == 0))
            .collect();
        FileListView::sort_items_with_options(
            &mut large,
            ExplorerSortField::Name,
            true,
            false,
            false,
        );
        let pos10 = large.iter().position(|i| i.name == "item10.txt").unwrap();
        let pos2 = large.iter().position(|i| i.name == "item2.txt").unwrap();
        assert!(
            pos10 < pos2,
            "lexicographical large sort must place item10 before item2"
        );
    }

    #[test]
    fn an_awaited_item_is_selected_when_its_listing_arrives() {
        let item = |name: &str| ExplorerFileItem {
            name: name.to_owned(),
            full_path: format!(r"C:\T\{name}"),
            ..Default::default()
        };
        let mut view = FileListView::new();
        view.set_items(vec![item("old.txt")], false);
        view.select_when_listed(r"c:\t\NEW.txt");
        assert!(view.selected_paths().is_empty());
        view.set_items(Vec::new(), false);
        view.set_items(vec![item("a.txt"), item("new.txt")], false);
        assert_eq!(view.selected_paths(), [r"C:\T\new.txt"]);

        // Another folder's listing ends the wait.
        view.select_when_listed(r"C:\T\never.txt");
        view.set_items(vec![item("b.txt")], false);
        view.set_items(vec![item("never.txt")], false);
        assert!(view.selected_paths().is_empty());
    }

    #[test]
    fn a_very_short_list_still_lays_out_its_scrollbar() {
        let mut view = FileListView::new();
        view.set_items(make_items(200), false);
        for mode in [FileDisplayMode::Details, FileDisplayMode::LargeIcons] {
            view.set_display_mode(mode);
            for height in 0..120 {
                let bounds = RectF::new(0.0, 0.0, 300.0, height as f32);
                let bar = view.compute_scrollbar(bounds);
                assert!(bar.thumb.height() <= bar.track.height().max(1.0) + 0.01);
                let _ = view.on_mouse_move(290.0, height as f32 - 1.0, bounds, 0);
            }
        }
    }

    fn at(view: &FileListView, idx: usize, bounds: RectF) -> (f32, f32) {
        let r = view.get_item_rect(idx, bounds);
        (r.left + 60.0, (r.top + r.bottom) * 0.5)
    }

    fn named(names: &[&str]) -> Vec<ExplorerFileItem> {
        names
            .iter()
            .map(|name| ExplorerFileItem {
                name: (*name).to_owned(),
                full_path: format!(r"C:\Dir\{name}"),
                ..ExplorerFileItem::default()
            })
            .collect()
    }

    fn selected_names(view: &FileListView) -> Vec<&str> {
        view.selected_items()
            .iter()
            .map(|it| it.name.as_str())
            .collect()
    }

    #[test]
    fn releasing_after_a_refresh_selects_the_pressed_file() {
        let b = RectF::new(0.0, 0.0, 800.0, 400.0);
        for (rows, expected) in [
            (vec!["0.txt", "a.txt", "b.txt", "c.txt"], vec!["b.txt"]),
            // The pressed file is gone: the others stay selected.
            (vec!["a.txt", "c.txt"], vec!["a.txt", "c.txt"]),
        ] {
            let mut view = FileListView::new();
            view.set_items(named(&["a.txt", "b.txt", "c.txt"]), false);
            view.select_all();
            let (x, y) = at(&view, 1, b);
            view.on_lbutton_down(x, y, b, false, false);
            view.set_items(named(&rows), true);
            view.on_lbutton_up(x, y, b, false, false);
            assert_eq!(selected_names(&view), expected);
            assert_eq!(view.summary(), view.recompute_summary_oracle());
        }

        let mut view = FileListView::new();
        view.set_items(named(&["a.txt", "b.txt", "c.txt"]), false);
        view.select_all();
        let (x, y) = at(&view, 0, b);
        view.on_lbutton_down(x, y, b, false, false);
        view.sort_in_place(ExplorerSortField::Name, false);
        view.on_lbutton_up(x, y, b, false, false);
        assert_eq!(selected_names(&view), ["a.txt"]);
    }

    #[test]
    fn a_drag_after_a_refresh_only_starts_from_the_pressed_file() {
        use std::{cell::RefCell, rc::Rc};
        let b = RectF::new(0.0, 0.0, 800.0, 400.0);
        let drag = |change: &dyn Fn(&mut FileListView)| {
            let dragged = Rc::new(RefCell::new(Vec::new()));
            let sink = Rc::clone(&dragged);
            let mut view = FileListView::new();
            view.callbacks.on_start_drag = Some(Box::new(move |paths| {
                sink.borrow_mut().extend_from_slice(paths);
            }));
            view.set_items(named(&["a.txt", "b.txt", "c.txt"]), false);
            view.select_index(0, false);
            view.add_to_selection(1);
            let (x, y) = at(&view, 1, b);
            view.on_lbutton_down(x, y, b, false, false);
            change(&mut view);
            view.on_mouse_move(x + 40.0, y, b, 1);
            dragged.take()
        };
        assert_eq!(
            drag(&|view| view.set_items(named(&["0.txt", "a.txt", "b.txt"]), true)),
            [r"C:\Dir\a.txt", r"C:\Dir\b.txt"]
        );
        // The pressed file was deleted.
        assert!(drag(&|view| view.set_items(named(&["a.txt", "c.txt"]), true)).is_empty());
        // A finished operation selected its result while the button was down.
        assert!(
            drag(&|view| {
                view.select_when_listed(r"C:\Dir\new.txt");
                view.set_items(named(&["a.txt", "b.txt", "new.txt"]), true);
            })
            .is_empty()
        );
    }

    #[test]
    fn a_marquee_keeps_its_starting_selection_by_file_across_a_refresh() {
        let b = RectF::new(0.0, 0.0, 800.0, 400.0);
        let mut view = FileListView::new();
        view.set_items(named(&["a.txt", "b.txt", "c.txt"]), false);
        view.select_index(1, false);
        view.on_lbutton_down(300.0, 380.0, b, true, false);
        view.set_items(named(&["0.txt", "a.txt", "b.txt", "c.txt"]), true);
        view.on_mouse_move(320.0, 370.0, b, 1);
        assert_eq!(selected_names(&view), ["b.txt"]);
        // Another folder ends the marquee.
        view.set_items(named(&["x.txt", "y.txt"]), false);
        view.on_mouse_move(320.0, 40.0, b, 1);
        assert!(view.selected_paths().is_empty());
    }

    #[test]
    fn a_double_click_only_opens_the_row_of_its_first_click() {
        use std::{cell::RefCell, rc::Rc};
        let b = RectF::new(0.0, 0.0, 800.0, 400.0);
        let opened = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&opened);
        let mut view = FileListView::new();
        view.callbacks.on_activate_item = Some(Box::new(move |item| {
            sink.borrow_mut().push(item.name.clone());
        }));
        let click = |view: &mut FileListView, x, y| {
            view.on_lbutton_down(x, y, b, false, false);
            view.on_lbutton_up(x, y, b, false, false);
        };
        view.set_items(named(&["a.txt", "b.txt"]), false);
        let (x, y) = at(&view, 1, b);
        click(&mut view, x, y);
        assert!(view.on_lbutton_dblclk(x, y, b));
        click(&mut view, x, y);
        view.set_items(named(&["0.txt", "a.txt", "b.txt"]), true);
        assert!(!view.on_lbutton_dblclk(x, y, b));
        click(&mut view, x, y);
        view.set_items(named(&["other.txt", "folder.txt"]), false);
        assert!(!view.on_lbutton_dblclk(x, y, b));
        assert_eq!(opened.take(), ["b.txt"]);
        // More search results arrive while the file stays where it is.
        click(&mut view, x, y);
        view.set_items(named(&["other.txt", "folder.txt", "more.txt"]), false);
        assert!(view.on_lbutton_dblclk(x, y, b));
        assert_eq!(opened.take(), ["folder.txt"]);
    }

    #[test]
    fn ending_a_rename_leaves_the_focus_where_the_user_put_it() {
        // SAFETY: Creates hidden windows owned by this thread.
        let create = |class: &str, style, parent| unsafe {
            CreateWindowExW(
                Default::default(),
                &HSTRING::from(class),
                None,
                style,
                0,
                0,
                400,
                300,
                parent,
                None,
                None,
                None,
            )
            .expect("test window")
        };
        let parent = create("STATIC", Default::default(), None);
        let address = create("EDIT", WS_CHILD, Some(parent));
        // SAFETY: Reads this thread's focus window.
        let focus = || unsafe { GetFocus() };
        let bounds = RectF::new(0.0, 0.0, 400.0, 300.0);
        let mut view = FileListView::new();
        view.set_items(make_items(3), false);
        view.select_index(1, false);

        assert!(view.begin_inline_rename(parent, bounds, 1.0, false));
        assert_eq!(focus(), view.rename_edit_hwnd());
        // SAFETY: `address` is a live window of this thread.
        unsafe {
            let _ = SetFocus(Some(address));
        }
        view.process_pending_rename_actions();
        assert!(!view.is_renaming());
        assert_eq!(focus(), address);

        assert!(view.begin_inline_rename(parent, bounds, 1.0, false));
        view.cancel_inline_rename();
        assert_eq!(focus(), parent, "Escape returns to the list");

        drop(view);
        // SAFETY: Destroys the windows created above.
        unsafe {
            DestroyWindow(parent).expect("destroy test window");
        }
    }

    #[test]
    fn sizing_a_column_leaves_the_others_where_they_are() {
        let shown = |view: &FileListView, bounds: RectF| {
            let cols = view.compute_details_columns(bounds);
            (0..cols.visible_count)
                .map(|i| cols.right[i] - cols.left[i])
                .collect::<Vec<_>>()
        };
        for pane_width in [420.0, 700.0, 1400.0] {
            let bounds = RectF::new(0.0, 0.0, pane_width, 600.0);
            let mut view = FileListView::new();
            view.set_items(named(&["a.txt", "b.txt"]), false);
            view.display_mode = FileDisplayMode::Details;
            let before = shown(&view, bounds);
            let cols = view.compute_details_columns(bounds);
            let (x, y) = (cols.right[0], bounds.top + 8.0);
            assert!(view.on_lbutton_down(x, y, bounds, false, false));
            // Pressing the divider alone changes nothing.
            assert_eq!(shown(&view, bounds), before);
            view.on_mouse_move(x - 10.0, y, bounds, 1);
            let after = shown(&view, bounds);
            let sized = (before[0] - 10.0).max(K_COL_MIN_WIDTHS[0]);
            assert!((after[0] - sized).abs() < 0.01, "{before:?} {after:?}");
            for i in 1..before.len() {
                assert!(
                    (after[i] - before[i]).abs() < 0.01,
                    "{pane_width}: column {i}"
                );
            }
            // Columns that had no room come back in a wide pane.
            let wide = shown(&view, RectF::new(0.0, 0.0, 1400.0, 600.0));
            assert!(wide.iter().all(|&w| w > 0.0), "{wide:?}");
        }
    }

    #[test]
    fn the_keyboard_position_is_visible_when_it_leaves_the_selection() {
        let mut view = FileListView::new();
        view.set_items(named(&["a.txt", "b.txt", "c.txt"]), false);
        view.set_focused(true);
        view.select_index(0, true);
        assert!(!(0..3).any(|i| view.shows_focus_outline(i)));
        assert!(view.on_key_down(VK_DOWN.0, true, false));
        assert_eq!(view.selected_paths().len(), 1);
        assert!(view.shows_focus_outline(1) && !view.shows_focus_outline(0));
        view.select_all();
        let focus = view.focused_index.expect("a focused row");
        assert!(view.shows_focus_outline(focus));
        view.set_focused(false);
        assert!(!view.shows_focus_outline(focus));
    }

    fn hidden_host_window() -> ff_ui_win32::guards::OwnedHwnd {
        // SAFETY: Creates a hidden window owned by this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                &HSTRING::from("STATIC"),
                None,
                Default::default(),
                0,
                0,
                800,
                400,
                None,
                None,
                None,
                None,
            )
            .expect("test window")
        };
        ff_ui_win32::guards::OwnedHwnd::from_raw(hwnd).expect("test window")
    }

    #[test]
    fn the_rename_box_follows_its_row_when_the_list_scrolls() {
        use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
        let bounds = RectF::new(0.0, 0.0, 800.0, 400.0);
        let host = hidden_host_window();
        let mut view = FileListView::new();
        view.set_items(make_items(200), false);
        view.display_mode = FileDisplayMode::Details;
        view.last_dpi_scale = 1.0;
        view.select_index(3, false);
        assert!(view.begin_inline_rename(host.as_raw(), bounds, 1.0, false));
        let top = |view: &FileListView| {
            let mut rc = windows::Win32::Foundation::RECT::default();
            // SAFETY: `rc` is valid storage and the edit box is live.
            unsafe { GetWindowRect(view.rename_edit_hwnd(), &raw mut rc).unwrap() };
            rc.top
        };
        let before = top(&view);
        assert!(view.on_mouse_wheel(-120, 10.0, 200.0, bounds));
        assert_eq!(top(&view), before - view.scroll_y.round() as i32);
        // Out of the list it covers nothing else, and it comes back.
        for _ in 0..10 {
            view.on_mouse_wheel(-120, 10.0, 200.0, bounds);
        }
        assert!(top(&view) < before - 5000);
        for _ in 0..11 {
            view.on_mouse_wheel(120, 10.0, 200.0, bounds);
        }
        assert_eq!(top(&view), before);
        view.cancel_inline_rename();
    }

    #[test]
    fn backspace_corrects_the_typed_name_before_it_goes_up() {
        let mut view = FileListView::new();
        let ups = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = std::sync::Arc::clone(&ups);
        view.callbacks = FileListCallbacks {
            on_navigate_up: Some(Box::new(move || {
                sink.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            })),
            ..Default::default()
        };
        view.set_items(make_items(3), false);
        assert!(view.on_char('i'));
        view.replace_items(make_items(3), ListReplaceMode::Navigation);
        assert!(!view.has_active_type_ahead(), "typed in the folder before");
        assert!(view.on_char('i'));
        assert!(view.on_key_down(VK_BACK.0, false, false));
        assert!(!view.has_active_type_ahead());
        assert_eq!(ups.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(view.on_key_down(VK_BACK.0, false, false));
        assert_eq!(ups.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn the_typed_text_disappears_when_typing_stops() {
        use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_REMOVE, PeekMessageW, WM_TIMER};
        let host = hidden_host_window();
        let mut view = FileListView::new();
        view.attach_parent_hwnd(host.as_raw());
        view.set_items(make_items(3), false);
        assert!(view.on_char('i'));
        assert!(view.has_active_type_ahead());
        let mut msg = MSG::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        // SAFETY: Takes timer messages of the live test window on its own thread.
        while !unsafe {
            PeekMessageW(
                &raw mut msg,
                Some(host.as_raw()),
                WM_TIMER,
                WM_TIMER,
                PM_REMOVE,
            )
        }
        .as_bool()
        {
            assert!(std::time::Instant::now() < deadline, "no timer came");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // SAFETY: `GetTickCount64` takes no pointers.
        let now = unsafe { GetTickCount64() };
        assert_eq!(msg.wParam.0, K_TIMER_TYPE_AHEAD);
        assert!(view.clear_expired_type_ahead(now));
        assert!(!view.has_active_type_ahead());
    }
}
