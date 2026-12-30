//! Windows 11 23H2/24H2 Fluent 2 Mica Alt Explorer Chrome (`ExplorerChrome.*`).
//!
//! Renders 5 zones:
//! - Zone A: Custom Tab Strip + Caption Buttons (`HTMAXBUTTON` Snap Layouts)
//! - Zone B: Navigation Buttons + Breadcrumb Address Bar + native `EDIT` + live Search `EDIT`
//! - Zone C: Command Bar (`+ New`, Cut/Copy/Paste/Rename/Share/Delete, Sort/View/Split/More, Details)
//! - Zone C2: Contextual Search Scope & Quick Filter Chip Strip
//! - Zone G: Status Bar (summary, transient notice, clickable live index badge, view toggles)

use crate::app_messages::K_WM_APP_CHROME_EDIT_ACTION;
use std::sync::Arc;

use ff_ui_core::explorer_types::{
    ExplorerSearchState, ExplorerShellRects, ExplorerStatusInfo, ExplorerTabInfo, ExplorerViewKind,
    FileDisplayMode, InspectorPaneMode,
};
use ff_ui_core::seams::address_bar_focus::address_edit_closed_focus_target;
use ff_ui_core::seams::uia_identity::uia_hash_str;
use ff_ui_core::ui_theme::{ColorF, RectF, UiMetrics, UiTheme};
use ff_ui_win32::d2d_renderer::{D2DRenderer, TextStyle};
use ff_ui_win32::guards::{OwnedHbrush, OwnedHfont, SubclassGuard};
use ff_ui_win32::native_chrome::{
    NativeExplorerTheme, apply_native_explorer_theme, hit_test, system_high_contrast,
};
use ff_ui_win32::ui_style::{
    draw_rounded_rect, fill_rounded_rect, to_colorref, to_d2d_color, to_d2d_rect,
};
use ff_ui_win32::uia_bridge::{
    UiaNodeDescriptor, UiaNodeKey, UiaNodeMutationKind, UiaSurfaceNamespace,
};
use ff_ui_win32::util::{
    from_wide_null, hwnd_to_window_id, to_wide, to_wide_null, window_id_to_hwnd,
};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    ID2D1Brush, ID2D1DeviceContext,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_METRICS,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, FF_DONTCARE,
    FW_NORMAL, HDC, InvalidateRect, OPAQUE, OUT_DEFAULT_PRECIS, PROOF_QUALITY, SetBkColor,
    SetBkMode, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{
    UIA_ButtonControlTypeId, UIA_EditControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId,
    UIA_ToolBarControlTypeId,
};
use windows::Win32::UI::Controls::EM_SETCUEBANNER;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, EN_CHANGE, EN_KILLFOCUS, EN_SETFOCUS, ES_AUTOHSCROLL, ES_LEFT,
    GetWindowTextLengthW, GetWindowTextW, HMENU, IsWindow, MoveWindow, PostMessageW, SW_HIDE,
    SW_SHOW, SendMessageW, SetWindowTextW, ShowWindow, WM_CHAR, WM_GETDLGCODE, WM_KEYDOWN,
    WM_SETFONT,
};
use windows_core::{Interface, PCWSTR};

use crate::shell::helpers::{
    K_GLYPH_FOLDER, K_GLYPH_GALLERY, K_GLYPH_HOME, K_GLYPH_STORAGE, K_GLYPH_THIS_PC, file_name_of,
    format_size, format_with_commas, normalize_folder_path, resolve_effective_theme,
};

const K_ADDRESS_EDIT_ID: usize = 4101;
const K_SEARCH_EDIT_ID: usize = 4102;
const K_ADDRESS_SUBCLASS_ID: usize = 1;
const K_SEARCH_SUBCLASS_ID: usize = 2;
const EM_SETSEL_MSG: u32 = 0x00B1;
const DLGC_WANTALLKEYS_VAL: isize = 0x0004;

const K_CAPTION_BUTTON_WIDTH: f32 = 46.0;
const K_TAB_STRIP_LEFT_PAD: f32 = 8.0;
const K_TAB_GAP: f32 = 2.0;
/// Narrowest tab with room for its title next to the icon.
const K_TAB_TITLE_MIN_WIDTH: f32 = 64.0;
const K_TAB_NEW_BUTTON_WIDTH: f32 = 32.0;
const K_TAB_NEW_BUTTON_HEIGHT: f32 = 28.0;
const K_TAB_DRAG_RESERVE: f32 = 44.0;
const K_TAB_DRAG_THRESHOLD_DIP: f32 = 5.0;
const K_NAV_BUTTON_SIZE: f32 = 32.0;
const K_NAV_BUTTON_GAP: f32 = 2.0;
const K_FIELD_HEIGHT: f32 = 32.0;
const K_CMD_BUTTON_HEIGHT: f32 = 32.0;
const K_CMD_ICON_BUTTON_WIDTH: f32 = 34.0;
const K_CHIP_HEIGHT: f32 = 24.0;
const K_CHIP_GAP: f32 = 6.0;

// Segoe Fluent Icons / Segoe MDL2 Assets glyphs
const K_GLYPH_MIN: &str = "\u{E921}";
const K_GLYPH_MAX: &str = "\u{E922}";
const K_GLYPH_RESTORE: &str = "\u{E923}";
const K_GLYPH_CLOSE: &str = "\u{E8BB}";
const K_GLYPH_PLUS: &str = "\u{E710}";
const K_GLYPH_BACK: &str = "\u{E72B}";
const K_GLYPH_FORWARD: &str = "\u{E72A}";
const K_GLYPH_UP: &str = "\u{E74A}";
const K_GLYPH_REFRESH: &str = "\u{E72C}";
const K_GLYPH_CHEVRON_RIGHT: &str = "\u{E76C}";
const K_GLYPH_SEARCH: &str = "\u{E721}";
const K_GLYPH_CUT: &str = "\u{E8C6}";
const K_GLYPH_COPY: &str = "\u{E8C8}";
const K_GLYPH_PASTE: &str = "\u{E77F}";
const K_GLYPH_RENAME: &str = "\u{E8AC}";
const K_GLYPH_SHARE: &str = "\u{E72D}";
const K_GLYPH_DELETE: &str = "\u{E74D}";
const K_GLYPH_SORT: &str = "\u{E8CB}";
const K_GLYPH_VIEW: &str = "\u{E8FD}";
const K_GLYPH_SPLIT_PANE: &str = "\u{E89F}";
const K_GLYPH_MORE: &str = "\u{E712}";
const K_GLYPH_DETAILS_PANE: &str = "\u{E8A1}";
const K_GLYPH_VIEW_DETAILS: &str = "\u{EA37}";
const K_GLYPH_VIEW_LARGE_ICONS: &str = "\u{F0E2}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeCommandId {
    Cut,
    Copy,
    Paste,
    Rename,
    Share,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchChipCategory {
    Type,
    Size,
    Date,
}

/// Screen-space point emitted with menu callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScreenPoint {
    pub x: i32,
    pub y: i32,
}

/// Event callbacks emitted by [`ExplorerChrome`] back to [`WindowShell`].
#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct ExplorerChromeCallbacks {
    pub on_back: Option<Box<dyn Fn()>>,
    pub on_forward: Option<Box<dyn Fn()>>,
    pub on_up: Option<Box<dyn Fn()>>,
    pub on_refresh: Option<Box<dyn Fn()>>,
    pub on_navigate_path: Option<Box<dyn Fn(&str)>>,
    pub on_show_breadcrumb_menu: Option<Box<dyn Fn(&str, ScreenPoint)>>,
    pub on_select_tab: Option<Box<dyn Fn(usize)>>,
    pub on_close_tab: Option<Box<dyn Fn(usize)>>,
    pub on_new_tab: Option<Box<dyn Fn()>>,
    pub on_reorder_tab: Option<Box<dyn Fn(usize, usize)>>,
    pub on_tab_context_menu: Option<Box<dyn Fn(usize, ScreenPoint)>>,
    pub on_command: Option<Box<dyn Fn(ChromeCommandId)>>,
    pub on_show_new_menu: Option<Box<dyn Fn(ScreenPoint)>>,
    pub on_show_sort_menu: Option<Box<dyn Fn(ScreenPoint)>>,
    pub on_show_view_menu: Option<Box<dyn Fn(ScreenPoint)>>,
    pub on_show_more_menu: Option<Box<dyn Fn(ScreenPoint)>>,
    pub on_toggle_inspector: Option<Box<dyn Fn()>>,
    pub on_toggle_split_pane: Option<Box<dyn Fn()>>,
    pub on_search_text_changed: Option<Box<dyn Fn(&str)>>,
    pub on_search_submit: Option<Box<dyn Fn()>>,
    pub on_search_focus_results: Option<Box<dyn Fn()>>,
    pub on_search_clear: Option<Box<dyn Fn()>>,
    pub on_toggle_search_scope: Option<Box<dyn Fn(bool)>>,
    pub on_toggle_search_chip: Option<Box<dyn Fn(SearchChipCategory, &str)>>,
    pub on_set_display_mode: Option<Box<dyn Fn(FileDisplayMode)>>,
    pub on_index_badge_click: Option<Box<dyn Fn()>>,
    pub on_minimize: Option<Box<dyn Fn()>>,
    pub on_maximize_restore: Option<Box<dyn Fn()>>,
    pub on_close: Option<Box<dyn Fn()>>,
    pub on_request_repaint: Option<Box<dyn Fn()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HitKind {
    #[default]
    None,
    Tab,
    TabClose,
    NewTab,
    CaptionMinimize,
    CaptionMaximize,
    CaptionClose,
    NavBack,
    NavForward,
    NavUp,
    NavRefresh,
    BreadcrumbSegment,
    BreadcrumbChevron,
    AddressBarEmpty,
    SearchBoxArea,
    SearchClear,
    SearchIcon,
    CmdNew,
    CmdCut,
    CmdCopy,
    CmdPaste,
    CmdRename,
    CmdShare,
    CmdDelete,
    CmdSort,
    CmdView,
    CmdSplitPane,
    CmdMore,
    CmdDetails,
    SearchScopeFolder,
    SearchScopeEverywhere,
    SearchFilterChip,
    SearchStripClear,
    StatusIndexBadge,
    StatusViewDetails,
    StatusViewLargeIcons,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct HitTarget {
    kind: HitKind,
    index: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct TabLayoutItem {
    rect: RectF,
    close_rect: RectF,
    show_close: bool,
}

#[derive(Debug, Clone, Default)]
struct BreadcrumbSegment {
    label: String,
    target_path: String,
    text_width_dip: f32,
    segment_rect: RectF,
    chevron_rect: RectF,
    has_chevron: bool,
    visible: bool,
}

#[derive(Debug, Clone)]
struct FilterChipSpec {
    label: &'static str,
    value: &'static str,
    category: SearchChipCategory,
    text_width_dip: f32,
    rect: RectF,
    visible: bool,
}

#[derive(Clone, Copy)]
enum EditAction {
    CommitAddress,
    CancelAddress,
    SearchSubmit,
    SearchEscape,
    SearchFocusResults,
}

#[derive(Clone)]
struct EditSubclassState {
    is_address: bool,
    owner: isize,
    action_tx: std::sync::mpsc::Sender<EditAction>,
}

/// Custom-rendered 5-zone Explorer chrome hosting two themed native `EDIT` controls.
pub struct ExplorerChrome {
    owner: isize,
    address_edit: isize,
    search_edit: isize,
    _address_subclass: Option<SubclassGuard<EditSubclassState>>,
    _search_subclass: Option<SubclassGuard<EditSubclassState>>,
    edit_action_rx: Option<std::sync::mpsc::Receiver<EditAction>>,
    edit_action_tx: Option<std::sync::mpsc::Sender<EditAction>>,
    edit_font: Option<OwnedHfont>,
    edit_font_height_px: i32,
    edit_font_dpi_scale: f32,

    edit_active_brush: Option<OwnedHbrush>,
    edit_rest_brush: Option<OwnedHbrush>,
    edit_active_bg_color: u32,
    edit_rest_bg_color: u32,
    edit_text_color: u32,
    edit_active_d2d: ColorF,
    edit_rest_d2d: ColorF,

    callbacks: ExplorerChromeCallbacks,
    last_rects: ExplorerShellRects,
    dpi_scale: f32,
    dark: bool,
    address_editing: bool,
    search_focused: bool,
    has_search_text: bool,
    suppress_search_notify: bool,
    maximize_hovered: bool,
    maximize_pressed: bool,

    can_back: bool,
    can_forward: bool,
    can_up: bool,
    has_selection: bool,
    can_paste: bool,
    search_strip_visible: bool,
    last_current_path: String,
    search_placeholder: String,

    static_metrics_measured: bool,
    label_new_width: f32,
    label_sort_width: f32,
    label_view_width: f32,
    label_details_width: f32,
    label_scope_folder_width: f32,
    label_scope_everywhere_width: f32,
    label_clear_width: f32,
    cached_stats_text: String,
    cached_stats_width: f32,
    cached_index_badge_text: String,
    cached_index_badge_width: f32,

    tab_layouts: Vec<TabLayoutItem>,
    new_tab_rect: RectF,
    caption_min_rect: RectF,
    caption_max_rect: RectF,
    caption_close_rect: RectF,
    tab_strip_left_dip: f32,
    tab_strip_top_dip: f32,
    tab_strip_right_dip: f32,

    nav_back_rect: RectF,
    nav_forward_rect: RectF,
    nav_up_rect: RectF,
    nav_refresh_rect: RectF,
    address_bar_rect: RectF,
    search_box_rect: RectF,
    search_clear_rect: RectF,
    search_icon_rect: RectF,

    cached_breadcrumb_view_kind: ExplorerViewKind,
    cached_breadcrumb_path: String,
    breadcrumbs_built: bool,
    breadcrumbs: Vec<BreadcrumbSegment>,

    cmd_new_rect: RectF,
    cmd_cut_rect: RectF,
    cmd_copy_rect: RectF,
    cmd_paste_rect: RectF,
    cmd_rename_rect: RectF,
    cmd_share_rect: RectF,
    cmd_delete_rect: RectF,
    cmd_sort_rect: RectF,
    cmd_view_rect: RectF,
    cmd_split_rect: RectF,
    cmd_more_rect: RectF,
    cmd_details_rect: RectF,
    cmd_compact_labels: bool,
    cmd_div1_x: f32,
    cmd_div2_x: f32,

    scope_container_rect: RectF,
    scope_folder_rect: RectF,
    scope_everywhere_rect: RectF,
    search_strip_clear_rect: RectF,
    search_strip_stats_rect: RectF,
    search_strip_div_x: f32,
    filter_chips: Vec<FilterChipSpec>,

    status_index_badge_rect: RectF,
    status_view_details_rect: RectF,
    status_view_icons_rect: RectF,
    status_div_x: f32,

    hovered: HitTarget,
    pressed: HitTarget,
    tab_drag_candidate: bool,
    dragging_tab: bool,
    drag_tab_index: usize,
    drag_target_index: usize,
    drag_start_x_dip: f32,
    drag_current_x_dip: f32,
}

impl Default for ExplorerChrome {
    fn default() -> Self {
        Self::new()
    }
}

/// Text at the left of the status bar.
fn status_summary(status: &ExplorerStatusInfo) -> String {
    if !status.transient_notice.is_empty() {
        return status.transient_notice.clone();
    }
    let Some(count) = status.item_count else {
        return String::new();
    };
    let plural = |n: usize| if n == 1 { "item" } else { "items" };
    let mut text = format!("{} {}", format_with_commas(count as u64), plural(count));
    if status.selected_count > 0 {
        text.push_str(&format!(
            "   |   {} {} selected",
            format_with_commas(status.selected_count as u64),
            plural(status.selected_count)
        ));
        if status.selected_bytes_known {
            text.push_str(&format!(" ({})", format_size(status.selected_bytes)));
        }
    }
    text
}

impl ExplorerChrome {
    #[must_use]
    pub fn new() -> Self {
        Self {
            owner: 0,
            address_edit: 0,
            search_edit: 0,
            _address_subclass: None,
            _search_subclass: None,
            edit_action_rx: None,
            edit_action_tx: None,
            edit_font: None,
            edit_font_height_px: 18,
            edit_font_dpi_scale: 0.0,
            edit_active_brush: None,
            edit_rest_brush: None,
            edit_active_bg_color: 0,
            edit_rest_bg_color: 0,
            edit_text_color: 0,
            edit_active_d2d: ColorF::default(),
            edit_rest_d2d: ColorF::default(),
            callbacks: ExplorerChromeCallbacks::default(),
            last_rects: ExplorerShellRects::default(),
            dpi_scale: 1.0,
            dark: true,
            address_editing: false,
            search_focused: false,
            has_search_text: false,
            suppress_search_notify: false,
            maximize_hovered: false,
            maximize_pressed: false,
            can_back: false,
            can_forward: false,
            can_up: false,
            has_selection: false,
            can_paste: false,
            search_strip_visible: false,
            last_current_path: String::new(),
            search_placeholder: "Search".to_owned(),
            static_metrics_measured: false,
            label_new_width: 28.0,
            label_sort_width: 28.0,
            label_view_width: 30.0,
            label_details_width: 42.0,
            label_scope_folder_width: 64.0,
            label_scope_everywhere_width: 66.0,
            label_clear_width: 30.0,
            cached_stats_text: String::new(),
            cached_stats_width: 0.0,
            cached_index_badge_text: String::new(),
            cached_index_badge_width: 60.0,
            tab_layouts: Vec::new(),
            new_tab_rect: RectF::default(),
            caption_min_rect: RectF::default(),
            caption_max_rect: RectF::default(),
            caption_close_rect: RectF::default(),
            tab_strip_left_dip: K_TAB_STRIP_LEFT_PAD,
            tab_strip_top_dip: 8.0,
            tab_strip_right_dip: 8.0,
            nav_back_rect: RectF::default(),
            nav_forward_rect: RectF::default(),
            nav_up_rect: RectF::default(),
            nav_refresh_rect: RectF::default(),
            address_bar_rect: RectF::default(),
            search_box_rect: RectF::default(),
            search_clear_rect: RectF::default(),
            search_icon_rect: RectF::default(),
            cached_breadcrumb_view_kind: ExplorerViewKind::Home,
            cached_breadcrumb_path: String::new(),
            breadcrumbs_built: false,
            breadcrumbs: Vec::new(),
            cmd_new_rect: RectF::default(),
            cmd_cut_rect: RectF::default(),
            cmd_copy_rect: RectF::default(),
            cmd_paste_rect: RectF::default(),
            cmd_rename_rect: RectF::default(),
            cmd_share_rect: RectF::default(),
            cmd_delete_rect: RectF::default(),
            cmd_sort_rect: RectF::default(),
            cmd_view_rect: RectF::default(),
            cmd_split_rect: RectF::default(),
            cmd_more_rect: RectF::default(),
            cmd_details_rect: RectF::default(),
            cmd_compact_labels: false,
            cmd_div1_x: 0.0,
            cmd_div2_x: 0.0,
            scope_container_rect: RectF::default(),
            scope_folder_rect: RectF::default(),
            scope_everywhere_rect: RectF::default(),
            search_strip_clear_rect: RectF::default(),
            search_strip_stats_rect: RectF::default(),
            search_strip_div_x: 0.0,
            filter_chips: vec![
                FilterChipSpec {
                    label: "Folders",
                    value: "folders",
                    category: SearchChipCategory::Type,
                    text_width_dip: 44.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "Images",
                    value: "images",
                    category: SearchChipCategory::Type,
                    text_width_dip: 42.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "Videos",
                    value: "videos",
                    category: SearchChipCategory::Type,
                    text_width_dip: 38.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "Documents",
                    value: "docs",
                    category: SearchChipCategory::Type,
                    text_width_dip: 64.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "Code",
                    value: "code",
                    category: SearchChipCategory::Type,
                    text_width_dip: 32.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "Archives",
                    value: "archives",
                    category: SearchChipCategory::Type,
                    text_width_dip: 54.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "> 10 MB",
                    value: ">10mb",
                    category: SearchChipCategory::Size,
                    text_width_dip: 48.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "> 100 MB",
                    value: ">100mb",
                    category: SearchChipCategory::Size,
                    text_width_dip: 54.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "Today",
                    value: "today",
                    category: SearchChipCategory::Date,
                    text_width_dip: 36.0,
                    rect: RectF::default(),
                    visible: false,
                },
                FilterChipSpec {
                    label: "This week",
                    value: "thisweek",
                    category: SearchChipCategory::Date,
                    text_width_dip: 56.0,
                    rect: RectF::default(),
                    visible: false,
                },
            ],
            status_index_badge_rect: RectF::default(),
            status_view_details_rect: RectF::default(),
            status_view_icons_rect: RectF::default(),
            status_div_x: 0.0,
            hovered: HitTarget::default(),
            pressed: HitTarget::default(),
            tab_drag_candidate: false,
            dragging_tab: false,
            drag_tab_index: 0,
            drag_target_index: 0,
            drag_start_x_dip: 0.0,
            drag_current_x_dip: 0.0,
        }
    }

    pub fn set_callbacks(&mut self, callbacks: ExplorerChromeCallbacks) {
        self.callbacks = callbacks;
    }

    pub fn initialize(&mut self, owner: HWND) {
        self.owner = owner.0 as isize;
        let (tx, rx) = std::sync::mpsc::channel();
        self.edit_action_tx = Some(tx.clone());
        self.edit_action_rx = Some(rx);

        // SAFETY: Obtaining current module instance handle for child control creation.
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let edit_class = to_wide_null("EDIT");
        let empty = to_wide_null("");
        let style = windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
            windows::Win32::UI::WindowsAndMessaging::WS_CHILD.0
                | windows::Win32::UI::WindowsAndMessaging::WS_TABSTOP.0
                | (ES_LEFT as u32)
                | (ES_AUTOHSCROLL as u32),
        );

        // SAFETY: Creating hidden `address_edit` child `EDIT` control owned by `owner`.
        let addr_hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(edit_class.as_ptr()),
                PCWSTR(empty.as_ptr()),
                style,
                0,
                0,
                100,
                24,
                Some(owner),
                Some(HMENU(K_ADDRESS_EDIT_ID as *mut core::ffi::c_void)),
                Some(HINSTANCE(hinst.0)),
                None,
            )
            .unwrap_or_default()
        };
        if !addr_hwnd.0.is_null() {
            self.address_edit = addr_hwnd.0 as isize;
            self._address_subclass = SubclassGuard::attach(
                addr_hwnd,
                K_ADDRESS_SUBCLASS_ID,
                EditSubclassState {
                    is_address: true,
                    owner: self.owner,
                    action_tx: tx.clone(),
                },
                Self::edit_subclass_proc,
            );
        }

        let search_style = windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
            style.0 | windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE.0,
        );
        // SAFETY: Creating visible `search_edit` child `EDIT` control owned by `owner`.
        let search_hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(edit_class.as_ptr()),
                PCWSTR(empty.as_ptr()),
                search_style,
                0,
                0,
                160,
                24,
                Some(owner),
                Some(HMENU(K_SEARCH_EDIT_ID as *mut core::ffi::c_void)),
                Some(HINSTANCE(hinst.0)),
                None,
            )
            .unwrap_or_default()
        };
        if !search_hwnd.0.is_null() {
            self.search_edit = search_hwnd.0 as isize;
            let cue = to_wide_null("Search");
            // SAFETY: Setting cue banner placeholder text on `search_hwnd`.
            unsafe {
                let _ = SendMessageW(
                    search_hwnd,
                    EM_SETCUEBANNER,
                    Some(WPARAM(1)),
                    Some(LPARAM(cue.as_ptr() as isize)),
                );
            }
            self._search_subclass = SubclassGuard::attach(
                search_hwnd,
                K_SEARCH_SUBCLASS_ID,
                EditSubclassState {
                    is_address: false,
                    owner: self.owner,
                    action_tx: tx,
                },
                Self::edit_subclass_proc,
            );
        }

        self.apply_theme(self.dark);
        self.recreate_edit_font();
    }

    pub fn shutdown(&mut self) {
        self._address_subclass = None;
        self._search_subclass = None;
        for raw in [self.address_edit, self.search_edit] {
            if raw != 0 {
                let h = HWND(raw as *mut core::ffi::c_void);
                // SAFETY: Validating and destroying owned child `EDIT` windows.
                unsafe {
                    if IsWindow(Some(h)).as_bool() {
                        let _ = DestroyWindow(h);
                    }
                }
            }
        }
        self.address_edit = 0;
        self.search_edit = 0;
        self.edit_font = None;
        self.edit_active_brush = None;
        self.edit_rest_brush = None;
    }

    /// Processes any queued keyboard/focus actions posted by the native `EDIT` subclass procs.
    pub fn process_pending_edit_actions(&mut self) {
        let mut actions = Vec::new();
        if let Some(ref rx) = self.edit_action_rx {
            while let Ok(a) = rx.try_recv() {
                actions.push(a);
            }
        }
        for action in actions {
            match action {
                EditAction::CommitAddress => self.commit_address_edit(),
                EditAction::CancelAddress => self.cancel_address_edit(true),
                EditAction::SearchSubmit => {
                    if let Some(ref cb) = self.callbacks.on_search_submit {
                        cb();
                    }
                }
                EditAction::SearchEscape => {
                    self.set_search_text("", false);
                    let owner = HWND(self.owner as *mut core::ffi::c_void);
                    // SAFETY: Returning focus to main window when Escape clears search.
                    unsafe {
                        if IsWindow(Some(owner)).as_bool() {
                            let _ = SetFocus(Some(owner));
                        }
                    }
                    if let Some(ref cb) = self.callbacks.on_search_clear {
                        cb();
                    }
                }
                EditAction::SearchFocusResults => {
                    if let Some(ref cb) = self.callbacks.on_search_focus_results {
                        cb();
                    }
                }
            }
        }
    }

    pub fn handle_ctl_color_edit(&self, hdc: HDC, control: HWND) -> Option<isize> {
        let raw = control.0 as isize;
        if raw == 0 || (raw != self.address_edit && raw != self.search_edit) {
            return None;
        }
        let active = raw == self.address_edit || self.search_focused;
        let bg = if active {
            self.edit_active_bg_color
        } else {
            self.edit_rest_bg_color
        };
        let brush = if active {
            self.edit_active_brush.as_ref()
        } else {
            self.edit_rest_brush.as_ref()
        }?;
        // SAFETY: Setting text and background colors on `hdc` for native `EDIT` control painting.
        unsafe {
            let _ = SetTextColor(hdc, COLORREF(self.edit_text_color));
            let _ = SetBkColor(hdc, COLORREF(bg));
            let _ = SetBkMode(hdc, OPAQUE);
        }
        Some(brush.as_raw().0 as isize)
    }

    pub fn handle_command(&mut self, wparam: WPARAM, lparam: LPARAM) -> bool {
        let ctrl_raw = lparam.0;
        let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
        if ctrl_raw != 0 && ctrl_raw == self.address_edit {
            if code == EN_KILLFOCUS && self.address_editing {
                self.cancel_address_edit(false);
            }
            return true;
        }
        if ctrl_raw != 0 && ctrl_raw == self.search_edit {
            if code == EN_SETFOCUS {
                self.search_focused = true;
                self.request_repaint();
            } else if code == EN_KILLFOCUS {
                self.search_focused = false;
                self.request_repaint();
            } else if code == EN_CHANGE && !self.suppress_search_notify {
                let text = self.search_text();
                self.has_search_text = !text.is_empty();
                if let Some(ref cb) = self.callbacks.on_search_text_changed {
                    cb(&text);
                }
                self.request_repaint();
            }
            return true;
        }
        false
    }

    pub fn focus_address_bar(&mut self, current_path: &str) {
        if self.address_edit == 0 {
            return;
        }
        self.address_editing = true;
        let h = HWND(self.address_edit as *mut core::ffi::c_void);
        let text = if current_path.is_empty() {
            "This PC".to_owned()
        } else {
            current_path.to_owned()
        };
        let wide = to_wide_null(&text);
        self.position_native_edits();
        // SAFETY: Populating, showing, focusing, and selecting all in `address_edit`.
        unsafe {
            let _ = SetWindowTextW(h, PCWSTR(wide.as_ptr()));
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetFocus(Some(h));
            let _ = SendMessageW(h, EM_SETSEL_MSG, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
        self.request_repaint();
    }

    fn commit_address_edit(&mut self) {
        if !self.address_editing || self.address_edit == 0 {
            return;
        }
        let h = HWND(self.address_edit as *mut core::ffi::c_void);
        let text = read_edit_text(h).trim().to_owned();
        self.cancel_address_edit(true);
        if let Some(ref cb) = self.callbacks.on_navigate_path {
            cb(&text);
        }
    }

    pub fn cancel_address_edit(&mut self, restore_owner_focus: bool) {
        if !self.address_editing {
            return;
        }
        self.address_editing = false;
        if self.address_edit != 0 {
            let h = HWND(self.address_edit as *mut core::ffi::c_void);
            // SAFETY: Hiding `address_edit` when returning to breadcrumb mode.
            unsafe {
                let _ = ShowWindow(h, SW_HIDE);
            }
        }
        if restore_owner_focus && self.owner != 0 {
            let probe = ff_ui_win32::util::Win32WindowProbe;
            let owner_id = ff_ui_core::seams::window_probe::WindowId(self.owner as usize);
            let target = address_edit_closed_focus_target(&probe, owner_id, owner_id);
            let target_hwnd = window_id_to_hwnd(target);
            if !target_hwnd.0.is_null() {
                // SAFETY: `target_hwnd` is the shell owner HWND returned by `address_edit_closed_focus_target`.
                unsafe {
                    if IsWindow(Some(target_hwnd)).as_bool() {
                        let _ = SetFocus(Some(target_hwnd));
                    }
                }
            }
        }
        self.request_repaint();
    }

    pub fn focus_search_box(&mut self, select_all: bool) {
        if self.search_edit == 0 {
            return;
        }
        let h = HWND(self.search_edit as *mut core::ffi::c_void);
        // SAFETY: Focusing `search_edit` and optionally selecting all text.
        unsafe {
            let _ = SetFocus(Some(h));
            if select_all {
                let _ = SendMessageW(h, EM_SETSEL_MSG, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
        }
        self.search_focused = true;
        self.request_repaint();
    }

    pub fn set_search_text(&mut self, text: &str, notify: bool) {
        self.has_search_text = !text.is_empty();
        if self.search_edit == 0 {
            return;
        }
        let h = HWND(self.search_edit as *mut core::ffi::c_void);
        let current = read_edit_text(h);
        if current == text {
            return;
        }
        self.suppress_search_notify = !notify;
        let wide = to_wide_null(text);
        // SAFETY: Updating `search_edit` window text.
        unsafe {
            let _ = SetWindowTextW(h, PCWSTR(wide.as_ptr()));
        }
        self.suppress_search_notify = false;
        self.request_repaint();
    }

    #[must_use]
    pub fn search_text(&self) -> String {
        if self.search_edit == 0 {
            return String::new();
        }
        read_edit_text(HWND(self.search_edit as *mut core::ffi::c_void))
    }

    #[must_use]
    pub const fn is_editing_address(&self) -> bool {
        self.address_editing
    }

    /// Whether a click lands on the edge around the address being edited. It must not take the
    /// focus, which would discard the typed text.
    #[must_use]
    pub fn is_edge_of_address_edit(&self, x_dip: f32, y_dip: f32) -> bool {
        self.address_editing && self.hit_test(x_dip, y_dip).kind == HitKind::AddressBarEmpty
    }

    #[must_use]
    pub const fn is_search_focused(&self) -> bool {
        self.search_focused
    }

    #[must_use]
    pub fn address_edit_hwnd(&self) -> HWND {
        HWND(self.address_edit as *mut core::ffi::c_void)
    }

    #[must_use]
    pub fn search_edit_hwnd(&self) -> HWND {
        HWND(self.search_edit as *mut core::ffi::c_void)
    }

    pub fn apply_theme(&mut self, dark: bool) {
        self.dark = dark;
        let high_contrast = system_high_contrast();
        let theme = resolve_effective_theme(&ff_ui_core::ui_theme::get_ui_theme(dark));
        let bg_active = if high_contrast {
            theme.background
        } else {
            composite_over(theme.input_active_bg, theme.mica_plate_opaque)
        };
        let bg_rest = if high_contrast {
            theme.background
        } else {
            composite_over(theme.control_fill, theme.mica_plate_opaque)
        };
        self.edit_active_d2d = bg_active;
        self.edit_rest_d2d = bg_rest;
        // Over dark Mica Alt (DwmExtendFrameIntoClientArea), GDI EDIT background pixels have
        // alpha=0 and blend additively over the backdrop; use a darker matching GDI brush so the
        // child EDIT control blends seamlessly into the rounded D2D search pill.
        let gdi_rest = if high_contrast || !dark {
            bg_rest
        } else {
            ColorF::from_rgb(0x0E0E0E)
        };
        let gdi_active = if high_contrast || !dark {
            bg_active
        } else {
            ColorF::from_rgb(0x080808)
        };
        self.edit_active_bg_color = to_colorref(gdi_active).0;
        self.edit_rest_bg_color = to_colorref(gdi_rest).0;
        self.edit_text_color = to_colorref(theme.text).0;

        // SAFETY: Creating cached GDI `HBRUSH`es for `WM_CTLCOLOREDIT`.
        unsafe {
            self.edit_active_brush =
                OwnedHbrush::from_raw(CreateSolidBrush(COLORREF(self.edit_active_bg_color)));
            self.edit_rest_brush =
                OwnedHbrush::from_raw(CreateSolidBrush(COLORREF(self.edit_rest_bg_color)));
        }

        for raw in [self.address_edit, self.search_edit] {
            if raw != 0 {
                let h = HWND(raw as *mut core::ffi::c_void);
                apply_native_explorer_theme(h, dark && !high_contrast, NativeExplorerTheme::Combo);
                // SAFETY: Scheduling immediate repaint of themed child `EDIT` control.
                unsafe {
                    let _ = InvalidateRect(Some(h), None, true);
                }
            }
        }
    }

    const fn caption_rects_from_tab_bar(tab_bar: RectF) -> (RectF, RectF, RectF) {
        let right = tab_bar.right;
        let top = tab_bar.top;
        let bottom = tab_bar.bottom;
        let close_r = RectF::new(right - K_CAPTION_BUTTON_WIDTH, top, right, bottom);
        let max_r = RectF::new(
            close_r.left - K_CAPTION_BUTTON_WIDTH,
            top,
            close_r.left,
            bottom,
        );
        let min_r = RectF::new(max_r.left - K_CAPTION_BUTTON_WIDTH, top, max_r.left, bottom);
        (close_r, max_r, min_r)
    }

    pub fn update_layout(&mut self, rects: &ExplorerShellRects, dpi_scale: f32) {
        self.last_rects = *rects;
        self.dpi_scale = if dpi_scale > 0.0 { dpi_scale } else { 1.0 };
        if (self.edit_font_dpi_scale - self.dpi_scale).abs() > 0.01 {
            self.recreate_edit_font();
        }
        let (close_r, max_r, min_r) = Self::caption_rects_from_tab_bar(rects.tab_bar);
        self.caption_close_rect = close_r;
        self.caption_max_rect = max_r;
        self.caption_min_rect = min_r;
        self.update_nav_bar_geometry(rects.nav_bar);
        self.update_command_bar_geometry(rects.command_bar);
        self.layout_breadcrumbs();
        self.position_native_edits();
    }

    /// Non-client hit test for the custom Mica Alt titlebar + Windows 11 Snap Layouts.
    #[must_use]
    pub fn hit_test_non_client(
        &self,
        x_dip: f32,
        y_dip: f32,
        rects: &ExplorerShellRects,
        maximized: bool,
    ) -> u32 {
        if !rects.tab_bar.contains(x_dip, y_dip) {
            return hit_test::HTCLIENT;
        }
        let (close_r, max_r, min_r) = Self::caption_rects_from_tab_bar(rects.tab_bar);
        if max_r.contains(x_dip, y_dip) {
            return hit_test::HTMAXBUTTON;
        }
        if min_r.contains(x_dip, y_dip) || close_r.contains(x_dip, y_dip) {
            return hit_test::HTCLIENT;
        }
        let tab_top = if maximized { 2.0 } else { 8.0 };
        if y_dip >= tab_top {
            for tab in &self.tab_layouts {
                if tab.rect.contains(x_dip, y_dip) {
                    return hit_test::HTCLIENT;
                }
            }
            if self.new_tab_rect.contains(x_dip, y_dip) {
                return hit_test::HTCLIENT;
            }
        }
        hit_test::HTCAPTION
    }

    pub fn set_maximize_hovered(&mut self, hovered: bool) {
        self.maximize_hovered = hovered;
    }

    pub fn set_maximize_pressed(&mut self, pressed: bool) {
        self.maximize_pressed = pressed;
    }

    #[must_use]
    pub const fn maximize_hovered(&self) -> bool {
        self.maximize_hovered
    }

    #[must_use]
    pub const fn maximize_pressed(&self) -> bool {
        self.maximize_pressed
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) fn up_button_for_test(&mut self) -> (f32, f32) {
        self.update_nav_bar_geometry(RectF::new(0.0, 40.0, 1000.0, 84.0));
        self.can_up = true;
        let rect = self.nav_up_rect;
        (
            (rect.left + rect.right) * 0.5,
            (rect.top + rect.bottom) * 0.5,
        )
    }

    #[must_use]
    pub const fn is_tab_pressed(&self) -> bool {
        self.tab_drag_candidate
    }

    #[must_use]
    pub const fn is_dragging_tab(&self) -> bool {
        self.dragging_tab
    }

    /// Renders all 5 chrome zones (`TabBar`, `NavBar`, `CommandBar`, `SearchStrip`, `StatusBar`).
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        theme: &UiTheme,
        rects: &ExplorerShellRects,
        tabs: &[ExplorerTabInfo],
        current_path: &str,
        view_kind: ExplorerViewKind,
        search: &ExplorerSearchState,
        status: &ExplorerStatusInfo,
        can_back: bool,
        can_forward: bool,
        can_up: bool,
        has_selection: bool,
        can_paste: bool,
        split_pane_active: bool,
        inspector_mode: InspectorPaneMode,
        display_mode: FileDisplayMode,
        window_maximized: bool,
        window_active: bool,
    ) {
        self.last_rects = *rects;
        self.can_back = can_back;
        self.can_forward = can_forward;
        self.can_up = can_up;
        self.has_selection = has_selection;
        self.can_paste = can_paste;
        self.search_strip_visible = view_kind == ExplorerViewKind::Search;

        if self.last_current_path != current_path {
            self.last_current_path = current_path.to_owned();
            self.update_search_placeholder(view_kind, current_path);
        }

        self.ensure_static_text_metrics(renderer);
        self.update_tab_bar_geometry(rects.tab_bar, tabs, window_maximized);
        self.update_nav_bar_geometry(rects.nav_bar);
        self.update_command_bar_geometry(rects.command_bar);

        if !self.breadcrumbs_built
            || self.cached_breadcrumb_view_kind != view_kind
            || self.cached_breadcrumb_path != current_path
        {
            self.rebuild_breadcrumbs(renderer, view_kind, current_path);
            self.layout_breadcrumbs();
        }

        self.render_tab_bar(
            renderer,
            ctx,
            theme,
            rects.tab_bar,
            tabs,
            window_maximized,
            window_active,
        );
        self.render_nav_bar(
            renderer,
            ctx,
            theme,
            rects.nav_bar,
            can_back,
            can_forward,
            can_up,
        );
        self.render_command_bar(
            renderer,
            ctx,
            theme,
            rects.command_bar,
            has_selection,
            can_paste,
            split_pane_active,
            inspector_mode,
        );
        if self.search_strip_visible && rects.search_strip.height() > 1.0 {
            self.render_search_strip(renderer, ctx, theme, rects.search_strip, search);
        }
        self.render_status_bar(renderer, ctx, theme, rects.status_bar, status, display_mode);
        self.position_native_edits();
    }

    pub fn on_mouse_move(&mut self, x_dip: f32, y_dip: f32) -> bool {
        if self.tab_drag_candidate {
            if !self.dragging_tab
                && (x_dip - self.drag_start_x_dip).abs() >= K_TAB_DRAG_THRESHOLD_DIP
            {
                self.dragging_tab = true;
            }
            if self.dragging_tab {
                self.drag_current_x_dip = x_dip;
                self.drag_target_index = self.compute_tab_drop_index(x_dip);
                return true;
            }
        }
        let next = self.hit_test(x_dip, y_dip);
        if next != self.hovered {
            self.hovered = next;
            return true;
        }
        false
    }

    pub fn on_mouse_leave(&mut self) -> bool {
        let dirty = self.hovered.kind != HitKind::None || self.pressed.kind != HitKind::None;
        self.hovered = HitTarget::default();
        self.pressed = HitTarget::default();
        self.tab_drag_candidate = false;
        self.dragging_tab = false;
        dirty
    }

    pub fn on_lbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool {
        let hit = self.hit_test(x_dip, y_dip);
        if hit.kind == HitKind::None {
            return false;
        }
        if hit.kind == HitKind::Tab {
            self.tab_drag_candidate = true;
            self.dragging_tab = false;
            self.drag_tab_index = hit.index;
            self.drag_target_index = hit.index;
            self.drag_start_x_dip = x_dip;
            self.drag_current_x_dip = x_dip;
        }
        if hit.kind == HitKind::AddressBarEmpty {
            let path = self.last_current_path.clone();
            self.focus_address_bar(&path);
            return true;
        }
        if hit.kind == HitKind::SearchBoxArea || hit.kind == HitKind::SearchIcon {
            self.focus_search_box(false);
            return true;
        }
        self.pressed = hit;
        true
    }

    pub fn on_lbutton_up(&mut self, x_dip: f32, y_dip: f32) -> bool {
        let was_dragging = self.dragging_tab;
        let from_idx = self.drag_tab_index;
        let to_idx = self.drag_target_index;
        self.tab_drag_candidate = false;
        self.dragging_tab = false;

        let was_pressed = self.pressed;
        self.pressed = HitTarget::default();
        let hit = self.hit_test(x_dip, y_dip);
        self.hovered = hit;

        if was_dragging {
            if from_idx != to_idx
                && let Some(ref cb) = self.callbacks.on_reorder_tab
            {
                cb(from_idx, to_idx);
            }
            return true;
        }
        if was_pressed.kind == HitKind::None || was_pressed != hit || !self.is_target_enabled(hit) {
            return was_pressed.kind != HitKind::None;
        }

        self.activate(hit);
        true
    }

    /// Performs the action of an enabled control, whether it was clicked or invoked.
    fn activate(&mut self, hit: HitTarget) {
        match hit.kind {
            HitKind::Tab => {
                if let Some(ref cb) = self.callbacks.on_select_tab {
                    cb(hit.index);
                }
            }
            HitKind::TabClose => {
                if let Some(ref cb) = self.callbacks.on_close_tab {
                    cb(hit.index);
                }
            }
            HitKind::NewTab => {
                if let Some(ref cb) = self.callbacks.on_new_tab {
                    cb();
                }
            }
            HitKind::CaptionMinimize => {
                if let Some(ref cb) = self.callbacks.on_minimize {
                    cb();
                }
            }
            HitKind::CaptionMaximize => {
                if let Some(ref cb) = self.callbacks.on_maximize_restore {
                    cb();
                }
            }
            HitKind::CaptionClose => {
                if let Some(ref cb) = self.callbacks.on_close {
                    cb();
                }
            }
            HitKind::NavBack => {
                if let Some(ref cb) = self.callbacks.on_back {
                    cb();
                }
            }
            HitKind::NavForward => {
                if let Some(ref cb) = self.callbacks.on_forward {
                    cb();
                }
            }
            HitKind::NavUp => {
                if let Some(ref cb) = self.callbacks.on_up {
                    cb();
                }
            }
            HitKind::NavRefresh => {
                if let Some(ref cb) = self.callbacks.on_refresh {
                    cb();
                }
            }
            HitKind::BreadcrumbSegment => {
                // "Search Results" is no place to go to.
                if let Some(seg) = self.breadcrumbs.get(hit.index)
                    && self.cached_breadcrumb_view_kind != ExplorerViewKind::Search
                    && let Some(ref cb) = self.callbacks.on_navigate_path
                {
                    cb(&seg.target_path);
                }
            }
            HitKind::BreadcrumbChevron => {
                if let Some(seg) = self.breadcrumbs.get(hit.index)
                    && let Some(ref cb) = self.callbacks.on_show_breadcrumb_menu
                {
                    let menu_pt =
                        self.dip_to_screen_point(seg.chevron_rect.left, seg.chevron_rect.bottom);
                    cb(&seg.target_path, menu_pt);
                }
            }
            HitKind::SearchClear => {
                self.set_search_text("", false);
                if let Some(ref cb) = self.callbacks.on_search_clear {
                    cb();
                }
            }
            HitKind::CmdNew => {
                if let Some(ref cb) = self.callbacks.on_show_new_menu {
                    cb(self.dip_to_screen_point(self.cmd_new_rect.left, self.cmd_new_rect.bottom));
                }
            }
            HitKind::CmdCut => {
                if let Some(ref cb) = self.callbacks.on_command {
                    cb(ChromeCommandId::Cut);
                }
            }
            HitKind::CmdCopy => {
                if let Some(ref cb) = self.callbacks.on_command {
                    cb(ChromeCommandId::Copy);
                }
            }
            HitKind::CmdPaste => {
                if let Some(ref cb) = self.callbacks.on_command {
                    cb(ChromeCommandId::Paste);
                }
            }
            HitKind::CmdRename => {
                if let Some(ref cb) = self.callbacks.on_command {
                    cb(ChromeCommandId::Rename);
                }
            }
            HitKind::CmdShare => {
                if let Some(ref cb) = self.callbacks.on_command {
                    cb(ChromeCommandId::Share);
                }
            }
            HitKind::CmdDelete => {
                if let Some(ref cb) = self.callbacks.on_command {
                    cb(ChromeCommandId::Delete);
                }
            }
            HitKind::CmdSort => {
                if let Some(ref cb) = self.callbacks.on_show_sort_menu {
                    cb(self.sort_menu_point());
                }
            }
            HitKind::CmdView => {
                if let Some(ref cb) = self.callbacks.on_show_view_menu {
                    cb(self
                        .dip_to_screen_point(self.cmd_view_rect.left, self.cmd_view_rect.bottom));
                }
            }
            HitKind::CmdSplitPane => {
                if let Some(ref cb) = self.callbacks.on_toggle_split_pane {
                    cb();
                }
            }
            HitKind::CmdMore => {
                if let Some(ref cb) = self.callbacks.on_show_more_menu {
                    cb(self
                        .dip_to_screen_point(self.cmd_more_rect.left, self.cmd_more_rect.bottom));
                }
            }
            HitKind::CmdDetails => {
                if let Some(ref cb) = self.callbacks.on_toggle_inspector {
                    cb();
                }
            }
            HitKind::SearchScopeFolder => {
                if let Some(ref cb) = self.callbacks.on_toggle_search_scope {
                    cb(false);
                }
            }
            HitKind::SearchScopeEverywhere => {
                if let Some(ref cb) = self.callbacks.on_toggle_search_scope {
                    cb(true);
                }
            }
            HitKind::SearchFilterChip => {
                if let Some(chip) = self.filter_chips.get(hit.index)
                    && let Some(ref cb) = self.callbacks.on_toggle_search_chip
                {
                    cb(chip.category, chip.value);
                }
            }
            HitKind::SearchStripClear => {
                self.set_search_text("", false);
                if let Some(ref cb) = self.callbacks.on_search_clear {
                    cb();
                }
            }
            HitKind::StatusIndexBadge => {
                if let Some(ref cb) = self.callbacks.on_index_badge_click {
                    cb();
                }
            }
            HitKind::StatusViewDetails => {
                if let Some(ref cb) = self.callbacks.on_set_display_mode {
                    cb(FileDisplayMode::Details);
                }
            }
            HitKind::StatusViewLargeIcons => {
                if let Some(ref cb) = self.callbacks.on_set_display_mode {
                    cb(FileDisplayMode::LargeIcons);
                }
            }
            _ => {}
        }
    }

    /// Every button exposed to assistive tools: identifier, spoken name and control.
    fn uia_buttons(&self) -> Vec<(String, String, HitTarget, RectF)> {
        let fixed = [
            (
                "Chrome.NewTab",
                "New Tab",
                HitKind::NewTab,
                self.new_tab_rect,
            ),
            ("Chrome.Back", "Back", HitKind::NavBack, self.nav_back_rect),
            (
                "Chrome.Forward",
                "Forward",
                HitKind::NavForward,
                self.nav_forward_rect,
            ),
            ("Chrome.Up", "Up", HitKind::NavUp, self.nav_up_rect),
            (
                "Chrome.Refresh",
                "Refresh",
                HitKind::NavRefresh,
                self.nav_refresh_rect,
            ),
            ("Chrome.Cmd.New", "New", HitKind::CmdNew, self.cmd_new_rect),
            ("Chrome.Cmd.Cut", "Cut", HitKind::CmdCut, self.cmd_cut_rect),
            (
                "Chrome.Cmd.Copy",
                "Copy",
                HitKind::CmdCopy,
                self.cmd_copy_rect,
            ),
            (
                "Chrome.Cmd.Paste",
                "Paste",
                HitKind::CmdPaste,
                self.cmd_paste_rect,
            ),
            (
                "Chrome.Cmd.Rename",
                "Rename",
                HitKind::CmdRename,
                self.cmd_rename_rect,
            ),
            (
                "Chrome.Cmd.Share",
                "Share",
                HitKind::CmdShare,
                self.cmd_share_rect,
            ),
            (
                "Chrome.Cmd.Delete",
                "Delete",
                HitKind::CmdDelete,
                self.cmd_delete_rect,
            ),
            (
                "Chrome.Cmd.Sort",
                "Sort",
                HitKind::CmdSort,
                self.cmd_sort_rect,
            ),
            (
                "Chrome.Cmd.View",
                "View",
                HitKind::CmdView,
                self.cmd_view_rect,
            ),
            (
                "Chrome.Cmd.SplitPane",
                "Dual pane",
                HitKind::CmdSplitPane,
                self.cmd_split_rect,
            ),
            (
                "Chrome.Cmd.More",
                "More options",
                HitKind::CmdMore,
                self.cmd_more_rect,
            ),
            (
                "Chrome.Cmd.Details",
                "Details",
                HitKind::CmdDetails,
                self.cmd_details_rect,
            ),
            (
                "Chrome.Status.DetailsView",
                "Details view",
                HitKind::StatusViewDetails,
                self.status_view_details_rect,
            ),
            (
                "Chrome.Status.LargeIconsView",
                "Large icons view",
                HitKind::StatusViewLargeIcons,
                self.status_view_icons_rect,
            ),
        ];
        let target = |kind, index| HitTarget { kind, index };
        let mut out: Vec<_> = fixed
            .into_iter()
            .map(|(id, name, kind, rect)| (id.to_owned(), name.to_owned(), target(kind, 0), rect))
            .collect();
        for (idx, layout) in self.tab_layouts.iter().enumerate() {
            if layout.show_close {
                out.push((
                    format!("Chrome.Tab.{idx}.Close"),
                    "Close Tab".to_owned(),
                    target(HitKind::TabClose, idx),
                    layout.close_rect,
                ));
            }
        }
        out
    }

    /// Bit per exposed button that is currently enabled.
    pub(crate) fn uia_enabled_buttons(&self) -> u64 {
        self.uia_buttons()
            .iter()
            .take(64)
            .enumerate()
            .filter(|(_, (_, _, target, _))| self.is_target_enabled(*target))
            .fold(0, |bits, (i, _)| bits | (1 << i))
    }

    pub fn on_mbutton_up(&mut self, x_dip: f32, y_dip: f32) -> bool {
        let hit = self.hit_test(x_dip, y_dip);
        if hit.kind == HitKind::Tab || hit.kind == HitKind::TabClose {
            if let Some(ref cb) = self.callbacks.on_close_tab {
                cb(hit.index);
            }
            return true;
        }
        false
    }

    pub fn on_rbutton_up(&mut self, x_dip: f32, y_dip: f32) -> bool {
        let hit = self.hit_test(x_dip, y_dip);
        if (hit.kind == HitKind::Tab || hit.kind == HitKind::TabClose)
            && let Some(ref cb) = self.callbacks.on_tab_context_menu
        {
            cb(hit.index, self.dip_to_screen_point(x_dip, y_dip));
            return true;
        }
        false
    }

    /// Exports UIA descriptors for Chrome tabs, navigation buttons, command bar, and status badge.
    pub fn collect_uia_nodes(
        &self,
        root_key: UiaNodeKey,
        tabs: &[ExplorerTabInfo],
        status: &ExplorerStatusInfo,
        out_nodes: &mut Vec<UiaNodeDescriptor>,
    ) -> UiaNodeKey {
        let scope = uia_hash_str("chrome:toolbar");
        let chrome_key = UiaNodeKey::new(UiaSurfaceNamespace::Chrome, scope, 0);
        let mut children = Vec::new();

        for (idx, (layout, tab)) in self.tab_layouts.iter().zip(tabs.iter()).enumerate() {
            let key = UiaNodeKey::new(
                UiaSurfaceNamespace::Chrome,
                scope,
                uia_hash_str(&format!("tab:{}:{}", idx, tab.id)),
            );
            children.push(key);
            out_nodes.push(UiaNodeDescriptor {
                key,
                control_type: UIA_TabItemControlTypeId.0,
                name: tab.title.clone(),
                automation_id: format!("Chrome.Tab.{idx}"),
                bounds_dip: layout.rect,
                supports_selection_item: true,
                is_selected: tab.active,
                supports_invoke: true,
                parent: Some(chrome_key),
                ..Default::default()
            });
        }

        let mut push_btn = |id: &str, name: &str, rect: RectF, enabled: bool, ctrl_type: i32| {
            if rect.width() <= 0.0 || rect.height() <= 0.0 {
                return;
            }
            let key = UiaNodeKey::new(UiaSurfaceNamespace::Chrome, scope, uia_hash_str(id));
            children.push(key);
            out_nodes.push(UiaNodeDescriptor {
                key,
                control_type: ctrl_type,
                name: name.to_owned(),
                automation_id: id.to_owned(),
                bounds_dip: rect,
                is_enabled: enabled,
                supports_invoke: ctrl_type == UIA_ButtonControlTypeId.0,
                parent: Some(chrome_key),
                ..Default::default()
            });
        };

        for (id, name, target, rect) in self.uia_buttons() {
            push_btn(
                &id,
                &name,
                rect,
                self.is_target_enabled(target),
                UIA_ButtonControlTypeId.0,
            );
        }
        push_btn(
            "Chrome.AddressBar",
            "Address Bar",
            self.address_bar_rect,
            true,
            UIA_EditControlTypeId.0,
        );
        push_btn(
            "Chrome.SearchBox",
            "Search",
            self.search_box_rect,
            true,
            UIA_EditControlTypeId.0,
        );
        if !status.index_badge_text.is_empty() {
            push_btn(
                "Chrome.Status.IndexBadge",
                &status.index_badge_text,
                self.status_index_badge_rect,
                true,
                UIA_ButtonControlTypeId.0,
            );
        }

        let _ = UIA_TabControlTypeId;
        out_nodes.push(UiaNodeDescriptor {
            key: chrome_key,
            control_type: UIA_ToolBarControlTypeId.0,
            name: "Explorer Chrome".to_owned(),
            automation_id: "Chrome.Root".to_owned(),
            bounds_dip: RectF::new(
                self.last_rects.tab_bar.left,
                self.last_rects.tab_bar.top,
                self.last_rects.command_bar.right,
                self.last_rects.command_bar.bottom,
            ),
            parent: Some(root_key),
            children,
            ..Default::default()
        });
        chrome_key
    }

    /// Dispatches a COM UIA mutation targeting a Chrome tab or toolbar control.
    pub fn handle_uia_action(
        &mut self,
        item_hash: u64,
        tabs: &[ExplorerTabInfo],
        kind: UiaNodeMutationKind,
    ) -> bool {
        if !matches!(
            kind,
            UiaNodeMutationKind::Invoke
                | UiaNodeMutationKind::Select
                | UiaNodeMutationKind::SetFocus
        ) {
            return false;
        }
        // Focusing a button or tab must not activate it. Only the edit boxes take focus.
        if kind == UiaNodeMutationKind::SetFocus
            && item_hash != uia_hash_str("Chrome.AddressBar")
            && item_hash != uia_hash_str("Chrome.SearchBox")
        {
            return false;
        }
        for (idx, tab) in tabs.iter().enumerate() {
            if uia_hash_str(&format!("tab:{idx}:{}", tab.id)) == item_hash {
                if let Some(ref cb) = self.callbacks.on_select_tab {
                    cb(idx);
                }
                return true;
            }
        }
        if let Some((_, _, target, _)) = self
            .uia_buttons()
            .into_iter()
            .find(|(id, ..)| uia_hash_str(id) == item_hash)
        {
            if self.is_target_enabled(target) {
                self.activate(target);
            }
            return true;
        }
        if item_hash == uia_hash_str("Chrome.AddressBar") {
            let p = self.last_current_path.clone();
            self.focus_address_bar(&p);
            return true;
        }
        if item_hash == uia_hash_str("Chrome.SearchBox") {
            self.focus_search_box(true);
            return true;
        }
        if item_hash == uia_hash_str("Chrome.Status.IndexBadge") {
            if let Some(ref cb) = self.callbacks.on_index_badge_click {
                cb();
            }
            return true;
        }
        false
    }

    // =========================================================================
    // Private Layout, Subclassing & Rendering Helpers
    // =========================================================================

    fn edit_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        state: &mut EditSubclassState,
    ) -> Option<LRESULT> {
        if msg == WM_GETDLGCODE {
            return Some(LRESULT(DLGC_WANTALLKEYS_VAL));
        }
        let send_wake = |state: &EditSubclassState, act: EditAction| {
            let _ = state.action_tx.send(act);
            if state.owner != 0 {
                // SAFETY: Waking `WindowShell` message loop immediately so queued edit action runs.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(state.owner as *mut core::ffi::c_void)),
                        K_WM_APP_CHROME_EDIT_ACTION,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        };
        if msg == WM_KEYDOWN {
            let vk = wparam.0 as u16;
            if vk == b'A' as u16 {
                // Ctrl+A select all inside address or search box
                // AltGr reports Ctrl and Alt, and types a letter on some keyboards.
                // SAFETY: `GetKeyState` queries sync modifier key state.
                let ctrl = unsafe {
                    use windows::Win32::UI::Input::KeyboardAndMouse::{
                        GetKeyState, VK_CONTROL, VK_MENU,
                    };
                    GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_MENU.0 as i32) >= 0
                };
                if ctrl {
                    // SAFETY: Selecting all text in `hwnd`.
                    unsafe {
                        let _ =
                            SendMessageW(hwnd, EM_SETSEL_MSG, Some(WPARAM(0)), Some(LPARAM(-1)));
                    }
                    return Some(LRESULT(0));
                }
            }
            if state.is_address {
                if vk == VK_RETURN.0 {
                    send_wake(state, EditAction::CommitAddress);
                    return Some(LRESULT(0));
                }
                if vk == VK_ESCAPE.0 || vk == VK_TAB.0 {
                    send_wake(state, EditAction::CancelAddress);
                    return Some(LRESULT(0));
                }
            } else {
                if vk == VK_RETURN.0 {
                    send_wake(state, EditAction::SearchSubmit);
                    return Some(LRESULT(0));
                }
                if vk == VK_ESCAPE.0 {
                    send_wake(state, EditAction::SearchEscape);
                    return Some(LRESULT(0));
                }
                if vk == VK_DOWN.0 || vk == VK_UP.0 {
                    send_wake(state, EditAction::SearchFocusResults);
                    return Some(LRESULT(0));
                }
            }
        }
        if msg == WM_CHAR
            && (wparam.0 == usize::from(VK_RETURN.0) || wparam.0 == usize::from(VK_ESCAPE.0))
        {
            return Some(LRESULT(0));
        }
        let _ = lparam;
        None
    }

    fn request_repaint(&self) {
        if let Some(ref cb) = self.callbacks.on_request_repaint {
            cb();
        }
    }

    fn recreate_edit_font(&mut self) {
        let scale = if self.dpi_scale > 0.0 {
            self.dpi_scale
        } else {
            1.0
        };
        let px_height = -((13.5 * scale + 0.5).round() as i32).max(11);
        self.edit_font_height_px = px_height.abs();
        self.edit_font_dpi_scale = scale;

        let family = to_wide_null("Segoe UI Variable Text");
        // SAFETY: Creating a GDI `HFONT` for native child `EDIT` controls.
        let hfont = unsafe {
            CreateFontW(
                px_height,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
                PROOF_QUALITY,
                DEFAULT_PITCH.0 as u32 | FF_DONTCARE.0 as u32,
                PCWSTR(family.as_ptr()),
            )
        };
        let owned = OwnedHfont::from_raw(hfont);
        if let Some(ref font) = owned {
            for raw in [self.address_edit, self.search_edit] {
                if raw != 0 {
                    let h = HWND(raw as *mut core::ffi::c_void);
                    // SAFETY: Assigning `font` via `WM_SETFONT` with redraw enabled.
                    unsafe {
                        let _ = SendMessageW(
                            h,
                            WM_SETFONT,
                            Some(WPARAM(font.as_raw().0 as usize)),
                            Some(LPARAM(1)),
                        );
                    }
                }
            }
        }
        self.edit_font = owned;
    }

    fn position_native_edits(&self) {
        let scale = if self.dpi_scale > 0.0 {
            self.dpi_scale
        } else {
            1.0
        };
        let text_h_px = ((self.edit_font_height_px as f32) + 4.0 * scale).round() as i32;

        if self.address_edit != 0 {
            let h = HWND(self.address_edit as *mut core::ffi::c_void);
            if self.address_editing && self.address_bar_rect.width() > 20.0 {
                let x = ((self.address_bar_rect.left + 10.0) * scale).round() as i32;
                let w = ((self.address_bar_rect.width() - 20.0).max(16.0) * scale).round() as i32;
                let bar_y = (self.address_bar_rect.top * scale).round() as i32;
                let bar_h = (self.address_bar_rect.height() * scale).round() as i32;
                let y = bar_y + ((bar_h - text_h_px) / 2).max(1);
                // SAFETY: Positioning `address_edit` inside `address_bar_rect`.
                unsafe {
                    let _ = MoveWindow(h, x, y, w, text_h_px.min(bar_h.max(1)), true);
                    let _ = ShowWindow(h, SW_SHOW);
                }
            } else {
                // SAFETY: Hiding `address_edit` in breadcrumb mode.
                unsafe {
                    let _ = ShowWindow(h, SW_HIDE);
                }
            }
        }

        if self.search_edit != 0 {
            let h = HWND(self.search_edit as *mut core::ffi::c_void);
            let right_pad = if self.has_search_text { 52.0 } else { 30.0 };
            if self.search_box_rect.width() > 48.0 {
                let x = ((self.search_box_rect.left + 10.0) * scale).round() as i32;
                let w = ((self.search_box_rect.width() - 10.0 - right_pad).max(20.0) * scale)
                    .round() as i32;
                let bar_y = (self.search_box_rect.top * scale).round() as i32;
                let bar_h = (self.search_box_rect.height() * scale).round() as i32;
                let y = bar_y + ((bar_h - text_h_px) / 2).max(1);
                // SAFETY: Positioning `search_edit` inside `search_box_rect`.
                unsafe {
                    let _ = MoveWindow(h, x, y, w, text_h_px.min(bar_h.max(1)), true);
                    let _ = ShowWindow(h, SW_SHOW);
                }
            } else {
                // SAFETY: Hiding `search_edit` when window is too narrow.
                unsafe {
                    let _ = ShowWindow(h, SW_HIDE);
                }
            }
        }
    }

    fn update_tab_bar_geometry(
        &mut self,
        tab_bar_rect: RectF,
        tabs: &[ExplorerTabInfo],
        maximized: bool,
    ) {
        let top = tab_bar_rect.top;
        let bottom = tab_bar_rect.bottom;
        let (close_r, max_r, min_r) = Self::caption_rects_from_tab_bar(tab_bar_rect);
        self.caption_close_rect = close_r;
        self.caption_max_rect = max_r;
        self.caption_min_rect = min_r;

        let tab_top = top + if maximized { 2.0 } else { 8.0 };
        let avail_for_tabs = (self.caption_min_rect.left
            - (tab_bar_rect.left + K_TAB_STRIP_LEFT_PAD)
            - K_TAB_NEW_BUTTON_WIDTH
            - 8.0
            - K_TAB_DRAG_RESERVE)
            .max(80.0);
        let tab_count = tabs.len().max(1);
        // Tabs get as narrow as it takes, or the last ones would lie under the caption buttons.
        let tab_w = (avail_for_tabs / tab_count as f32 - K_TAB_GAP).clamp(2.0, 224.0);

        self.tab_layouts.clear();
        let mut cursor_x = tab_bar_rect.left + K_TAB_STRIP_LEFT_PAD;
        for _ in 0..tabs.len() {
            let rect = RectF::new(cursor_x, tab_top, cursor_x + tab_w, bottom);
            let close_rect = RectF::new(
                rect.right - 28.0,
                tab_top + (rect.height() - 20.0) * 0.5,
                rect.right - 6.0,
                tab_top + (rect.height() + 20.0) * 0.5,
            );
            self.tab_layouts.push(TabLayoutItem {
                rect,
                close_rect,
                show_close: tab_w >= 120.0,
            });
            cursor_x += tab_w + K_TAB_GAP;
        }

        let new_y = tab_top + (bottom - tab_top - K_TAB_NEW_BUTTON_HEIGHT) * 0.5;
        self.new_tab_rect = RectF::new(
            cursor_x + 4.0,
            new_y,
            cursor_x + 4.0 + K_TAB_NEW_BUTTON_WIDTH,
            new_y + K_TAB_NEW_BUTTON_HEIGHT,
        );
        self.tab_strip_left_dip = K_TAB_STRIP_LEFT_PAD;
        self.tab_strip_top_dip = tab_top;
        self.tab_strip_right_dip = cursor_x;
    }

    fn update_nav_bar_geometry(&mut self, nav_rect: RectF) {
        let cy = (nav_rect.top + nav_rect.bottom) * 0.5;
        let btn_top = cy - K_NAV_BUTTON_SIZE * 0.5;
        let btn_bottom = btn_top + K_NAV_BUTTON_SIZE;
        let mut x = nav_rect.left + 8.0;

        self.nav_back_rect = RectF::new(x, btn_top, x + K_NAV_BUTTON_SIZE, btn_bottom);
        x += K_NAV_BUTTON_SIZE + K_NAV_BUTTON_GAP;
        self.nav_forward_rect = RectF::new(x, btn_top, x + K_NAV_BUTTON_SIZE, btn_bottom);
        x += K_NAV_BUTTON_SIZE + K_NAV_BUTTON_GAP;
        self.nav_up_rect = RectF::new(x, btn_top, x + K_NAV_BUTTON_SIZE, btn_bottom);
        x += K_NAV_BUTTON_SIZE + K_NAV_BUTTON_GAP;
        self.nav_refresh_rect = RectF::new(x, btn_top, x + K_NAV_BUTTON_SIZE, btn_bottom);
        x += K_NAV_BUTTON_SIZE + 8.0;

        let field_top = cy - K_FIELD_HEIGHT * 0.5;
        let field_bottom = field_top + K_FIELD_HEIGHT;
        let right_edge = nav_rect.right - 12.0;
        let remaining = (right_edge - x).max(120.0);
        let search_w = (remaining * 0.28).clamp(200.0, 290.0);

        self.search_box_rect =
            RectF::new(right_edge - search_w, field_top, right_edge, field_bottom);
        self.address_bar_rect = RectF::new(
            x,
            field_top,
            (self.search_box_rect.left - 8.0).max(x + 60.0),
            field_bottom,
        );
        self.search_icon_rect = RectF::new(
            self.search_box_rect.right - 28.0,
            field_top,
            self.search_box_rect.right - 4.0,
            field_bottom,
        );
        self.search_clear_rect = RectF::new(
            self.search_icon_rect.left - 22.0,
            field_top + 4.0,
            self.search_icon_rect.left,
            field_bottom - 4.0,
        );
    }

    fn update_command_bar_geometry(&mut self, cmd_rect: RectF) {
        let cy = (cmd_rect.top + cmd_rect.bottom) * 0.5;
        let top = cy - K_CMD_BUTTON_HEIGHT * 0.5;
        let bottom = top + K_CMD_BUTTON_HEIGHT;
        let w = cmd_rect.width();
        self.cmd_compact_labels = w < 760.0;

        let mut x = cmd_rect.left + 10.0;
        let new_w = if self.cmd_compact_labels {
            48.0
        } else {
            34.0 + self.label_new_width + 18.0
        };
        self.cmd_new_rect = RectF::new(x, top, x + new_w, bottom);
        x += new_w + 6.0;
        self.cmd_div1_x = x;
        x += 8.0;

        for slot in [
            &mut self.cmd_cut_rect,
            &mut self.cmd_copy_rect,
            &mut self.cmd_paste_rect,
            &mut self.cmd_rename_rect,
            &mut self.cmd_share_rect,
            &mut self.cmd_delete_rect,
        ] {
            *slot = RectF::new(x, top, x + K_CMD_ICON_BUTTON_WIDTH, bottom);
            x += K_CMD_ICON_BUTTON_WIDTH + 2.0;
        }
        x += 4.0;
        self.cmd_div2_x = x;
        x += 8.0;

        let sort_w = if self.cmd_compact_labels {
            44.0
        } else {
            30.0 + self.label_sort_width + 18.0
        };
        self.cmd_sort_rect = RectF::new(x, top, x + sort_w, bottom);
        x += sort_w + 4.0;

        let view_w = if self.cmd_compact_labels {
            44.0
        } else {
            30.0 + self.label_view_width + 18.0
        };
        self.cmd_view_rect = RectF::new(x, top, x + view_w, bottom);
        x += view_w + 4.0;

        self.cmd_split_rect = RectF::new(x, top, x + K_CMD_ICON_BUTTON_WIDTH, bottom);
        x += K_CMD_ICON_BUTTON_WIDTH + 2.0;

        self.cmd_more_rect = RectF::new(x, top, x + K_CMD_ICON_BUTTON_WIDTH, bottom);

        let details_w = if self.cmd_compact_labels {
            36.0
        } else {
            30.0 + self.label_details_width + 14.0
        };
        let details_right = (cmd_rect.right - 12.0).max(self.cmd_more_rect.right + details_w + 8.0);
        self.cmd_details_rect = RectF::new(details_right - details_w, top, details_right, bottom);
    }

    fn update_search_strip_geometry(
        &mut self,
        strip_rect: RectF,
        active: bool,
        stats_width_dip: f32,
    ) {
        if !active {
            for chip in &mut self.filter_chips {
                chip.visible = false;
            }
            return;
        }
        let cy = (strip_rect.top + strip_rect.bottom) * 0.5;
        let top = cy - K_CHIP_HEIGHT * 0.5;
        let bottom = top + K_CHIP_HEIGHT;
        let mut x = strip_rect.left + 12.0;

        let folder_w = self.label_scope_folder_width + 20.0;
        let every_w = self.label_scope_everywhere_width + 20.0;
        self.scope_container_rect = RectF::new(x, top, x + folder_w + every_w + 4.0, bottom);
        self.scope_folder_rect = RectF::new(x + 2.0, top + 2.0, x + 2.0 + folder_w, bottom - 2.0);
        self.scope_everywhere_rect = RectF::new(
            self.scope_folder_rect.right,
            top + 2.0,
            self.scope_container_rect.right - 2.0,
            bottom - 2.0,
        );
        x = self.scope_container_rect.right + 8.0;
        self.search_strip_div_x = x;
        x += 8.0;

        let clear_w = self.label_clear_width + 20.0;
        let clear_right = strip_rect.right - 12.0;
        self.search_strip_clear_rect = RectF::new(clear_right - clear_w, top, clear_right, bottom);
        let stats_w = stats_width_dip.clamp(60.0, 220.0);
        self.search_strip_stats_rect = RectF::new(
            self.search_strip_clear_rect.left - stats_w - 8.0,
            top,
            self.search_strip_clear_rect.left - 8.0,
            bottom,
        );

        let max_chip_x = self.search_strip_stats_rect.left - 8.0;
        for chip in &mut self.filter_chips {
            let chip_w = chip.text_width_dip + 18.0;
            if x + chip_w <= max_chip_x {
                chip.rect = RectF::new(x, top, x + chip_w, bottom);
                chip.visible = true;
                x += chip_w + K_CHIP_GAP;
            } else {
                chip.visible = false;
            }
        }
    }

    fn update_status_bar_geometry(&mut self, status_rect: RectF, index_badge_width_dip: f32) {
        let cy = (status_rect.top + status_rect.bottom) * 0.5;
        let top = cy - 11.0;
        let bottom = cy + 11.0;
        let right = status_rect.right - 10.0;

        self.status_view_icons_rect = RectF::new(right - 26.0, top, right, bottom);
        self.status_view_details_rect = RectF::new(
            self.status_view_icons_rect.left - 28.0,
            top,
            self.status_view_icons_rect.left - 2.0,
            bottom,
        );
        self.status_div_x = self.status_view_details_rect.left - 6.0;
        let badge_w = (index_badge_width_dip + 30.0).clamp(84.0, 180.0);
        self.status_index_badge_rect = RectF::new(
            self.status_div_x - 6.0 - badge_w,
            top,
            self.status_div_x - 6.0,
            bottom,
        );
    }

    fn ensure_static_text_metrics(&mut self, renderer: &mut D2DRenderer) {
        if self.static_metrics_measured {
            return;
        }
        let Some(dw) = renderer.dwrite_factory().cloned() else {
            return;
        };
        let Some(body_fmt) = renderer.get_text_format(TextStyle::Body).cloned() else {
            return;
        };
        let Some(cap_fmt) = renderer.get_text_format(TextStyle::Caption).cloned() else {
            return;
        };

        self.label_new_width = measure_text_width(&dw, &body_fmt, "New");
        self.label_sort_width = measure_text_width(&dw, &body_fmt, "Sort");
        self.label_view_width = measure_text_width(&dw, &body_fmt, "View");
        self.label_details_width = measure_text_width(&dw, &body_fmt, "Details");
        self.label_scope_folder_width = measure_text_width(&dw, &cap_fmt, "This folder");
        self.label_scope_everywhere_width = measure_text_width(&dw, &cap_fmt, "Everywhere");
        self.label_clear_width = measure_text_width(&dw, &cap_fmt, "Clear");

        for chip in &mut self.filter_chips {
            chip.text_width_dip = measure_text_width(&dw, &cap_fmt, chip.label);
        }
        self.static_metrics_measured = true;
    }

    fn rebuild_breadcrumbs(
        &mut self,
        renderer: &mut D2DRenderer,
        view_kind: ExplorerViewKind,
        current_path: &str,
    ) {
        self.cached_breadcrumb_view_kind = view_kind;
        self.cached_breadcrumb_path = current_path.to_owned();
        self.breadcrumbs_built = true;
        self.breadcrumbs.clear();

        let dw = renderer.dwrite_factory().cloned();
        let body_fmt = renderer.get_text_format(TextStyle::Body).cloned();
        let measure = |label: &str| -> f32 {
            match (dw.as_ref(), body_fmt.as_ref()) {
                (Some(d), Some(f)) => measure_text_width(d, f, label),
                _ => (label.len() as f32) * 7.5,
            }
        };

        match view_kind {
            ExplorerViewKind::Home => {
                self.breadcrumbs.push(BreadcrumbSegment {
                    label: "Home".to_owned(),
                    target_path: String::new(),
                    text_width_dip: measure("Home"),
                    has_chevron: false,
                    ..Default::default()
                });
            }
            ExplorerViewKind::Gallery => {
                self.breadcrumbs.push(BreadcrumbSegment {
                    label: "Gallery".to_owned(),
                    target_path: "Gallery".to_owned(),
                    text_width_dip: measure("Gallery"),
                    has_chevron: false,
                    ..Default::default()
                });
            }
            ExplorerViewKind::ThisPc => {
                self.breadcrumbs.push(BreadcrumbSegment {
                    label: "This PC".to_owned(),
                    target_path: "This PC".to_owned(),
                    text_width_dip: measure("This PC"),
                    has_chevron: true,
                    ..Default::default()
                });
            }
            ExplorerViewKind::Search => {
                self.breadcrumbs.push(BreadcrumbSegment {
                    label: "Search Results".to_owned(),
                    target_path: String::new(),
                    text_width_dip: measure("Search Results"),
                    has_chevron: false,
                    ..Default::default()
                });
            }
            ExplorerViewKind::DiskMap | ExplorerViewKind::StorageAnalysis => {
                let root_label = if view_kind == ExplorerViewKind::DiskMap {
                    "Disk Map"
                } else {
                    "Storage Analysis"
                };
                self.breadcrumbs.push(BreadcrumbSegment {
                    label: root_label.to_owned(),
                    target_path: current_path.to_owned(),
                    text_width_dip: measure(root_label),
                    has_chevron: false,
                    ..Default::default()
                });
                if !current_path.is_empty() {
                    self.breadcrumbs.push(BreadcrumbSegment {
                        label: current_path.to_owned(),
                        target_path: current_path.to_owned(),
                        text_width_dip: measure(current_path),
                        has_chevron: false,
                        ..Default::default()
                    });
                }
            }
            ExplorerViewKind::Folder => {
                self.breadcrumbs.push(BreadcrumbSegment {
                    label: "This PC".to_owned(),
                    target_path: "This PC".to_owned(),
                    text_width_dip: measure("This PC"),
                    has_chevron: true,
                    ..Default::default()
                });
                let norm = normalize_folder_path(current_path);
                let b = norm.as_bytes();
                if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
                    let drive = &norm[..3];
                    let drive_label = format_drive_label(b[0] as char);
                    self.breadcrumbs.push(BreadcrumbSegment {
                        label: drive_label.clone(),
                        target_path: drive.to_owned(),
                        text_width_dip: measure(&drive_label),
                        has_chevron: true,
                        ..Default::default()
                    });
                    let mut acc = drive.to_owned();
                    for part in norm[3..].split('\\').filter(|s| !s.is_empty()) {
                        if !acc.ends_with('\\') {
                            acc.push('\\');
                        }
                        acc.push_str(part);
                        self.breadcrumbs.push(BreadcrumbSegment {
                            label: part.to_owned(),
                            target_path: acc.clone(),
                            text_width_dip: measure(part),
                            has_chevron: true,
                            ..Default::default()
                        });
                    }
                } else if !norm.is_empty() {
                    self.breadcrumbs.push(BreadcrumbSegment {
                        label: norm.clone(),
                        target_path: norm,
                        text_width_dip: measure(current_path),
                        has_chevron: true,
                        ..Default::default()
                    });
                }
            }
        }
    }

    fn layout_breadcrumbs(&mut self) {
        let bar = self.address_bar_rect;
        if bar.width() <= 40.0 {
            for seg in &mut self.breadcrumbs {
                seg.visible = false;
            }
            return;
        }
        let mut avail = bar.width() - 36.0;
        let top = bar.top + 3.0;
        let bottom = bar.bottom - 3.0;

        // Determine how many trailing segments fit within `avail`.
        let mut first_visible = self.breadcrumbs.len();
        for i in (0..self.breadcrumbs.len()).rev() {
            let need = (self.breadcrumbs[i].text_width_dip + 14.0).clamp(28.0, 220.0)
                + if self.breadcrumbs[i].has_chevron {
                    18.0
                } else {
                    4.0
                };
            if avail >= need || first_visible == self.breadcrumbs.len() {
                avail -= need;
                first_visible = i;
            } else {
                break;
            }
        }

        let mut x = bar.left + 28.0;
        for (i, seg) in self.breadcrumbs.iter_mut().enumerate() {
            if i < first_visible {
                seg.visible = false;
                continue;
            }
            let max_w = (bar.right - 12.0 - x).max(24.0);
            let seg_w = (seg.text_width_dip + 14.0).max(28.0).min(max_w.min(220.0));
            seg.segment_rect = RectF::new(x, top, x + seg_w, bottom);
            x += seg_w;
            if seg.has_chevron && x + 16.0 <= bar.right - 6.0 {
                seg.chevron_rect = RectF::new(x, top, x + 16.0, bottom);
                x += 16.0;
            } else {
                seg.chevron_rect = RectF::default();
            }
            seg.visible = true;
        }
    }

    fn update_search_placeholder(&mut self, view_kind: ExplorerViewKind, current_path: &str) {
        let placeholder = match view_kind {
            ExplorerViewKind::Home => "Search everywhere".to_owned(),
            ExplorerViewKind::Gallery => "Search Gallery".to_owned(),
            ExplorerViewKind::ThisPc => "Search This PC".to_owned(),
            ExplorerViewKind::Folder if !current_path.is_empty() => {
                format!("Search {}", file_name_of(current_path))
            }
            _ => "Search".to_owned(),
        };
        self.search_placeholder = placeholder.clone();
        if self.search_edit != 0 {
            let cue = to_wide_null(&placeholder);
            let h = HWND(self.search_edit as *mut core::ffi::c_void);
            // SAFETY: Updating cue banner placeholder text on `search_edit`.
            unsafe {
                let _ = SendMessageW(
                    h,
                    EM_SETCUEBANNER,
                    Some(WPARAM(1)),
                    Some(LPARAM(cue.as_ptr() as isize)),
                );
            }
        }
    }

    fn hit_test(&self, x_dip: f32, y_dip: f32) -> HitTarget {
        if self.last_rects.tab_bar.contains(x_dip, y_dip) {
            if self.caption_close_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::CaptionClose,
                    index: 0,
                };
            }
            if self.caption_max_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::CaptionMaximize,
                    index: 0,
                };
            }
            if self.caption_min_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::CaptionMinimize,
                    index: 0,
                };
            }
            for (i, tab) in self.tab_layouts.iter().enumerate() {
                if tab.show_close && tab.close_rect.contains(x_dip, y_dip) {
                    return HitTarget {
                        kind: HitKind::TabClose,
                        index: i,
                    };
                }
                if tab.rect.contains(x_dip, y_dip) {
                    return HitTarget {
                        kind: HitKind::Tab,
                        index: i,
                    };
                }
            }
            if self.new_tab_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::NewTab,
                    index: 0,
                };
            }
            return HitTarget::default();
        }

        if self.last_rects.nav_bar.contains(x_dip, y_dip) {
            if self.nav_back_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::NavBack,
                    index: 0,
                };
            }
            if self.nav_forward_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::NavForward,
                    index: 0,
                };
            }
            if self.nav_up_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::NavUp,
                    index: 0,
                };
            }
            if self.nav_refresh_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::NavRefresh,
                    index: 0,
                };
            }
            if self.address_bar_rect.contains(x_dip, y_dip) {
                if !self.address_editing {
                    for (i, seg) in self.breadcrumbs.iter().enumerate() {
                        if !seg.visible {
                            continue;
                        }
                        if seg.has_chevron && seg.chevron_rect.contains(x_dip, y_dip) {
                            return HitTarget {
                                kind: HitKind::BreadcrumbChevron,
                                index: i,
                            };
                        }
                        if seg.segment_rect.contains(x_dip, y_dip) {
                            return HitTarget {
                                kind: HitKind::BreadcrumbSegment,
                                index: i,
                            };
                        }
                    }
                }
                return HitTarget {
                    kind: HitKind::AddressBarEmpty,
                    index: 0,
                };
            }
            if self.search_box_rect.contains(x_dip, y_dip) {
                if self.has_search_text && self.search_clear_rect.contains(x_dip, y_dip) {
                    return HitTarget {
                        kind: HitKind::SearchClear,
                        index: 0,
                    };
                }
                if self.search_icon_rect.contains(x_dip, y_dip) {
                    return HitTarget {
                        kind: HitKind::SearchIcon,
                        index: 0,
                    };
                }
                return HitTarget {
                    kind: HitKind::SearchBoxArea,
                    index: 0,
                };
            }
            return HitTarget::default();
        }

        if self.last_rects.command_bar.contains(x_dip, y_dip) {
            for (kind, rect) in [
                (HitKind::CmdNew, self.cmd_new_rect),
                (HitKind::CmdCut, self.cmd_cut_rect),
                (HitKind::CmdCopy, self.cmd_copy_rect),
                (HitKind::CmdPaste, self.cmd_paste_rect),
                (HitKind::CmdRename, self.cmd_rename_rect),
                (HitKind::CmdShare, self.cmd_share_rect),
                (HitKind::CmdDelete, self.cmd_delete_rect),
                (HitKind::CmdSort, self.cmd_sort_rect),
                (HitKind::CmdView, self.cmd_view_rect),
                (HitKind::CmdSplitPane, self.cmd_split_rect),
                (HitKind::CmdMore, self.cmd_more_rect),
                (HitKind::CmdDetails, self.cmd_details_rect),
            ] {
                if rect.contains(x_dip, y_dip) {
                    return HitTarget { kind, index: 0 };
                }
            }
            return HitTarget::default();
        }

        if self.search_strip_visible && self.last_rects.search_strip.contains(x_dip, y_dip) {
            if self.scope_folder_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::SearchScopeFolder,
                    index: 0,
                };
            }
            if self.scope_everywhere_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::SearchScopeEverywhere,
                    index: 0,
                };
            }
            if self.search_strip_clear_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::SearchStripClear,
                    index: 0,
                };
            }
            for (i, chip) in self.filter_chips.iter().enumerate() {
                if chip.visible && chip.rect.contains(x_dip, y_dip) {
                    return HitTarget {
                        kind: HitKind::SearchFilterChip,
                        index: i,
                    };
                }
            }
            return HitTarget::default();
        }

        if self.last_rects.status_bar.contains(x_dip, y_dip) {
            if self.status_index_badge_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::StatusIndexBadge,
                    index: 0,
                };
            }
            if self.status_view_details_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::StatusViewDetails,
                    index: 0,
                };
            }
            if self.status_view_icons_rect.contains(x_dip, y_dip) {
                return HitTarget {
                    kind: HitKind::StatusViewLargeIcons,
                    index: 0,
                };
            }
        }
        HitTarget::default()
    }

    fn is_target_enabled(&self, target: HitTarget) -> bool {
        match target.kind {
            HitKind::NavBack => self.can_back,
            HitKind::NavForward => self.can_forward,
            HitKind::NavUp => self.can_up,
            HitKind::CmdCut
            | HitKind::CmdCopy
            | HitKind::CmdRename
            | HitKind::CmdShare
            | HitKind::CmdDelete => self.has_selection,
            HitKind::CmdPaste => self.can_paste,
            _ => true,
        }
    }

    /// Where the sort menu opens, below its toolbar button.
    #[must_use]
    pub fn sort_menu_point(&self) -> ScreenPoint {
        self.dip_to_screen_point(self.cmd_sort_rect.left, self.cmd_sort_rect.bottom)
    }

    fn dip_to_screen_point(&self, x_dip: f32, y_dip: f32) -> ScreenPoint {
        let mut pt = POINT {
            x: (x_dip * self.dpi_scale + 0.5) as i32,
            y: (y_dip * self.dpi_scale + 0.5) as i32,
        };
        if self.owner != 0 {
            let hwnd = HWND(self.owner as *mut core::ffi::c_void);
            // SAFETY: Converting client DIP coordinate to physical screen pixels.
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = ClientToScreen(hwnd, &mut pt);
                }
            }
        }
        ScreenPoint { x: pt.x, y: pt.y }
    }

    fn compute_tab_drop_index(&self, x_dip: f32) -> usize {
        for (i, layout) in self.tab_layouts.iter().enumerate() {
            let mid = (layout.rect.left + layout.rect.right) * 0.5;
            if x_dip < mid {
                return i;
            }
        }
        self.tab_layouts.len().saturating_sub(1)
    }

    // =========================================================================
    // Zone Renderers (Zero per-frame brush allocations via `renderer.solid_brush`)
    // =========================================================================

    #[allow(clippy::too_many_arguments)]
    fn render_tab_bar(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        theme: &UiTheme,
        tab_bar_rect: RectF,
        tabs: &[ExplorerTabInfo],
        window_maximized: bool,
        window_active: bool,
    ) {
        for (i, (layout, tab)) in self.tab_layouts.iter().zip(tabs.iter()).enumerate() {
            let is_hov = self.hovered
                == HitTarget {
                    kind: HitKind::Tab,
                    index: i,
                };
            if tab.active {
                if let Some(b) = renderer.solid_brush(to_d2d_color(theme.tab_active_fill)) {
                    let brush: ID2D1Brush = b.cast().expect("solid brush");
                    draw_top_rounded_tab(ctx, layout.rect, 6.0, &brush);
                }
            } else if is_hov
                && let Some(b) = renderer.solid_brush(to_d2d_color(theme.tab_inactive_hover))
            {
                let brush: ID2D1Brush = b.cast().expect("solid brush");
                draw_top_rounded_tab(ctx, layout.rect, 6.0, &brush);
            }

            let has_title = layout.rect.width() >= K_TAB_TITLE_MIN_WIDTH;
            let icon_rect = if has_title {
                RectF::new(
                    layout.rect.left + 10.0,
                    layout.rect.top,
                    layout.rect.left + 28.0,
                    layout.rect.bottom,
                )
            } else {
                layout.rect
            };
            let glyph_col = if tab.active {
                theme.accent
            } else {
                theme.text_secondary
            };
            draw_text_format(
                ctx,
                renderer,
                TextStyle::Icon12,
                view_kind_glyph(tab.view_kind),
                icon_rect,
                glyph_col,
            );

            let text_right = if layout.show_close {
                layout.close_rect.left - 4.0
            } else {
                layout.rect.right - 8.0
            };
            let text_rect = RectF::new(
                icon_rect.right + 4.0,
                layout.rect.top,
                text_right,
                layout.rect.bottom,
            );
            let text_col = if tab.active {
                theme.text
            } else if window_active {
                theme.text_secondary
            } else {
                theme.text_tertiary
            };
            if has_title {
                draw_text_format_leading(
                    ctx,
                    renderer,
                    TextStyle::Body,
                    &tab.title,
                    text_rect,
                    text_col,
                );
            }

            if layout.show_close {
                let close_hov = self.hovered
                    == HitTarget {
                        kind: HitKind::TabClose,
                        index: i,
                    };
                if close_hov
                    && let Some(b) = renderer.solid_brush(to_d2d_color(theme.hover_overlay))
                {
                    let brush: ID2D1Brush = b.cast().expect("solid brush");
                    fill_rounded_rect(ctx, to_d2d_rect(layout.close_rect), &brush, 4.0);
                }
                draw_text_format(
                    ctx,
                    renderer,
                    TextStyle::Icon10,
                    K_GLYPH_CLOSE,
                    layout.close_rect,
                    theme.text_secondary,
                );
            }
        }

        // Tab drag insertion indicator
        if self.dragging_tab && !self.tab_layouts.is_empty() {
            let ind_x = if self.drag_target_index <= self.drag_tab_index {
                self.tab_layouts
                    .get(self.drag_target_index)
                    .map_or(tab_bar_rect.left + K_TAB_STRIP_LEFT_PAD, |l| {
                        l.rect.left - 1.0
                    })
            } else {
                self.tab_layouts
                    .get(self.drag_target_index)
                    .map_or(self.tab_strip_right_dip, |l| l.rect.right + 1.0)
            };
            if let Some(b) = renderer.solid_brush(to_d2d_color(theme.accent)) {
                let ind_r = D2D_RECT_F {
                    left: ind_x - 1.0,
                    top: self.tab_strip_top_dip + 4.0,
                    right: ind_x + 1.5,
                    bottom: tab_bar_rect.bottom - 4.0,
                };
                // SAFETY: Drawing tab reorder insertion indicator line.
                unsafe {
                    ctx.FillRectangle(&ind_r, b);
                }
            }
        }

        // `+` New Tab button
        let new_hov = self.hovered.kind == HitKind::NewTab;
        if new_hov && let Some(b) = renderer.solid_brush(to_d2d_color(theme.hover_overlay)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(self.new_tab_rect), &brush, 4.0);
        }
        draw_text_format(
            ctx,
            renderer,
            TextStyle::Icon12,
            K_GLYPH_PLUS,
            self.new_tab_rect,
            theme.text_secondary,
        );

        // Caption buttons (Min, Max/Restore, Close)
        // Paint an opaque Mica-matched backing over the 3-button caption strip so DWM's
        // behind-the-swap-chain classic caption glyphs never ghost through transparent pixels.
        let caption_strip = RectF::new(
            self.caption_min_rect.left,
            self.caption_min_rect.top,
            self.caption_close_rect.right,
            self.caption_close_rect.bottom,
        );
        let caption_back = if system_high_contrast() {
            theme.background
        } else if self.dark {
            ColorF::from_rgb(0x1E1E1E)
        } else {
            theme.mica_plate_opaque
        };
        if let Some(b) = renderer.solid_brush(to_d2d_color(caption_back)) {
            let d2d_strip = to_d2d_rect(caption_strip);
            // SAFETY: Occluding behind-swap-chain DWM caption button region cleanly.
            unsafe {
                ctx.FillRectangle(&d2d_strip, b);
            }
        }
        let cap_alpha = if window_active { 1.0 } else { 0.55 };
        for (kind, rect, glyph, is_close) in [
            (
                HitKind::CaptionMinimize,
                self.caption_min_rect,
                K_GLYPH_MIN,
                false,
            ),
            (
                HitKind::CaptionMaximize,
                self.caption_max_rect,
                if window_maximized {
                    K_GLYPH_RESTORE
                } else {
                    K_GLYPH_MAX
                },
                false,
            ),
            (
                HitKind::CaptionClose,
                self.caption_close_rect,
                K_GLYPH_CLOSE,
                true,
            ),
        ] {
            let hov = if kind == HitKind::CaptionMaximize {
                self.maximize_hovered
            } else {
                self.hovered.kind == kind
            };
            let pres = if kind == HitKind::CaptionMaximize {
                self.maximize_pressed
            } else {
                self.pressed.kind == kind
            };
            if pres || hov {
                let bg = if is_close {
                    theme.close_hover_bg
                } else if pres {
                    theme.press_overlay
                } else {
                    theme.hover_overlay
                };
                if let Some(b) = renderer.solid_brush(to_d2d_color(bg)) {
                    let d2d_r = to_d2d_rect(rect);
                    // SAFETY: Filling caption button hover background.
                    unsafe {
                        ctx.FillRectangle(&d2d_r, b);
                    }
                }
            }
            let mut fg = if is_close && (hov || pres) {
                ColorF::from_rgb(0xFFFFFF)
            } else {
                theme.text
            };
            fg.a *= cap_alpha;
            draw_text_format(ctx, renderer, TextStyle::Icon10, glyph, rect, fg);
        }

        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_horizontal_hairline(
                ctx,
                tab_bar_rect.left,
                tab_bar_rect.right,
                tab_bar_rect.bottom - 0.5,
                &brush,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_nav_bar(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        theme: &UiTheme,
        nav_rect: RectF,
        can_back: bool,
        can_forward: bool,
        can_up: bool,
    ) {
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.mica_plate)) {
            let r = to_d2d_rect(nav_rect);
            // SAFETY: Painting translucent nav bar plate over Mica Alt.
            unsafe {
                ctx.FillRectangle(&r, b);
            }
        }

        for (kind, rect, glyph, enabled) in [
            (HitKind::NavBack, self.nav_back_rect, K_GLYPH_BACK, can_back),
            (
                HitKind::NavForward,
                self.nav_forward_rect,
                K_GLYPH_FORWARD,
                can_forward,
            ),
            (HitKind::NavUp, self.nav_up_rect, K_GLYPH_UP, can_up),
            (
                HitKind::NavRefresh,
                self.nav_refresh_rect,
                K_GLYPH_REFRESH,
                true,
            ),
        ] {
            if enabled && (self.hovered.kind == kind || self.pressed.kind == kind) {
                let bg = if self.pressed.kind == kind {
                    theme.press_overlay
                } else {
                    theme.hover_overlay
                };
                if let Some(b) = renderer.solid_brush(to_d2d_color(bg)) {
                    let brush: ID2D1Brush = b.cast().expect("solid brush");
                    fill_rounded_rect(ctx, to_d2d_rect(rect), &brush, 4.0);
                }
            }
            let fg = if enabled {
                theme.text
            } else {
                theme.text_disabled
            };
            draw_text_format(ctx, renderer, TextStyle::Icon12, glyph, rect, fg);
        }

        // Address bar well
        let addr_bg = if self.address_editing {
            self.edit_active_d2d
        } else {
            theme.control_fill
        };
        if let Some(b) = renderer.solid_brush(to_d2d_color(addr_bg)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(self.address_bar_rect), &brush, 6.0);
        }
        let addr_stroke = if self.address_editing {
            theme.accent
        } else {
            theme.control_stroke
        };
        if let Some(b) = renderer.solid_brush(to_d2d_color(addr_stroke)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_rounded_rect(ctx, to_d2d_rect(self.address_bar_rect), &brush, 6.0, 1.0);
        }

        let leading_icon_rect = RectF::new(
            self.address_bar_rect.left + 6.0,
            self.address_bar_rect.top,
            self.address_bar_rect.left + 26.0,
            self.address_bar_rect.bottom,
        );
        draw_text_format(
            ctx,
            renderer,
            TextStyle::Icon12,
            view_kind_glyph(self.cached_breadcrumb_view_kind),
            leading_icon_rect,
            theme.accent,
        );

        if !self.address_editing {
            for (i, seg) in self.breadcrumbs.iter().enumerate() {
                if !seg.visible {
                    continue;
                }
                if self.hovered
                    == (HitTarget {
                        kind: HitKind::BreadcrumbSegment,
                        index: i,
                    })
                    && let Some(b) = renderer.solid_brush(to_d2d_color(theme.hover_overlay))
                {
                    let brush: ID2D1Brush = b.cast().expect("solid brush");
                    fill_rounded_rect(ctx, to_d2d_rect(seg.segment_rect), &brush, 4.0);
                }
                let text_rect = RectF::new(
                    seg.segment_rect.left + 6.0,
                    seg.segment_rect.top,
                    seg.segment_rect.right - 6.0,
                    seg.segment_rect.bottom,
                );
                draw_text_format_leading(
                    ctx,
                    renderer,
                    TextStyle::Body,
                    &seg.label,
                    text_rect,
                    theme.text,
                );

                if seg.has_chevron && seg.chevron_rect.width() > 0.0 {
                    if self.hovered
                        == (HitTarget {
                            kind: HitKind::BreadcrumbChevron,
                            index: i,
                        })
                        && let Some(b) = renderer.solid_brush(to_d2d_color(theme.hover_overlay))
                    {
                        let brush: ID2D1Brush = b.cast().expect("solid brush");
                        fill_rounded_rect(ctx, to_d2d_rect(seg.chevron_rect), &brush, 4.0);
                    }
                    draw_text_format(
                        ctx,
                        renderer,
                        TextStyle::Icon10,
                        K_GLYPH_CHEVRON_RIGHT,
                        seg.chevron_rect,
                        theme.text_secondary,
                    );
                }
            }
        }

        // Search box well (translucent over Mica Alt matching Address Bar when resting)
        let search_bg = if self.search_focused {
            if renderer.mica_active() && !system_high_contrast() {
                theme.input_active_bg
            } else {
                self.edit_active_d2d
            }
        } else if renderer.mica_active() && !system_high_contrast() {
            theme.control_fill
        } else {
            self.edit_rest_d2d
        };
        if let Some(b) = renderer.solid_brush(to_d2d_color(search_bg)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(self.search_box_rect), &brush, 6.0);
        }
        let search_stroke = if self.search_focused {
            theme.accent
        } else {
            theme.control_stroke
        };
        if let Some(b) = renderer.solid_brush(to_d2d_color(search_stroke)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_rounded_rect(ctx, to_d2d_rect(self.search_box_rect), &brush, 6.0, 1.0);
        }
        if self.search_focused
            && let Some(b) = renderer.solid_brush(to_d2d_color(theme.accent))
        {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_bottom_accent_bar(ctx, self.search_box_rect, 6.0, &brush);
        }
        if self.has_search_text {
            if self.hovered.kind == HitKind::SearchClear
                && let Some(b) = renderer.solid_brush(to_d2d_color(theme.hover_overlay))
            {
                let brush: ID2D1Brush = b.cast().expect("solid brush");
                fill_rounded_rect(ctx, to_d2d_rect(self.search_clear_rect), &brush, 4.0);
            }
            draw_text_format(
                ctx,
                renderer,
                TextStyle::Icon10,
                K_GLYPH_CLOSE,
                self.search_clear_rect,
                theme.text_secondary,
            );
        }
        draw_text_format(
            ctx,
            renderer,
            TextStyle::Icon12,
            K_GLYPH_SEARCH,
            self.search_icon_rect,
            theme.text_secondary,
        );

        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_horizontal_hairline(
                ctx,
                nav_rect.left,
                nav_rect.right,
                nav_rect.bottom - 0.5,
                &brush,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_command_bar(
        &self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        theme: &UiTheme,
        cmd_rect: RectF,
        has_selection: bool,
        can_paste: bool,
        split_pane_active: bool,
        inspector_mode: InspectorPaneMode,
    ) {
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.mica_plate)) {
            let r = to_d2d_rect(cmd_rect);
            // SAFETY: Filling command bar translucent backdrop.
            unsafe {
                ctx.FillRectangle(&r, b);
            }
        }
        let cy = (cmd_rect.top + cmd_rect.bottom) * 0.5;
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_vertical_divider(ctx, self.cmd_div1_x, cy, 20.0, &brush);
            draw_vertical_divider(ctx, self.cmd_div2_x, cy, 20.0, &brush);
        }

        let draw_cmd_btn = |renderer: &mut D2DRenderer,
                            kind: HitKind,
                            rect: RectF,
                            glyph: &str,
                            label: Option<&str>,
                            enabled: bool,
                            active: bool| {
            let hov = enabled && self.hovered.kind == kind;
            let pres = enabled && self.pressed.kind == kind;
            if active || hov || pres {
                let bg = if pres {
                    theme.press_overlay
                } else if active {
                    theme.selection_soft
                } else {
                    theme.hover_overlay
                };
                if let Some(b) = renderer.solid_brush(to_d2d_color(bg)) {
                    let brush: ID2D1Brush = b.cast().expect("solid brush");
                    fill_rounded_rect(ctx, to_d2d_rect(rect), &brush, 4.0);
                }
            }
            let fg = if !enabled {
                theme.text_disabled
            } else if active {
                theme.accent
            } else {
                theme.text
            };
            if let Some(lbl) = label
                && !self.cmd_compact_labels
            {
                let g_rect = RectF::new(rect.left + 6.0, rect.top, rect.left + 26.0, rect.bottom);
                draw_text_format(ctx, renderer, TextStyle::Icon14, glyph, g_rect, fg);
                let t_rect = RectF::new(rect.left + 28.0, rect.top, rect.right - 6.0, rect.bottom);
                draw_text_format_leading(ctx, renderer, TextStyle::Body, lbl, t_rect, fg);
            } else {
                draw_text_format(ctx, renderer, TextStyle::Icon14, glyph, rect, fg);
            }
        };

        draw_cmd_btn(
            renderer,
            HitKind::CmdNew,
            self.cmd_new_rect,
            K_GLYPH_PLUS,
            Some("New"),
            true,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdCut,
            self.cmd_cut_rect,
            K_GLYPH_CUT,
            None,
            has_selection,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdCopy,
            self.cmd_copy_rect,
            K_GLYPH_COPY,
            None,
            has_selection,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdPaste,
            self.cmd_paste_rect,
            K_GLYPH_PASTE,
            None,
            can_paste,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdRename,
            self.cmd_rename_rect,
            K_GLYPH_RENAME,
            None,
            has_selection,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdShare,
            self.cmd_share_rect,
            K_GLYPH_SHARE,
            None,
            has_selection,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdDelete,
            self.cmd_delete_rect,
            K_GLYPH_DELETE,
            None,
            has_selection,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdSort,
            self.cmd_sort_rect,
            K_GLYPH_SORT,
            Some("Sort"),
            true,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdView,
            self.cmd_view_rect,
            K_GLYPH_VIEW,
            Some("View"),
            true,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdSplitPane,
            self.cmd_split_rect,
            K_GLYPH_SPLIT_PANE,
            None,
            true,
            split_pane_active,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdMore,
            self.cmd_more_rect,
            K_GLYPH_MORE,
            None,
            true,
            false,
        );
        draw_cmd_btn(
            renderer,
            HitKind::CmdDetails,
            self.cmd_details_rect,
            K_GLYPH_DETAILS_PANE,
            Some("Details"),
            true,
            inspector_mode != InspectorPaneMode::None,
        );

        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_horizontal_hairline(
                ctx,
                cmd_rect.left,
                cmd_rect.right,
                cmd_rect.bottom - 0.5,
                &brush,
            );
        }
    }

    fn render_search_strip(
        &mut self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        theme: &UiTheme,
        strip_rect: RectF,
        search: &ExplorerSearchState,
    ) {
        let stats_text = if search.searching {
            "Searching\u{2026}".to_owned()
        } else {
            let suffix = if search.truncated { "+" } else { "" };
            format!(
                "{}{suffix} results ({:.0} ms)",
                format_with_commas(search.result_count as u64),
                search.elapsed_ms
            )
        };
        if stats_text != self.cached_stats_text {
            self.cached_stats_text = stats_text.clone();
            if let (Some(dw), Some(fmt)) = (
                renderer.dwrite_factory().cloned(),
                renderer.get_text_format(TextStyle::Caption).cloned(),
            ) {
                self.cached_stats_width = measure_text_width(&dw, &fmt, &stats_text);
            }
        }
        self.update_search_strip_geometry(strip_rect, true, self.cached_stats_width);

        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.mica_plate)) {
            let r = to_d2d_rect(strip_rect);
            // SAFETY: Filling search filter strip background.
            unsafe {
                ctx.FillRectangle(&r, b);
            }
        }
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.control_fill)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(self.scope_container_rect), &brush, 5.0);
        }

        for (is_every, rect, label, kind) in [
            (
                false,
                self.scope_folder_rect,
                "This folder",
                HitKind::SearchScopeFolder,
            ),
            (
                true,
                self.scope_everywhere_rect,
                "Everywhere",
                HitKind::SearchScopeEverywhere,
            ),
        ] {
            let active = search.scope_everywhere == is_every;
            if active || self.hovered.kind == kind {
                let bg = if active {
                    theme.accent
                } else {
                    theme.hover_overlay
                };
                if let Some(b) = renderer.solid_brush(to_d2d_color(bg)) {
                    let brush: ID2D1Brush = b.cast().expect("solid brush");
                    fill_rounded_rect(ctx, to_d2d_rect(rect), &brush, 4.0);
                }
            }
            let fg = if active {
                theme.text_on_accent
            } else {
                theme.text_secondary
            };
            draw_text_format(ctx, renderer, TextStyle::Caption, label, rect, fg);
        }

        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_vertical_divider(
                ctx,
                self.search_strip_div_x,
                (strip_rect.top + strip_rect.bottom) * 0.5,
                16.0,
                &brush,
            );
        }

        for (i, chip) in self.filter_chips.iter().enumerate() {
            if !chip.visible {
                continue;
            }
            let active = match chip.category {
                SearchChipCategory::Type => search.type_chip == chip.value,
                SearchChipCategory::Size => search.size_chip == chip.value,
                SearchChipCategory::Date => search.date_chip == chip.value,
            };
            let hov = self.hovered
                == HitTarget {
                    kind: HitKind::SearchFilterChip,
                    index: i,
                };
            let bg = if active {
                theme.selection_soft
            } else if hov {
                theme.control_hover
            } else {
                theme.control_fill
            };
            if let Some(b) = renderer.solid_brush(to_d2d_color(bg)) {
                let brush: ID2D1Brush = b.cast().expect("solid brush");
                fill_rounded_rect(ctx, to_d2d_rect(chip.rect), &brush, 12.0);
            }
            let fg = if active { theme.accent } else { theme.text };
            draw_text_format(ctx, renderer, TextStyle::Caption, chip.label, chip.rect, fg);
        }

        draw_text_format_leading(
            ctx,
            renderer,
            TextStyle::Caption,
            &self.cached_stats_text,
            self.search_strip_stats_rect,
            theme.text_tertiary,
        );

        if self.hovered.kind == HitKind::SearchStripClear
            && let Some(b) = renderer.solid_brush(to_d2d_color(theme.hover_overlay))
        {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(self.search_strip_clear_rect), &brush, 4.0);
        }
        draw_text_format(
            ctx,
            renderer,
            TextStyle::Caption,
            "Clear",
            self.search_strip_clear_rect,
            theme.text_secondary,
        );

        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_horizontal_hairline(
                ctx,
                strip_rect.left,
                strip_rect.right,
                strip_rect.bottom - 0.5,
                &brush,
            );
        }
    }

    fn render_status_bar(
        &mut self,
        renderer: &mut D2DRenderer,
        ctx: &ID2D1DeviceContext,
        theme: &UiTheme,
        status_rect: RectF,
        status: &ExplorerStatusInfo,
        display_mode: FileDisplayMode,
    ) {
        let badge_text = if status.index_badge_text.is_empty() {
            "Local mode"
        } else {
            status.index_badge_text.as_str()
        };
        if badge_text != self.cached_index_badge_text {
            self.cached_index_badge_text = badge_text.to_owned();
            if let (Some(dw), Some(fmt)) = (
                renderer.dwrite_factory().cloned(),
                renderer.get_text_format(TextStyle::Caption).cloned(),
            ) {
                self.cached_index_badge_width = measure_text_width(&dw, &fmt, badge_text);
            }
        }
        self.update_status_bar_geometry(status_rect, self.cached_index_badge_width);

        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.mica_plate)) {
            let r = to_d2d_rect(status_rect);
            // SAFETY: Filling status bar backdrop.
            unsafe {
                ctx.FillRectangle(&r, b);
            }
        }
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.divider_subtle)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_horizontal_hairline(
                ctx,
                status_rect.left,
                status_rect.right,
                status_rect.top + 0.5,
                &brush,
            );
            draw_vertical_divider(
                ctx,
                self.status_div_x,
                (status_rect.top + status_rect.bottom) * 0.5,
                14.0,
                &brush,
            );
        }

        let summary = status_summary(status);

        let summary_rect = RectF::new(
            status_rect.left + 12.0,
            status_rect.top,
            (self.status_index_badge_rect.left - 12.0).max(status_rect.left + 60.0),
            status_rect.bottom,
        );
        draw_text_format_leading(
            ctx,
            renderer,
            TextStyle::Caption,
            &summary,
            summary_rect,
            theme.text_secondary,
        );

        let (dot_color, badge_bg, badge_fg) =
            if status.engine_connected && status.privileged_live_index {
                (theme.badge_active_text, theme.control_fill, theme.text)
            } else if status.engine_connected {
                (theme.warning, theme.control_fill, theme.text_secondary)
            } else {
                (
                    theme.badge_degraded_text,
                    theme.control_fill,
                    theme.text_secondary,
                )
            };
        let pill_fill = if self.hovered.kind == HitKind::StatusIndexBadge {
            theme.control_hover
        } else {
            badge_bg
        };
        if let Some(b) = renderer.solid_brush(to_d2d_color(pill_fill)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            fill_rounded_rect(ctx, to_d2d_rect(self.status_index_badge_rect), &brush, 10.0);
        }
        if let Some(b) = renderer.solid_brush(to_d2d_color(theme.control_stroke)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            draw_rounded_rect(
                ctx,
                to_d2d_rect(self.status_index_badge_rect),
                &brush,
                10.0,
                1.0,
            );
        }
        if let Some(b) = renderer.solid_brush(to_d2d_color(dot_color)) {
            let brush: ID2D1Brush = b.cast().expect("solid brush");
            let cy = (self.status_index_badge_rect.top + self.status_index_badge_rect.bottom) * 0.5;
            let dot_r = RectF::new(
                self.status_index_badge_rect.left + 8.0,
                cy - 3.0,
                self.status_index_badge_rect.left + 14.0,
                cy + 3.0,
            );
            fill_rounded_rect(ctx, to_d2d_rect(dot_r), &brush, 3.0);
        }
        let badge_text_rect = RectF::new(
            self.status_index_badge_rect.left + 18.0,
            self.status_index_badge_rect.top,
            self.status_index_badge_rect.right - 6.0,
            self.status_index_badge_rect.bottom,
        );
        draw_text_format_leading(
            ctx,
            renderer,
            TextStyle::Caption,
            &self.cached_index_badge_text,
            badge_text_rect,
            badge_fg,
        );

        for (kind, rect, glyph, active) in [
            (
                HitKind::StatusViewDetails,
                self.status_view_details_rect,
                K_GLYPH_VIEW_DETAILS,
                display_mode == FileDisplayMode::Details,
            ),
            (
                HitKind::StatusViewLargeIcons,
                self.status_view_icons_rect,
                K_GLYPH_VIEW_LARGE_ICONS,
                display_mode != FileDisplayMode::Details,
            ),
        ] {
            if active || self.hovered.kind == kind {
                let bg = if active {
                    theme.selection_soft
                } else {
                    theme.hover_overlay
                };
                if let Some(b) = renderer.solid_brush(to_d2d_color(bg)) {
                    let brush: ID2D1Brush = b.cast().expect("solid brush");
                    fill_rounded_rect(ctx, to_d2d_rect(rect), &brush, 4.0);
                }
            }
            let fg = if active {
                theme.accent
            } else {
                theme.text_secondary
            };
            draw_text_format(ctx, renderer, TextStyle::Icon12, glyph, rect, fg);
        }
    }
}

fn read_edit_text(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    // SAFETY: Checking `IsWindow` and reading text length + UTF-16 contents.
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

fn composite_over(fg: ColorF, bg: ColorF) -> ColorF {
    let a = fg.a.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    ColorF::new(
        fg.r * a + bg.r * inv,
        fg.g * a + bg.g * inv,
        fg.b * a + bg.b * inv,
        1.0,
    )
}

fn view_kind_glyph(kind: ExplorerViewKind) -> &'static str {
    match kind {
        ExplorerViewKind::Home => K_GLYPH_HOME,
        ExplorerViewKind::Gallery => K_GLYPH_GALLERY,
        ExplorerViewKind::ThisPc => K_GLYPH_THIS_PC,
        ExplorerViewKind::Folder => K_GLYPH_FOLDER,
        ExplorerViewKind::Search => K_GLYPH_SEARCH,
        ExplorerViewKind::DiskMap | ExplorerViewKind::StorageAnalysis => K_GLYPH_STORAGE,
    }
}

fn format_drive_label(drive_letter: char) -> String {
    let upper = drive_letter.to_ascii_uppercase();
    if upper == 'C' {
        "Local Disk (C:)".to_owned()
    } else {
        format!("{upper}:")
    }
}

fn measure_text_width(
    dw: &windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    fmt: &windows::Win32::Graphics::DirectWrite::IDWriteTextFormat,
    text: &str,
) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let wide = to_wide(text);
    // SAFETY: Creating transient `IDWriteTextLayout` for measuring text width in DIPs.
    unsafe {
        let Ok(layout) = dw.CreateTextLayout(&wide, fmt, 4096.0, 48.0) else {
            return (text.len() as f32) * 7.5;
        };
        let mut metrics = DWRITE_TEXT_METRICS::default();
        if layout.GetMetrics(&raw mut metrics).is_ok() {
            metrics.widthIncludingTrailingWhitespace
        } else {
            (text.len() as f32) * 7.5
        }
    }
}

fn draw_top_rounded_tab(ctx: &ID2D1DeviceContext, rect: RectF, radius: f32, brush: &ID2D1Brush) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let clip = to_d2d_rect(rect);
    let ext = to_d2d_rect(RectF::new(
        rect.left,
        rect.top,
        rect.right,
        rect.bottom + radius,
    ));
    // SAFETY: Pushing clip rect, drawing extended rounded rect, and popping clip.
    unsafe {
        ctx.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        fill_rounded_rect(ctx, ext, brush, radius);
        ctx.PopAxisAlignedClip();
    }
}

fn draw_bottom_accent_bar(ctx: &ID2D1DeviceContext, rect: RectF, radius: f32, brush: &ID2D1Brush) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let clip = to_d2d_rect(RectF::new(
        rect.left,
        rect.bottom - 2.0,
        rect.right,
        rect.bottom,
    ));
    // SAFETY: Clipping to bottom 2 DIP strip and drawing rounded tab fill.
    unsafe {
        ctx.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        fill_rounded_rect(ctx, to_d2d_rect(rect), brush, radius);
        ctx.PopAxisAlignedClip();
    }
}

fn draw_vertical_divider(
    ctx: &ID2D1DeviceContext,
    x: f32,
    center_y: f32,
    height: f32,
    brush: &ID2D1Brush,
) {
    let half = height * 0.5;
    let sx = x.floor();
    let r = D2D_RECT_F {
        left: sx,
        top: center_y - half,
        right: sx + 1.0,
        bottom: center_y + half,
    };
    // SAFETY: Drawing 1 DIP snapped vertical divider line.
    unsafe {
        ctx.FillRectangle(&r, brush);
    }
}

fn draw_horizontal_hairline(
    ctx: &ID2D1DeviceContext,
    left: f32,
    right: f32,
    y: f32,
    brush: &ID2D1Brush,
) {
    if right <= left {
        return;
    }
    let sy = y.floor();
    let r = D2D_RECT_F {
        left,
        top: sy,
        right,
        bottom: sy + 1.0,
    };
    // SAFETY: Drawing 1 DIP snapped horizontal hairline.
    unsafe {
        ctx.FillRectangle(&r, brush);
    }
}

fn draw_text_format(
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
    // SAFETY: Temporarily centering horizontal alignment so chips, pills, and icons center cleanly.
    unsafe {
        let prev = fmt.GetTextAlignment();
        if prev != DWRITE_TEXT_ALIGNMENT_CENTER {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        }
        ctx.DrawText(
            &wide,
            &fmt,
            &d2d_r,
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
        if prev != DWRITE_TEXT_ALIGNMENT_CENTER {
            let _ = fmt.SetTextAlignment(prev);
        }
    }
}

fn draw_text_format_leading(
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
    // SAFETY: Temporarily ensuring leading alignment and restoring previous alignment.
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
    let _ = (
        D2D1_ANTIALIAS_MODE_ALIASED,
        hwnd_to_window_id,
        system_high_contrast(),
        UiMetrics::SPACE_S,
        Arc::strong_count(&Arc::new(())),
    );
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn status_text_matches_what_the_view_lists() {
        let mut status = ExplorerStatusInfo::default();
        assert_eq!(status_summary(&status), "");
        status.item_count = Some(1);
        assert_eq!(status_summary(&status), "1 item");
        status.item_count = Some(1200);
        status.selected_count = 1;
        assert_eq!(status_summary(&status), "1,200 items   |   1 item selected");
        status.selected_count = 2;
        status.selected_bytes = 2048;
        status.selected_bytes_known = true;
        assert_eq!(
            status_summary(&status),
            "1,200 items   |   2 items selected (2.00 KB)"
        );
        status.transient_notice = "Copied to clipboard".to_owned();
        assert_eq!(status_summary(&status), "Copied to clipboard");
    }

    #[test]
    fn every_tab_can_be_reached_however_many_are_open() {
        let mut chrome = ExplorerChrome::new();
        for width in [640.0, 1000.0, 1600.0] {
            for count in [1, 8, 9, 20, 40] {
                let tabs: Vec<ExplorerTabInfo> =
                    (0..count).map(|_| ExplorerTabInfo::default()).collect();
                let tab_bar = RectF::new(0.0, 0.0, width, 40.0);
                chrome.last_rects.tab_bar = tab_bar;
                chrome.update_tab_bar_geometry(tab_bar, &tabs, false);
                assert!(
                    chrome.new_tab_rect.right <= chrome.caption_min_rect.left,
                    "{count} tabs in {width}"
                );
                for (index, tab) in chrome.tab_layouts.iter().enumerate() {
                    let x = (tab.rect.left + tab.rect.right) * 0.5;
                    let hit = chrome.hit_test(x, 30.0);
                    assert_eq!((hit.kind, hit.index), (HitKind::Tab, index));
                }
            }
        }
    }

    #[test]
    fn breadcrumbs_lead_where_they_say() {
        let mut chrome = ExplorerChrome::new();
        let mut renderer = D2DRenderer::new();
        for (view, path, labels) in [
            (ExplorerViewKind::Folder, r"C:\Work", 3),
            (ExplorerViewKind::ThisPc, "This PC", 1),
            (ExplorerViewKind::Gallery, "Gallery", 1),
        ] {
            chrome.rebuild_breadcrumbs(&mut renderer, view, path);
            assert_eq!(chrome.breadcrumbs.len(), labels);
            let first = &chrome.breadcrumbs[0];
            assert_eq!(first.target_path, first.label);
        }
    }
}
