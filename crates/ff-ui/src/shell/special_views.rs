//! Special Explorer views (`HomeView`, `ThisPcView`, `GalleryView`) and
//! shared Fluent 2 draggable scrollbar (`ExplorerSpecialViews.*`).

use crate::app_messages::WM_APP_GALLERY_ITEMS_READY;
use crate::worker_lane::WorkerPool;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ff_protocol::windows_path::windows_path_equal;
use ff_ui_core::explorer_types::ExplorerFileItem;
use ff_ui_core::seams::uia_identity::uia_hash_str;
use ff_ui_core::ui_theme::{ColorF, RectF, UiTheme};
use ff_ui_win32::d2d_renderer::{D2DRenderer, TextStyle};
use ff_ui_win32::drive_info::{
    DRIVE_CDROM_TYPE, DRIVE_REMOTE_TYPE, DRIVE_REMOVABLE_TYPE, DriveMetadata,
    query_all_drive_metadata,
};
use ff_ui_win32::extended_path::extended_length_path_wide;
use ff_ui_win32::ui_style::{draw_rounded_rect, fill_rounded_rect, to_d2d_color, to_d2d_rect};
use ff_ui_win32::uia_bridge::UiaNodeMutationKind;
use ff_ui_win32::util::from_wide_null;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_INTERPOLATION_MODE_LINEAR, ID2D1Brush, ID2D1DeviceContext,
};
use windows::Win32::Graphics::DirectWrite::{DWRITE_TEXT_ALIGNMENT_CENTER, IDWriteTextFormat};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_SYSTEM, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_DOWN, VK_END, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
    FOLDERID_Videos,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows_core::{Interface, PCWSTR};

use super::helpers::{
    UIA_CONTROL_BUTTON, UIA_CONTROL_LIST_ITEM, UIA_CONTROL_PANE, UIA_CONTROL_TOOLBAR,
    UiaSurfaceNodeDesc, default_system_drive_root, describe_type_label, extract_extension_lower,
    file_name_of, fit_rect, format_filetime, format_size, get_known_folder_path_safe, join_path,
    offset_rect, parent_directory_of, resolve_effective_theme,
};
use super::icon_cache::{IconCache, K_FOLDER_ICON_KEY, icon_key_for_extension};
use super::thumbnail_cache::{ContentRevision, ThumbnailCache, is_dehydrated_cloud_placeholder};

const K_GLYPH_CHEVRON_DOWN: &str = "\u{E70D}";
const K_GLYPH_CHEVRON_RIGHT: &str = "\u{E76C}";
const K_GLYPH_PIN: &str = "\u{E718}";
const K_GLYPH_STAR_SOLID: &str = "\u{E735}";
const K_GLYPH_REFRESH: &str = "\u{E72C}";
const K_GLYPH_CLOUD: &str = "\u{E753}";
const K_GLYPH_PICTURES: &str = "\u{EB9F}";
const K_GLYPH_FOLDER: &str = "\u{E8B7}";
const K_GLYPH_FILE: &str = "\u{E8A5}";
const K_GLYPH_DESKTOP: &str = "\u{E8FC}";
const K_GLYPH_DOWNLOADS: &str = "\u{E896}";
const K_GLYPH_DOCUMENTS: &str = "\u{E8A5}";
const K_GLYPH_MUSIC: &str = "\u{E8D6}";
const K_GLYPH_VIDEOS: &str = "\u{E714}";
const K_GLYPH_DRIVE_FIXED: &str = "\u{EDA2}";
const K_GLYPH_DRIVE_REMOVABLE: &str = "\u{E88E}";
const K_GLYPH_DRIVE_NETWORK: &str = "\u{E8CE}";
const K_GLYPH_DRIVE_OPTICAL: &str = "\u{E958}";
const K_GLYPH_SHIELD: &str = "\u{EA18}";

const K_TRACK_HIT_WIDTH: f32 = 14.0;
const K_GALLERY_MAX_DEPTH: usize = 6;
const K_GALLERY_MAX_ITEMS: usize = 20_000;

fn draw_clipped_text(
    ctx: &ID2D1DeviceContext,
    renderer: &mut D2DRenderer,
    format: &IDWriteTextFormat,
    text: &str,
    rect: D2D_RECT_F,
    color: ColorF,
) {
    if text.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    let Some(solid) = renderer.solid_brush(to_d2d_color(color)) else {
        return;
    };
    let Ok(brush) = solid.cast::<ID2D1Brush>() else {
        return;
    };
    let wide = ff_ui_win32::util::to_wide(text);
    // SAFETY: `ctx`, `format`, and `brush` are live D2D/DirectWrite COM objects and `wide` bounds the slice.
    unsafe {
        ctx.DrawText(
            &wide,
            format,
            &rect,
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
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

fn stroke_round_rect(
    ctx: &ID2D1DeviceContext,
    renderer: &mut D2DRenderer,
    rect: RectF,
    radius: f32,
    stroke_width: f32,
    color: ColorF,
) {
    if let Some(solid) = renderer.solid_brush(to_d2d_color(color))
        && let Ok(brush) = solid.cast::<ID2D1Brush>()
    {
        draw_rounded_rect(ctx, to_d2d_rect(rect), &brush, radius, stroke_width);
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
        // SAFETY: Filling bounded rect with cached solid brush.
        unsafe {
            ctx.FillRectangle(&to_d2d_rect(rect), &brush);
        }
    }
}

fn format_month_year_label(year: u16, month: u16) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    if year == 0 || !(1..=12).contains(&month) {
        return "Undated".to_owned();
    }
    format!("{} {year}", MONTHS[(month - 1) as usize])
}

fn filetime_year_month(ft64: u64) -> (u16, u16) {
    if ft64 == 0 {
        return (0, 0);
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(
            lpfiletime: *const windows::Win32::Foundation::FILETIME,
            lpsystemtime: *mut windows::Win32::Foundation::SYSTEMTIME,
        ) -> i32;
    }
    let ft = windows::Win32::Foundation::FILETIME {
        dwLowDateTime: (ft64 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: ((ft64 >> 32) & 0xFFFF_FFFF) as u32,
    };
    let mut st = windows::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: `ft` and `st` are valid stack values.
    if unsafe { FileTimeToSystemTime(&ft, &mut st) } != 0 {
        (st.wYear, st.wMonth)
    } else {
        (0, 0)
    }
}

fn is_gallery_image_extension(ext_lower: &str) -> bool {
    matches!(
        ext_lower,
        ".jpg"
            | ".jpeg"
            | ".png"
            | ".webp"
            | ".gif"
            | ".bmp"
            | ".heic"
            | ".heif"
            | ".avif"
            | ".tif"
            | ".tiff"
    )
}

fn point_in_rect(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

fn compact_parent_caption(path: &str) -> String {
    let parent = parent_directory_of(path);
    if parent.is_empty() {
        return "This PC".to_owned();
    }
    let leaf = file_name_of(&parent);
    if leaf.is_empty() { parent } else { leaf }
}

// ===========================================================================
// SpecialViewScrollbar
// ===========================================================================

#[derive(Debug, Clone, Default)]
pub struct SpecialViewScrollbar {
    viewport: RectF,
    content_height: f32,
    scroll_y: f32,
    max_scroll_y: f32,
    hovered: bool,
    dragging: bool,
    drag_grab_offset_y: f32,
}

impl SpecialViewScrollbar {
    pub fn set_metrics(&mut self, viewport: RectF, content_height: f32) {
        self.viewport = viewport;
        self.content_height = content_height.max(0.0);
        let view_h = viewport.height().max(0.0);
        self.max_scroll_y = (self.content_height - view_h).max(0.0);
        if self.scroll_y > self.max_scroll_y {
            self.scroll_y = self.max_scroll_y;
        }
        if self.scroll_y < 0.0 {
            self.scroll_y = 0.0;
        }
    }

    #[must_use]
    pub const fn offset(&self) -> f32 {
        self.scroll_y
    }

    #[must_use]
    pub fn visible(&self) -> bool {
        self.max_scroll_y > 0.5
    }

    #[must_use]
    pub const fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn set_offset(&mut self, offset_dip: f32) {
        self.scroll_y = offset_dip.clamp(0.0, self.max_scroll_y);
    }

    pub fn scroll_by(&mut self, delta_dip: f32) -> bool {
        let prev = self.scroll_y;
        self.set_offset(prev + delta_dip);
        (self.scroll_y - prev).abs() > 0.01
    }

    pub fn scroll_by_wheel(&mut self, wheel_delta: i32, step_dip: f32) -> bool {
        let notches = -(wheel_delta as f32) / 120.0;
        self.scroll_by(notches * step_dip)
    }

    pub fn ensure_visible(
        &mut self,
        item_top_dip: f32,
        item_bottom_dip: f32,
        padding_dip: f32,
    ) -> bool {
        let view_h = self.viewport.height();
        if view_h <= 1.0 || self.max_scroll_y <= 0.5 {
            return false;
        }
        let prev = self.scroll_y;
        let top_bound = self.scroll_y + padding_dip;
        let bottom_bound = self.scroll_y + view_h - padding_dip;
        if item_top_dip < top_bound {
            self.set_offset(item_top_dip - padding_dip);
        } else if item_bottom_dip > bottom_bound {
            self.set_offset(item_bottom_dip + padding_dip - view_h);
        }
        (self.scroll_y - prev).abs() > 0.01
    }

    fn track_rect(&self) -> RectF {
        RectF::new(
            (self.viewport.right - K_TRACK_HIT_WIDTH).max(self.viewport.left),
            self.viewport.top + 4.0,
            self.viewport.right - 2.0,
            (self.viewport.bottom - 4.0).max(self.viewport.top + 4.0),
        )
    }

    fn thumb_rect(&self) -> RectF {
        let track = self.track_rect();
        let track_h = track.height();
        if track_h <= 4.0 || self.max_scroll_y <= 0.5 {
            return RectF::default();
        }
        let view_h = self.viewport.height().max(1.0);
        let ratio = (view_h / self.content_height.max(view_h)).clamp(0.05, 1.0);
        let thumb_h = (track_h * ratio).max(28.0).min(track_h);
        let travel = (track_h - thumb_h).max(1.0);
        let frac = (self.scroll_y / self.max_scroll_y).clamp(0.0, 1.0);
        let top = track.top + frac * travel;
        let width = if self.hovered || self.dragging {
            6.0
        } else {
            3.0
        };
        RectF::new(
            track.right - width - 2.0,
            top,
            track.right - 2.0,
            top + thumb_h,
        )
    }

    #[must_use]
    pub fn hit_test_track(&self, x: f32, y: f32) -> bool {
        self.visible() && point_in_rect(self.track_rect(), x, y)
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        if self.dragging {
            let track = self.track_rect();
            let thumb = self.thumb_rect();
            let travel = (track.height() - thumb.height()).max(1.0);
            let target_top = (y - self.drag_grab_offset_y - track.top).clamp(0.0, travel);
            let prev = self.scroll_y;
            self.set_offset((target_top / travel) * self.max_scroll_y);
            return (self.scroll_y - prev).abs() > 0.01;
        }
        let now_hovered = self.hit_test_track(x, y);
        let changed = now_hovered != self.hovered;
        self.hovered = now_hovered;
        changed
    }

    pub fn on_mouse_leave(&mut self) -> bool {
        let changed = self.hovered;
        self.hovered = false;
        changed
    }

    pub fn on_lbutton_down(&mut self, x: f32, y: f32) -> bool {
        if !self.hit_test_track(x, y) {
            return false;
        }
        let thumb = self.thumb_rect();
        if point_in_rect(
            RectF::new(thumb.left - 6.0, thumb.top, thumb.right + 2.0, thumb.bottom),
            x,
            y,
        ) {
            self.dragging = true;
            self.drag_grab_offset_y = y - thumb.top;
        } else {
            let track = self.track_rect();
            let travel = (track.height() - thumb.height()).max(1.0);
            let target_top = (y - thumb.height() * 0.5 - track.top).clamp(0.0, travel);
            self.set_offset((target_top / travel) * self.max_scroll_y);
            self.dragging = true;
            self.drag_grab_offset_y = thumb.height() * 0.5;
        }
        true
    }

    pub fn on_lbutton_up(&mut self) -> bool {
        if self.dragging {
            self.dragging = false;
            true
        } else {
            false
        }
    }

    pub fn render(&self, ctx: &ID2D1DeviceContext, renderer: &mut D2DRenderer, theme: &UiTheme) {
        if !self.visible() {
            return;
        }
        let thumb = self.thumb_rect();
        if thumb.height() <= 1.0 {
            return;
        }
        let mut color = theme.text_tertiary;
        color.a = if self.hovered || self.dragging {
            0.70
        } else {
            0.40
        };
        let radius = thumb.width() * 0.5;
        fill_round_rect(ctx, renderer, thumb, radius, color);
    }
}

// ===========================================================================
// 1. HomeView
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HomeQuickAccessItem {
    pub name: String,
    pub path: String,
    pub parent_caption: String,
    pub icon_glyph: String,
    pub pinned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HomeListItem {
    pub name: String,
    pub full_path: String,
    pub parent_path: String,
    pub extension: String,
    pub modified_time: u64,
    pub size_bytes: u64,
    pub attributes: u32,
    pub is_directory: bool,
    pub is_cloud_placeholder: bool,
    pub pinned: bool,
}

#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct HomeViewCallbacks {
    pub on_open_folder: Option<Box<dyn Fn(&str)>>,
    pub on_open_file: Option<Box<dyn Fn(&str)>>,
    pub on_selection_changed: Option<Box<dyn Fn(Option<&ExplorerFileItem>)>>,
    pub on_context_menu: Option<Box<dyn Fn(&str, POINT)>>,
    pub on_toggle_pin: Option<Box<dyn Fn(&str, bool)>>,
    pub on_request_repaint: Option<Box<dyn Fn()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HomeHitKind {
    #[default]
    None,
    HeaderQuickAccess,
    HeaderFavorites,
    HeaderRecent,
    QuickAccessCard,
    QuickAccessPin,
    FavoriteRow,
    RecentRow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct HomeHitResult {
    kind: HomeHitKind,
    index: i32,
}

#[derive(Debug, Clone, Copy, Default)]
struct HomeLayoutEntry {
    kind: HomeHitKind,
    index: i32,
    rect: RectF,
    pin_rect: RectF,
}

pub struct HomeView {
    callbacks: HomeViewCallbacks,
    bounds: RectF,
    scrollbar: SpecialViewScrollbar,
    quick_access: Vec<HomeQuickAccessItem>,
    favorites: Vec<HomeListItem>,
    recent: Vec<HomeListItem>,
    last_pinned_folders: Vec<String>,
    last_recent_folders: Vec<String>,
    last_favorite_items: Vec<HomeListItem>,
    quick_access_expanded: bool,
    favorites_expanded: bool,
    recent_expanded: bool,
    header_quick_access_rect: RectF,
    header_favorites_rect: RectF,
    header_recent_rect: RectF,
    recent_column_header_rect: RectF,
    recent_empty_rect: RectF,
    quick_access_cols: usize,
    layout_entries: Vec<HomeLayoutEntry>,
    content_height: f32,
    layout_dirty: bool,
    hovered: HomeHitResult,
    pressed: HomeHitResult,
    selected_kind: HomeHitKind,
    selected_index: i32,
}

impl Default for HomeView {
    fn default() -> Self {
        Self::new()
    }
}

impl HomeView {
    #[must_use]
    pub fn new() -> Self {
        Self {
            callbacks: HomeViewCallbacks::default(),
            bounds: RectF::default(),
            scrollbar: SpecialViewScrollbar::default(),
            quick_access: Vec::new(),
            favorites: Vec::new(),
            recent: Vec::new(),
            last_pinned_folders: Vec::new(),
            last_recent_folders: Vec::new(),
            last_favorite_items: Vec::new(),
            quick_access_expanded: true,
            favorites_expanded: true,
            recent_expanded: true,
            header_quick_access_rect: RectF::default(),
            header_favorites_rect: RectF::default(),
            header_recent_rect: RectF::default(),
            recent_column_header_rect: RectF::default(),
            recent_empty_rect: RectF::default(),
            quick_access_cols: 3,
            layout_entries: Vec::new(),
            content_height: 0.0,
            layout_dirty: true,
            hovered: HomeHitResult::default(),
            pressed: HomeHitResult::default(),
            selected_kind: HomeHitKind::None,
            selected_index: -1,
        }
    }

    pub fn set_callbacks(&mut self, callbacks: HomeViewCallbacks) {
        self.callbacks = callbacks;
    }

    pub fn set_quick_access_items(&mut self, items: Vec<HomeQuickAccessItem>) {
        let selected = self.selected_path();
        self.quick_access = items;
        self.after_items_replaced(&selected);
    }

    pub fn set_favorite_items(&mut self, items: Vec<HomeListItem>) {
        let selected = self.selected_path();
        self.favorites = items;
        self.after_items_replaced(&selected);
    }

    pub fn set_recent_items(&mut self, items: Vec<HomeListItem>) {
        let selected = self.selected_path();
        self.recent = items;
        self.after_items_replaced(&selected);
    }

    /// Lays the new items out, so that the next click hits what they show, and keeps
    /// `selected` selected or, when its section no longer has it, nothing.
    fn after_items_replaced(&mut self, selected: &str) {
        self.rebuild_layout();
        let len = match self.selected_kind {
            HomeHitKind::QuickAccessCard => self.quick_access.len(),
            HomeHitKind::FavoriteRow => self.favorites.len(),
            HomeHitKind::RecentRow => self.recent.len(),
            _ => 0,
        };
        let index = (0..len as i32)
            .find(|&i| windows_path_equal(&self.path_for_hit(self.selected_kind, i), selected));
        match index {
            Some(index) => self.selected_index = index,
            None => self.clear_selection(),
        }
    }

    pub fn populate_defaults(
        &mut self,
        pinned_folders: &[String],
        recent_folders: &[String],
        favorite_items: &[HomeListItem],
    ) {
        self.last_pinned_folders = pinned_folders.to_vec();
        self.last_recent_folders = recent_folders.to_vec();
        self.last_favorite_items = favorite_items.to_vec();

        let defaults = [
            (&FOLDERID_Desktop, "Desktop", K_GLYPH_DESKTOP),
            (&FOLDERID_Downloads, "Downloads", K_GLYPH_DOWNLOADS),
            (&FOLDERID_Documents, "Documents", K_GLYPH_DOCUMENTS),
            (&FOLDERID_Pictures, "Pictures", K_GLYPH_PICTURES),
            (&FOLDERID_Music, "Music", K_GLYPH_MUSIC),
            (&FOLDERID_Videos, "Videos", K_GLYPH_VIDEOS),
        ];

        let mut qa = Vec::new();
        for (folder_id, label, glyph) in defaults {
            let path = get_known_folder_path_safe(folder_id);
            if !path.is_empty() {
                qa.push(HomeQuickAccessItem {
                    name: label.to_owned(),
                    parent_caption: compact_parent_caption(&path),
                    path,
                    icon_glyph: glyph.to_owned(),
                    pinned: true,
                });
            }
        }
        for pinned in pinned_folders {
            if pinned.is_empty() || qa.iter().any(|item| windows_path_equal(&item.path, pinned)) {
                continue;
            }
            let name = file_name_of(pinned);
            qa.push(HomeQuickAccessItem {
                name: if name.is_empty() {
                    pinned.clone()
                } else {
                    name
                },
                parent_caption: compact_parent_caption(pinned),
                path: pinned.clone(),
                icon_glyph: K_GLYPH_FOLDER.to_owned(),
                pinned: true,
            });
        }

        let mut rec = Vec::new();
        for folder in recent_folders {
            if folder.is_empty() {
                continue;
            }
            let name = file_name_of(folder);
            rec.push(HomeListItem {
                name: if name.is_empty() {
                    folder.clone()
                } else {
                    name
                },
                full_path: folder.clone(),
                parent_path: parent_directory_of(folder),
                extension: String::new(),
                modified_time: 0,
                size_bytes: 0,
                attributes: 0,
                is_directory: true,
                is_cloud_placeholder: false,
                pinned: false,
            });
        }

        let selected = self.selected_path();
        self.quick_access = qa;
        self.favorites = favorite_items.to_vec();
        self.recent = rec;
        self.after_items_replaced(&selected);
    }

    pub fn refresh(&mut self) {
        let pinned = self.last_pinned_folders.clone();
        let recent = self.last_recent_folders.clone();
        let favs = self.last_favorite_items.clone();
        self.populate_defaults(&pinned, &recent, &favs);
    }

    pub fn set_bounds(&mut self, bounds: RectF) {
        if (self.bounds.left - bounds.left).abs() > 0.5
            || (self.bounds.top - bounds.top).abs() > 0.5
            || (self.bounds.right - bounds.right).abs() > 0.5
            || (self.bounds.bottom - bounds.bottom).abs() > 0.5
        {
            self.bounds = bounds;
            self.layout_dirty = true;
        }
    }

    #[must_use]
    pub const fn is_scrollbar_dragging(&self) -> bool {
        self.scrollbar.is_dragging()
    }

    #[must_use]
    pub fn total_item_count(&self) -> usize {
        self.quick_access.len() + self.favorites.len() + self.recent.len()
    }

    pub fn clear_selection(&mut self) {
        if self.selected_kind != HomeHitKind::None || self.selected_index != -1 {
            self.selected_kind = HomeHitKind::None;
            self.selected_index = -1;
            if let Some(cb) = &self.callbacks.on_selection_changed {
                cb(None);
            }
        }
    }

    #[must_use]
    pub fn selected_item(&self) -> Option<ExplorerFileItem> {
        self.build_file_item(self.selected_kind, self.selected_index)
    }

    #[must_use]
    pub fn selected_path(&self) -> String {
        self.path_for_hit(self.selected_kind, self.selected_index)
    }

    fn rebuild_layout(&mut self) {
        self.layout_dirty = false;
        self.layout_entries.clear();
        let left = 24.0;
        let width = (self.bounds.width() - 48.0).max(260.0);
        let right = left + width;
        let mut y = 14.0;

        // Section 1: Quick access
        self.header_quick_access_rect = RectF::new(left, y, right, y + 32.0);
        y += 38.0;
        if self.quick_access_expanded {
            let cols = if width >= 880.0 {
                3
            } else if width >= 540.0 {
                2
            } else {
                1
            };
            self.quick_access_cols = cols;
            let gap = 12.0;
            let card_w = (width - gap * (cols.saturating_sub(1) as f32)) / (cols as f32);
            let card_h = 68.0;
            for (idx, _) in self.quick_access.iter().enumerate() {
                let row = idx / cols;
                let col = idx % cols;
                let cx = left + (col as f32) * (card_w + gap);
                let cy = y + (row as f32) * (card_h + gap);
                let rect = RectF::new(cx, cy, cx + card_w, cy + card_h);
                let pin_rect = RectF::new(
                    rect.right - 30.0,
                    rect.top + 6.0,
                    rect.right - 6.0,
                    rect.top + 30.0,
                );
                self.layout_entries.push(HomeLayoutEntry {
                    kind: HomeHitKind::QuickAccessCard,
                    index: idx as i32,
                    rect,
                    pin_rect,
                });
            }
            if !self.quick_access.is_empty() {
                let rows = self.quick_access.len().div_ceil(cols);
                y += (rows as f32) * (card_h + gap) + 8.0;
            }
        }

        // Section 2: Favorites, shown only when there are any
        self.header_favorites_rect = RectF::default();
        if !self.favorites.is_empty() {
            self.header_favorites_rect = RectF::new(left, y, right, y + 32.0);
            y += 36.0;
            if self.favorites_expanded {
                for (idx, _) in self.favorites.iter().enumerate() {
                    let rect = RectF::new(left, y, right, y + 34.0);
                    self.layout_entries.push(HomeLayoutEntry {
                        kind: HomeHitKind::FavoriteRow,
                        index: idx as i32,
                        rect,
                        pin_rect: RectF::default(),
                    });
                    y += 36.0;
                }
                y += 10.0;
            }
        }

        // Section 3: Recent
        self.header_recent_rect = RectF::new(left, y, right, y + 32.0);
        y += 36.0;
        self.recent_column_header_rect = RectF::default();
        self.recent_empty_rect = RectF::default();
        if self.recent_expanded {
            if self.recent.is_empty() {
                self.recent_empty_rect = RectF::new(left, y, right, y + 40.0);
                y += 48.0;
            } else {
                self.recent_column_header_rect = RectF::new(left, y, right, y + 24.0);
                y += 28.0;
                for (idx, _) in self.recent.iter().enumerate() {
                    let rect = RectF::new(left, y, right, y + 34.0);
                    self.layout_entries.push(HomeLayoutEntry {
                        kind: HomeHitKind::RecentRow,
                        index: idx as i32,
                        rect,
                        pin_rect: RectF::default(),
                    });
                    y += 36.0;
                }
            }
        }

        self.content_height = y + 24.0;
        self.scrollbar.set_metrics(self.bounds, self.content_height);
    }

    fn hit_test(&self, x: f32, y: f32) -> HomeHitResult {
        if !point_in_rect(self.bounds, x, y) || self.scrollbar.hit_test_track(x, y) {
            return HomeHitResult::default();
        }
        let cx = x - self.bounds.left;
        let cy = y - self.bounds.top + self.scrollbar.offset();

        if point_in_rect(self.header_quick_access_rect, cx, cy) {
            return HomeHitResult {
                kind: HomeHitKind::HeaderQuickAccess,
                index: -1,
            };
        }
        if point_in_rect(self.header_favorites_rect, cx, cy) {
            return HomeHitResult {
                kind: HomeHitKind::HeaderFavorites,
                index: -1,
            };
        }
        if point_in_rect(self.header_recent_rect, cx, cy) {
            return HomeHitResult {
                kind: HomeHitKind::HeaderRecent,
                index: -1,
            };
        }
        for entry in &self.layout_entries {
            if entry.kind == HomeHitKind::QuickAccessCard && point_in_rect(entry.pin_rect, cx, cy) {
                return HomeHitResult {
                    kind: HomeHitKind::QuickAccessPin,
                    index: entry.index,
                };
            }
            if point_in_rect(entry.rect, cx, cy) {
                return HomeHitResult {
                    kind: entry.kind,
                    index: entry.index,
                };
            }
        }
        HomeHitResult::default()
    }

    fn select_item(&mut self, kind: HomeHitKind, index: i32, ensure_visible: bool) {
        self.selected_kind = kind;
        self.selected_index = index;
        if ensure_visible
            && let Some(entry) = self
                .layout_entries
                .iter()
                .find(|e| e.kind == kind && e.index == index)
        {
            self.scrollbar
                .ensure_visible(entry.rect.top, entry.rect.bottom, 16.0);
        }
        let item = self.build_file_item(kind, index);
        if let Some(cb) = &self.callbacks.on_selection_changed {
            cb(item.as_ref());
        }
        if let Some(cb) = &self.callbacks.on_request_repaint {
            cb();
        }
    }

    /// Names the item as well as its place: an action requested before the items changed must
    /// not reach the item that has taken the place.
    fn uia_item_key(&self, entry: &HomeLayoutEntry) -> String {
        let path = self.path_for_hit(entry.kind, entry.index);
        format!("home.{:?}.{}.{path}", entry.kind, entry.index)
    }

    fn activate_item(&self, kind: HomeHitKind, index: i32) {
        let idx = index as usize;
        match kind {
            HomeHitKind::QuickAccessCard => {
                if let Some(item) = self.quick_access.get(idx)
                    && let Some(cb) = &self.callbacks.on_open_folder
                {
                    cb(&item.path);
                }
            }
            HomeHitKind::FavoriteRow => {
                if let Some(item) = self.favorites.get(idx) {
                    if item.is_directory {
                        if let Some(cb) = &self.callbacks.on_open_folder {
                            cb(&item.full_path);
                        }
                    } else if let Some(cb) = &self.callbacks.on_open_file {
                        cb(&item.full_path);
                    }
                }
            }
            HomeHitKind::RecentRow => {
                if let Some(item) = self.recent.get(idx) {
                    if item.is_directory {
                        if let Some(cb) = &self.callbacks.on_open_folder {
                            cb(&item.full_path);
                        }
                    } else if let Some(cb) = &self.callbacks.on_open_file {
                        cb(&item.full_path);
                    }
                }
            }
            _ => {}
        }
    }

    fn build_file_item(&self, kind: HomeHitKind, index: i32) -> Option<ExplorerFileItem> {
        if index < 0 {
            return None;
        }
        let idx = index as usize;
        match kind {
            HomeHitKind::QuickAccessCard => {
                self.quick_access.get(idx).map(|item| ExplorerFileItem {
                    name: item.name.clone(),
                    full_path: item.path.clone(),
                    parent_path: parent_directory_of(&item.path),
                    extension: String::new(),
                    type_label: "File folder".to_owned(),
                    is_directory: true,
                    ..Default::default()
                })
            }
            HomeHitKind::FavoriteRow => self.favorites.get(idx).map(home_list_to_explorer),
            HomeHitKind::RecentRow => self.recent.get(idx).map(home_list_to_explorer),
            _ => None,
        }
    }

    fn path_for_hit(&self, kind: HomeHitKind, index: i32) -> String {
        if index < 0 {
            return String::new();
        }
        let idx = index as usize;
        match kind {
            HomeHitKind::QuickAccessCard | HomeHitKind::QuickAccessPin => self
                .quick_access
                .get(idx)
                .map(|i| i.path.clone())
                .unwrap_or_default(),
            HomeHitKind::FavoriteRow => self
                .favorites
                .get(idx)
                .map(|i| i.full_path.clone())
                .unwrap_or_default(),
            HomeHitKind::RecentRow => self
                .recent
                .get(idx)
                .map(|i| i.full_path.clone())
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    pub fn render(
        &mut self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        base_theme: &UiTheme,
        icon_cache: Option<&mut IconCache>,
    ) {
        if self.layout_dirty {
            self.rebuild_layout();
        }
        let theme = resolve_effective_theme(base_theme);
        fill_solid_rect(ctx, renderer, self.bounds, theme.content_layer);
        // SAFETY: Pushing axis-aligned clip for scrolled HomeView content.
        unsafe {
            ctx.PushAxisAlignedClip(
                &to_d2d_rect(self.bounds),
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
        }

        let scroll = self.scrollbar.offset();
        let ox = self.bounds.left;
        let oy = self.bounds.top - scroll;

        let mut icon_cache_opt = icon_cache;

        let (Some(section_fmt), Some(body_fmt), Some(caption_fmt), Some(glyph_fmt)) = (
            renderer.get_text_format(TextStyle::Subtitle).cloned(),
            renderer.get_text_format(TextStyle::Body).cloned(),
            renderer.get_text_format(TextStyle::Caption).cloned(),
            renderer.get_text_format(TextStyle::Icon16).cloned(),
        ) else {
            // SAFETY: Popping clip pushed above.
            unsafe {
                ctx.PopAxisAlignedClip();
            }
            return;
        };

        // Section headers
        for (rect, title, expanded) in [
            (
                self.header_quick_access_rect,
                "Quick access",
                self.quick_access_expanded,
            ),
            (
                self.header_favorites_rect,
                "Favorites",
                self.favorites_expanded,
            ),
            (self.header_recent_rect, "Recent", self.recent_expanded),
        ] {
            let sr = offset_rect(rect, ox, oy);
            if rect.width() <= 0.0 || sr.bottom < self.bounds.top || sr.top > self.bounds.bottom {
                continue;
            }
            let chevron = if expanded {
                K_GLYPH_CHEVRON_DOWN
            } else {
                K_GLYPH_CHEVRON_RIGHT
            };
            draw_clipped_text(
                ctx,
                renderer,
                &glyph_fmt,
                chevron,
                to_d2d_rect(RectF::new(sr.left, sr.top + 6.0, sr.left + 18.0, sr.bottom)),
                theme.text_secondary,
            );
            draw_clipped_text(
                ctx,
                renderer,
                &section_fmt,
                title,
                to_d2d_rect(RectF::new(
                    sr.left + 22.0,
                    sr.top + 4.0,
                    sr.right,
                    sr.bottom,
                )),
                theme.text,
            );
        }

        // Empty placeholders
        if self.recent_expanded && self.recent.is_empty() && self.recent_empty_rect.width() > 0.0 {
            let r = offset_rect(self.recent_empty_rect, ox, oy);
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                "Folders you visit appear here automatically.",
                to_d2d_rect(r),
                theme.text_secondary,
            );
        }

        // Recent table column header
        if self.recent_expanded && !self.recent.is_empty() {
            let hr = offset_rect(self.recent_column_header_rect, ox, oy);
            let name_r = RectF::new(
                hr.left + 36.0,
                hr.top + 4.0,
                hr.left + hr.width() * 0.45,
                hr.bottom,
            );
            let loc_r = RectF::new(
                name_r.right + 12.0,
                hr.top + 4.0,
                hr.right - 140.0,
                hr.bottom,
            );
            let mod_r = RectF::new(hr.right - 132.0, hr.top + 4.0, hr.right - 8.0, hr.bottom);
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                "Name",
                to_d2d_rect(name_r),
                theme.text_secondary,
            );
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                "Location",
                to_d2d_rect(loc_r),
                theme.text_secondary,
            );
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                "Date modified",
                to_d2d_rect(mod_r),
                theme.text_secondary,
            );
        }

        for entry in &self.layout_entries {
            let r = offset_rect(entry.rect, ox, oy);
            if r.bottom < self.bounds.top || r.top > self.bounds.bottom {
                continue;
            }
            let is_selected =
                self.selected_kind == entry.kind && self.selected_index == entry.index;
            let is_hovered = self.hovered.kind == entry.kind && self.hovered.index == entry.index;

            match entry.kind {
                HomeHitKind::QuickAccessCard => {
                    let Some(card) = self.quick_access.get(entry.index as usize) else {
                        continue;
                    };
                    let fill = if is_selected {
                        theme.selection_fill
                    } else if is_hovered {
                        theme.control_hover
                    } else {
                        theme.card_fill
                    };
                    fill_round_rect(ctx, renderer, r, 8.0, fill);
                    let stroke = if is_selected {
                        theme.selection_stroke
                    } else {
                        theme.card_stroke
                    };
                    stroke_round_rect(ctx, renderer, r, 8.0, 1.0, stroke);

                    let icon_rect =
                        RectF::new(r.left + 14.0, r.top + 18.0, r.left + 46.0, r.top + 50.0);
                    let mut drew_icon = false;
                    if let Some(cache) = icon_cache_opt.as_deref_mut() {
                        cache.prefetch(K_FOLDER_ICON_KEY);
                        if let Some(bmp) = cache.get(ctx, K_FOLDER_ICON_KEY) {
                            // SAFETY: `bmp` is a live D2D bitmap bound to `ctx`.
                            unsafe {
                                ctx.DrawBitmap(
                                    &bmp,
                                    Some(&to_d2d_rect(icon_rect)),
                                    1.0,
                                    D2D1_INTERPOLATION_MODE_LINEAR,
                                    None,
                                    None,
                                );
                            }
                            drew_icon = true;
                        }
                    }
                    if !drew_icon {
                        let glyph = if card.icon_glyph.is_empty() {
                            K_GLYPH_FOLDER
                        } else {
                            card.icon_glyph.as_str()
                        };
                        draw_clipped_text(
                            ctx,
                            renderer,
                            &glyph_fmt,
                            glyph,
                            to_d2d_rect(icon_rect),
                            theme.accent,
                        );
                    }

                    draw_clipped_text(
                        ctx,
                        renderer,
                        &body_fmt,
                        &card.name,
                        to_d2d_rect(RectF::new(
                            r.left + 58.0,
                            r.top + 14.0,
                            r.right - 34.0,
                            r.top + 36.0,
                        )),
                        theme.text,
                    );
                    draw_clipped_text(
                        ctx,
                        renderer,
                        &caption_fmt,
                        &card.parent_caption,
                        to_d2d_rect(RectF::new(
                            r.left + 58.0,
                            r.top + 36.0,
                            r.right - 34.0,
                            r.bottom - 10.0,
                        )),
                        theme.text_secondary,
                    );
                    if card.pinned {
                        let pr = offset_rect(entry.pin_rect, ox, oy);
                        draw_clipped_text(
                            ctx,
                            renderer,
                            &glyph_fmt,
                            K_GLYPH_PIN,
                            to_d2d_rect(pr),
                            theme.text_secondary,
                        );
                    }
                }
                HomeHitKind::FavoriteRow | HomeHitKind::RecentRow => {
                    let item = if entry.kind == HomeHitKind::FavoriteRow {
                        self.favorites.get(entry.index as usize)
                    } else {
                        self.recent.get(entry.index as usize)
                    };
                    let Some(item) = item else {
                        continue;
                    };
                    if is_selected || is_hovered {
                        let fill = if is_selected {
                            theme.selection_fill
                        } else {
                            theme.hover_overlay
                        };
                        fill_round_rect(ctx, renderer, r, 6.0, fill);
                    }
                    let icon_rect =
                        RectF::new(r.left + 8.0, r.top + 7.0, r.left + 28.0, r.top + 27.0);
                    let mut drew = false;
                    let icon_key = if item.is_directory {
                        K_FOLDER_ICON_KEY.to_owned()
                    } else {
                        icon_key_for_extension(&item.extension)
                    };
                    if let Some(cache) = icon_cache_opt.as_deref_mut() {
                        cache.prefetch(&icon_key);
                        if let Some(bmp) = cache.get(ctx, &icon_key) {
                            // SAFETY: `bmp` is a live D2D bitmap bound to `ctx`.
                            unsafe {
                                ctx.DrawBitmap(
                                    &bmp,
                                    Some(&to_d2d_rect(icon_rect)),
                                    1.0,
                                    D2D1_INTERPOLATION_MODE_LINEAR,
                                    None,
                                    None,
                                );
                            }
                            drew = true;
                        }
                    }
                    if !drew {
                        let glyph = if item.is_directory {
                            K_GLYPH_FOLDER
                        } else {
                            K_GLYPH_FILE
                        };
                        draw_clipped_text(
                            ctx,
                            renderer,
                            &glyph_fmt,
                            glyph,
                            to_d2d_rect(icon_rect),
                            theme.accent,
                        );
                    }
                    let name_right = r.left + r.width() * 0.45;
                    draw_clipped_text(
                        ctx,
                        renderer,
                        &body_fmt,
                        &item.name,
                        to_d2d_rect(RectF::new(
                            r.left + 36.0,
                            r.top + 7.0,
                            name_right,
                            r.bottom - 4.0,
                        )),
                        theme.text,
                    );
                    draw_clipped_text(
                        ctx,
                        renderer,
                        &caption_fmt,
                        &item.parent_path,
                        to_d2d_rect(RectF::new(
                            name_right + 12.0,
                            r.top + 8.0,
                            r.right - 140.0,
                            r.bottom - 4.0,
                        )),
                        theme.text_secondary,
                    );
                    let right_text = if entry.kind == HomeHitKind::FavoriteRow && item.pinned {
                        K_GLYPH_STAR_SOLID.to_owned()
                    } else {
                        format_filetime(item.modified_time)
                    };
                    draw_clipped_text(
                        ctx,
                        renderer,
                        &caption_fmt,
                        &right_text,
                        to_d2d_rect(RectF::new(
                            r.right - 132.0,
                            r.top + 8.0,
                            r.right - 8.0,
                            r.bottom - 4.0,
                        )),
                        theme.text_secondary,
                    );
                }
                _ => {}
            }
        }

        // SAFETY: Popping clip before rendering overlay scrollbar.
        unsafe {
            ctx.PopAxisAlignedClip();
        }
        self.scrollbar.render(ctx, renderer, &theme);
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        if self.scrollbar.is_dragging() {
            return self.scrollbar.on_mouse_move(x, y);
        }
        let sb_changed = self.scrollbar.on_mouse_move(x, y);
        let hit = self.hit_test(x, y);
        let changed = hit != self.hovered || sb_changed;
        self.hovered = hit;
        changed
    }

    pub fn on_mouse_leave(&mut self) -> bool {
        let sb = self.scrollbar.on_mouse_leave();
        let changed = self.hovered.kind != HomeHitKind::None || sb;
        self.hovered = HomeHitResult::default();
        self.pressed = HomeHitResult::default();
        changed
    }

    pub fn on_lbutton_down(&mut self, x: f32, y: f32, _ctrl_down: bool, _shift_down: bool) -> bool {
        if !point_in_rect(self.bounds, x, y) {
            return false;
        }
        if self.scrollbar.on_lbutton_down(x, y) {
            return true;
        }
        let hit = self.hit_test(x, y);
        self.pressed = hit;
        match hit.kind {
            HomeHitKind::HeaderQuickAccess => {
                self.quick_access_expanded = !self.quick_access_expanded;
                self.layout_dirty = true;
                true
            }
            HomeHitKind::HeaderFavorites => {
                self.favorites_expanded = !self.favorites_expanded;
                self.layout_dirty = true;
                true
            }
            HomeHitKind::HeaderRecent => {
                self.recent_expanded = !self.recent_expanded;
                self.layout_dirty = true;
                true
            }
            HomeHitKind::QuickAccessPin => {
                let idx = hit.index as usize;
                if let Some(item) = self.quick_access.get(idx)
                    && let Some(cb) = &self.callbacks.on_toggle_pin
                {
                    cb(&item.path, !item.pinned);
                }
                true
            }
            HomeHitKind::QuickAccessCard | HomeHitKind::FavoriteRow | HomeHitKind::RecentRow => {
                self.select_item(hit.kind, hit.index, false);
                true
            }
            HomeHitKind::None => {
                self.clear_selection();
                false
            }
        }
    }

    pub fn on_lbutton_up(&mut self, _x: f32, _y: f32) -> bool {
        let sb = self.scrollbar.on_lbutton_up();
        self.pressed = HomeHitResult::default();
        sb
    }

    pub fn on_lbutton_dblclk(&mut self, x: f32, y: f32) -> bool {
        let hit = self.hit_test(x, y);
        match hit.kind {
            // The first click selected its item, which may have moved away since.
            HomeHitKind::QuickAccessCard | HomeHitKind::FavoriteRow | HomeHitKind::RecentRow
                if (hit.kind, hit.index) == (self.selected_kind, self.selected_index) =>
            {
                self.activate_item(hit.kind, hit.index);
                true
            }
            _ => false,
        }
    }

    pub fn on_rbutton_up(&mut self, x: f32, y: f32, screen_pt: POINT) -> bool {
        let hit = self.hit_test(x, y);
        if matches!(
            hit.kind,
            HomeHitKind::QuickAccessCard | HomeHitKind::FavoriteRow | HomeHitKind::RecentRow
        ) {
            self.select_item(hit.kind, hit.index, false);
            let path = self.path_for_hit(hit.kind, hit.index);
            if !path.is_empty()
                && let Some(cb) = &self.callbacks.on_context_menu
            {
                cb(&path, screen_pt);
            }
            return true;
        }
        false
    }

    pub fn on_mouse_wheel(&mut self, x: f32, y: f32, wheel_delta: i32) -> bool {
        point_in_rect(self.bounds, x, y) && self.scrollbar.scroll_by_wheel(wheel_delta, 56.0)
    }

    pub fn on_key_down(&mut self, vk: u16) -> bool {
        if self.layout_entries.is_empty() {
            return false;
        }
        let current = self
            .layout_entries
            .iter()
            .position(|e| e.kind == self.selected_kind && e.index == self.selected_index);
        let next = match vk as i32 {
            x if x == VK_RETURN.0 as i32 => {
                if let Some(pos) = current {
                    let entry = self.layout_entries[pos];
                    self.activate_item(entry.kind, entry.index);
                    return true;
                }
                return false;
            }
            x if x == VK_HOME.0 as i32 => 0,
            x if x == VK_END.0 as i32 => self.layout_entries.len().saturating_sub(1),
            x if x == VK_RIGHT.0 as i32 => {
                current.map_or(0, |p| (p + 1).min(self.layout_entries.len() - 1))
            }
            x if x == VK_LEFT.0 as i32 => current.map_or(0, |p| p.saturating_sub(1)),
            x if x == VK_DOWN.0 as i32 => {
                let step = if self.selected_kind == HomeHitKind::QuickAccessCard {
                    self.quick_access_cols.max(1)
                } else {
                    1
                };
                current.map_or(0, |p| (p + step).min(self.layout_entries.len() - 1))
            }
            x if x == VK_UP.0 as i32 => {
                let step = if self.selected_kind == HomeHitKind::QuickAccessCard {
                    self.quick_access_cols.max(1)
                } else {
                    1
                };
                current.map_or(0, |p| p.saturating_sub(step))
            }
            _ => return false,
        };
        let entry = self.layout_entries[next];
        self.select_item(entry.kind, entry.index, true);
        true
    }

    pub fn collect_uia_nodes(
        &self,
        out: &mut Vec<UiaSurfaceNodeDesc>,
        focus_key: &mut Option<String>,
    ) {
        let mut pane = UiaSurfaceNodeDesc::new("view.home", "Home", UIA_CONTROL_PANE, self.bounds);
        pane.automation_id = "HomeView".to_owned();
        out.push(pane);

        let ox = self.bounds.left;
        let oy = self.bounds.top - self.scrollbar.offset();
        for (hkey, title, rect, expanded) in [
            (
                "home.header.quick_access",
                "Quick access",
                self.header_quick_access_rect,
                self.quick_access_expanded,
            ),
            (
                "home.header.favorites",
                "Favorites",
                self.header_favorites_rect,
                self.favorites_expanded,
            ),
            (
                "home.header.recent",
                "Recent",
                self.header_recent_rect,
                self.recent_expanded,
            ),
        ] {
            if rect.width() <= 0.0 {
                continue;
            }
            let mut hnode =
                UiaSurfaceNodeDesc::new(hkey, title, UIA_CONTROL_BUTTON, offset_rect(rect, ox, oy));
            hnode.parent_key = "view.home".to_owned();
            hnode.has_expand_collapse = true;
            hnode.expanded = expanded;
            out.push(hnode);
        }

        for entry in &self.layout_entries {
            let sr = offset_rect(entry.rect, ox, oy);
            if sr.bottom < self.bounds.top || sr.top > self.bounds.bottom {
                continue;
            }
            let (name, path) = match entry.kind {
                HomeHitKind::QuickAccessCard => self
                    .quick_access
                    .get(entry.index as usize)
                    .map(|q| (q.name.clone(), q.path.clone()))
                    .unwrap_or_default(),
                HomeHitKind::FavoriteRow => self
                    .favorites
                    .get(entry.index as usize)
                    .map(|f| (f.name.clone(), f.full_path.clone()))
                    .unwrap_or_default(),
                HomeHitKind::RecentRow => self
                    .recent
                    .get(entry.index as usize)
                    .map(|r| (r.name.clone(), r.full_path.clone()))
                    .unwrap_or_default(),
                _ => continue,
            };
            let key = self.uia_item_key(entry);
            let selected = self.selected_kind == entry.kind && self.selected_index == entry.index;
            if selected {
                *focus_key = Some(key.clone());
            }
            let mut node = UiaSurfaceNodeDesc::new(key, name, UIA_CONTROL_LIST_ITEM, sr);
            node.parent_key = "view.home".to_owned();
            node.value = path;
            node.selected = selected;
            out.push(node);
        }
    }

    pub fn handle_uia_action(&mut self, scope_hash: u64, kind: UiaNodeMutationKind) -> bool {
        if scope_hash == uia_hash_str("home.header.quick_access") {
            let next = match kind {
                UiaNodeMutationKind::Expand => true,
                UiaNodeMutationKind::Collapse => false,
                UiaNodeMutationKind::Invoke | UiaNodeMutationKind::Select => {
                    !self.quick_access_expanded
                }
                _ => return false,
            };
            if self.quick_access_expanded != next {
                self.quick_access_expanded = next;
                self.layout_dirty = true;
            }
            return true;
        }
        if scope_hash == uia_hash_str("home.header.favorites") {
            let next = match kind {
                UiaNodeMutationKind::Expand => true,
                UiaNodeMutationKind::Collapse => false,
                UiaNodeMutationKind::Invoke | UiaNodeMutationKind::Select => {
                    !self.favorites_expanded
                }
                _ => return false,
            };
            if self.favorites_expanded != next {
                self.favorites_expanded = next;
                self.layout_dirty = true;
            }
            return true;
        }
        if scope_hash == uia_hash_str("home.header.recent") {
            let next = match kind {
                UiaNodeMutationKind::Expand => true,
                UiaNodeMutationKind::Collapse => false,
                UiaNodeMutationKind::Invoke | UiaNodeMutationKind::Select => !self.recent_expanded,
                _ => return false,
            };
            if self.recent_expanded != next {
                self.recent_expanded = next;
                self.layout_dirty = true;
            }
            return true;
        }
        for entry in &self.layout_entries.clone() {
            let key = self.uia_item_key(entry);
            if uia_hash_str(&key) == scope_hash {
                match kind {
                    UiaNodeMutationKind::Invoke => {
                        self.select_item(entry.kind, entry.index, true);
                        self.activate_item(entry.kind, entry.index);
                        return true;
                    }
                    UiaNodeMutationKind::Select
                    | UiaNodeMutationKind::AddToSelection
                    | UiaNodeMutationKind::SetFocus
                    | UiaNodeMutationKind::ScrollIntoView => {
                        self.select_item(entry.kind, entry.index, true);
                        return true;
                    }
                    UiaNodeMutationKind::RemoveFromSelection => {
                        self.clear_selection();
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        false
    }

    pub fn invoke_uia_item(&mut self, section_kind: i32, index_in_section: i32) -> bool {
        let hit_kind = match section_kind {
            0 => HomeHitKind::QuickAccessCard,
            1 => HomeHitKind::FavoriteRow,
            2 => HomeHitKind::RecentRow,
            _ => return false,
        };
        self.select_item(hit_kind, index_in_section, true);
        self.activate_item(hit_kind, index_in_section);
        true
    }
}

fn home_list_to_explorer(item: &HomeListItem) -> ExplorerFileItem {
    ExplorerFileItem {
        name: item.name.clone(),
        full_path: item.full_path.clone(),
        parent_path: item.parent_path.clone(),
        extension: item.extension.clone(),
        type_label: describe_type_label(item.is_directory, &item.extension),
        size_bytes: item.size_bytes,
        allocated_size_bytes: item.size_bytes,
        modified_time: item.modified_time,
        attributes: item.attributes,
        is_directory: item.is_directory,
        is_cloud_placeholder: item.is_cloud_placeholder,
        ..Default::default()
    }
}

// ===========================================================================
// 2. ThisPcView
// ===========================================================================

#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct ThisPcViewCallbacks {
    pub on_open_path: Option<Box<dyn Fn(&str)>>,
    pub on_open_disk_map: Option<Box<dyn Fn(&str)>>,
    pub on_selection_changed: Option<Box<dyn Fn(Option<&ExplorerFileItem>)>>,
    pub on_context_menu: Option<Box<dyn Fn(&str, POINT)>>,
    pub on_request_repaint: Option<Box<dyn Fn()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ThisPcHitKind {
    #[default]
    None,
    HeaderDrives,
    HeaderFolders,
    DriveCard,
    DriveDiskMapButton,
    FolderCard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ThisPcHitResult {
    kind: ThisPcHitKind,
    index: i32,
}

#[derive(Debug, Clone, Copy, Default)]
struct DriveCardLayout {
    drive_index: usize,
    card_rect: RectF,
    disk_map_rect: RectF,
}

#[derive(Debug, Clone, Copy, Default)]
struct FolderCardLayout {
    folder_index: usize,
    card_rect: RectF,
}

pub struct ThisPcView {
    callbacks: ThisPcViewCallbacks,
    bounds: RectF,
    scrollbar: SpecialViewScrollbar,
    drives: Vec<DriveMetadata>,
    folders: Vec<HomeQuickAccessItem>,
    system_drive_letter: char,
    drives_expanded: bool,
    folders_expanded: bool,
    header_drives_rect: RectF,
    header_folders_rect: RectF,
    drive_layouts: Vec<DriveCardLayout>,
    folder_layouts: Vec<FolderCardLayout>,
    drive_cols: usize,
    content_height: f32,
    layout_dirty: bool,
    hovered: ThisPcHitResult,
    pressed: ThisPcHitResult,
    selected_kind: ThisPcHitKind,
    selected_index: i32,
}

impl Default for ThisPcView {
    fn default() -> Self {
        Self::new()
    }
}

impl ThisPcView {
    #[must_use]
    pub fn new() -> Self {
        let sys = default_system_drive_root();
        let letter = sys
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or('C');
        Self {
            callbacks: ThisPcViewCallbacks::default(),
            bounds: RectF::default(),
            scrollbar: SpecialViewScrollbar::default(),
            drives: Vec::new(),
            folders: Vec::new(),
            system_drive_letter: letter,
            drives_expanded: true,
            folders_expanded: true,
            header_drives_rect: RectF::default(),
            header_folders_rect: RectF::default(),
            drive_layouts: Vec::new(),
            folder_layouts: Vec::new(),
            drive_cols: 3,
            content_height: 0.0,
            layout_dirty: true,
            hovered: ThisPcHitResult::default(),
            pressed: ThisPcHitResult::default(),
            selected_kind: ThisPcHitKind::None,
            selected_index: -1,
        }
    }

    pub fn set_callbacks(&mut self, callbacks: ThisPcViewCallbacks) {
        self.callbacks = callbacks;
    }

    pub fn refresh_drives(&mut self) {
        let selected = self.selected_path();
        self.drives = query_all_drive_metadata();
        let defaults = [
            (&FOLDERID_Desktop, "Desktop", K_GLYPH_DESKTOP),
            (&FOLDERID_Downloads, "Downloads", K_GLYPH_DOWNLOADS),
            (&FOLDERID_Documents, "Documents", K_GLYPH_DOCUMENTS),
            (&FOLDERID_Pictures, "Pictures", K_GLYPH_PICTURES),
            (&FOLDERID_Music, "Music", K_GLYPH_MUSIC),
            (&FOLDERID_Videos, "Videos", K_GLYPH_VIDEOS),
        ];
        self.folders.clear();
        for (fid, label, glyph) in defaults {
            let path = get_known_folder_path_safe(fid);
            if !path.is_empty() {
                self.folders.push(HomeQuickAccessItem {
                    name: label.to_owned(),
                    parent_caption: compact_parent_caption(&path),
                    path,
                    icon_glyph: glyph.to_owned(),
                    pinned: false,
                });
            }
        }
        self.after_items_replaced(&selected);
    }

    pub fn set_drives(&mut self, drives: Vec<DriveMetadata>) {
        let selected = self.selected_path();
        self.drives = drives;
        self.after_items_replaced(&selected);
    }

    pub fn set_folders(&mut self, folders: Vec<HomeQuickAccessItem>) {
        let selected = self.selected_path();
        self.folders = folders;
        self.after_items_replaced(&selected);
    }

    /// See [`HomeView::after_items_replaced`].
    fn after_items_replaced(&mut self, selected: &str) {
        self.rebuild_layout();
        let len = match self.selected_kind {
            ThisPcHitKind::DriveCard => self.drives.len(),
            ThisPcHitKind::FolderCard => self.folders.len(),
            _ => 0,
        };
        let index = (0..len as i32)
            .find(|&i| windows_path_equal(&self.path_for_hit(self.selected_kind, i), selected));
        match index {
            Some(index) => self.selected_index = index,
            None => self.clear_selection(),
        }
    }

    fn uia_item_key(&self, kind: ThisPcHitKind, index: usize) -> String {
        let path = self.path_for_hit(kind, index as i32);
        format!("thispc.{kind:?}.{index}.{path}")
    }

    #[must_use]
    pub fn drives(&self) -> &[DriveMetadata] {
        &self.drives
    }

    pub fn set_bounds(&mut self, bounds: RectF) {
        if (self.bounds.left - bounds.left).abs() > 0.5
            || (self.bounds.top - bounds.top).abs() > 0.5
            || (self.bounds.right - bounds.right).abs() > 0.5
            || (self.bounds.bottom - bounds.bottom).abs() > 0.5
        {
            self.bounds = bounds;
            self.layout_dirty = true;
        }
    }

    #[must_use]
    pub const fn is_scrollbar_dragging(&self) -> bool {
        self.scrollbar.is_dragging()
    }

    pub fn clear_selection(&mut self) {
        if self.selected_kind != ThisPcHitKind::None || self.selected_index != -1 {
            self.selected_kind = ThisPcHitKind::None;
            self.selected_index = -1;
            if let Some(cb) = &self.callbacks.on_selection_changed {
                cb(None);
            }
        }
    }

    #[must_use]
    pub fn selected_item(&self) -> Option<ExplorerFileItem> {
        self.build_file_item(self.selected_kind, self.selected_index)
    }

    #[must_use]
    pub fn selected_path(&self) -> String {
        self.path_for_hit(self.selected_kind, self.selected_index)
    }

    fn is_system_drive(&self, drive: &DriveMetadata) -> bool {
        drive
            .root_path
            .chars()
            .next()
            .is_some_and(|c| c.to_ascii_uppercase() == self.system_drive_letter)
    }

    fn rebuild_layout(&mut self) {
        self.layout_dirty = false;
        self.drive_layouts.clear();
        self.folder_layouts.clear();

        let left = 24.0;
        let width = (self.bounds.width() - 48.0).max(260.0);
        let right = left + width;
        let mut y = 14.0;

        self.header_drives_rect = RectF::new(left, y, right, y + 32.0);
        y += 38.0;

        let cols = if width >= 920.0 {
            3
        } else if width >= 580.0 {
            2
        } else {
            1
        };
        self.drive_cols = cols;
        let gap = 12.0;
        let card_w = (width - gap * (cols.saturating_sub(1) as f32)) / (cols as f32);

        if self.drives_expanded {
            let card_h = 84.0;
            for (idx, _) in self.drives.iter().enumerate() {
                let row = idx / cols;
                let col = idx % cols;
                let cx = left + (col as f32) * (card_w + gap);
                let cy = y + (row as f32) * (card_h + gap);
                let card_rect = RectF::new(cx, cy, cx + card_w, cy + card_h);
                let disk_map_rect = RectF::new(
                    card_rect.right - 82.0,
                    card_rect.top + 8.0,
                    card_rect.right - 8.0,
                    card_rect.top + 30.0,
                );
                self.drive_layouts.push(DriveCardLayout {
                    drive_index: idx,
                    card_rect,
                    disk_map_rect,
                });
            }
            if !self.drives.is_empty() {
                let rows = self.drives.len().div_ceil(cols);
                y += (rows as f32) * (card_h + gap) + 12.0;
            }
        }

        self.header_folders_rect = RectF::new(left, y, right, y + 32.0);
        y += 38.0;
        if self.folders_expanded {
            let card_h = 62.0;
            for (idx, _) in self.folders.iter().enumerate() {
                let row = idx / cols;
                let col = idx % cols;
                let cx = left + (col as f32) * (card_w + gap);
                let cy = y + (row as f32) * (card_h + gap);
                self.folder_layouts.push(FolderCardLayout {
                    folder_index: idx,
                    card_rect: RectF::new(cx, cy, cx + card_w, cy + card_h),
                });
            }
            if !self.folders.is_empty() {
                let rows = self.folders.len().div_ceil(cols);
                y += (rows as f32) * (card_h + gap) + 8.0;
            }
        }

        self.content_height = y + 24.0;
        self.scrollbar.set_metrics(self.bounds, self.content_height);
    }

    fn hit_test(&self, x: f32, y: f32) -> ThisPcHitResult {
        if !point_in_rect(self.bounds, x, y) || self.scrollbar.hit_test_track(x, y) {
            return ThisPcHitResult::default();
        }
        let cx = x - self.bounds.left;
        let cy = y - self.bounds.top + self.scrollbar.offset();
        if point_in_rect(self.header_drives_rect, cx, cy) {
            return ThisPcHitResult {
                kind: ThisPcHitKind::HeaderDrives,
                index: -1,
            };
        }
        if point_in_rect(self.header_folders_rect, cx, cy) {
            return ThisPcHitResult {
                kind: ThisPcHitKind::HeaderFolders,
                index: -1,
            };
        }
        for dl in &self.drive_layouts {
            if point_in_rect(dl.disk_map_rect, cx, cy) {
                return ThisPcHitResult {
                    kind: ThisPcHitKind::DriveDiskMapButton,
                    index: dl.drive_index as i32,
                };
            }
            if point_in_rect(dl.card_rect, cx, cy) {
                return ThisPcHitResult {
                    kind: ThisPcHitKind::DriveCard,
                    index: dl.drive_index as i32,
                };
            }
        }
        for fl in &self.folder_layouts {
            if point_in_rect(fl.card_rect, cx, cy) {
                return ThisPcHitResult {
                    kind: ThisPcHitKind::FolderCard,
                    index: fl.folder_index as i32,
                };
            }
        }
        ThisPcHitResult::default()
    }

    fn select_item(&mut self, kind: ThisPcHitKind, index: i32, ensure_visible: bool) {
        self.selected_kind = kind;
        self.selected_index = index;
        if ensure_visible {
            let rect = match kind {
                ThisPcHitKind::DriveCard => self
                    .drive_layouts
                    .iter()
                    .find(|d| d.drive_index as i32 == index)
                    .map(|d| d.card_rect),
                ThisPcHitKind::FolderCard => self
                    .folder_layouts
                    .iter()
                    .find(|f| f.folder_index as i32 == index)
                    .map(|f| f.card_rect),
                _ => None,
            };
            if let Some(r) = rect {
                self.scrollbar.ensure_visible(r.top, r.bottom, 16.0);
            }
        }
        let item = self.build_file_item(kind, index);
        if let Some(cb) = &self.callbacks.on_selection_changed {
            cb(item.as_ref());
        }
        if let Some(cb) = &self.callbacks.on_request_repaint {
            cb();
        }
    }

    fn build_file_item(&self, kind: ThisPcHitKind, index: i32) -> Option<ExplorerFileItem> {
        if index < 0 {
            return None;
        }
        let idx = index as usize;
        match kind {
            ThisPcHitKind::DriveCard | ThisPcHitKind::DriveDiskMapButton => {
                self.drives.get(idx).map(|d| ExplorerFileItem {
                    name: d.display_name(),
                    full_path: d.root_path.clone(),
                    type_label: if d.is_ntfs() {
                        "Local Disk (NTFS)".to_owned()
                    } else {
                        "Drive".to_owned()
                    },
                    size_bytes: d.total_bytes,
                    allocated_size_bytes: d.used_bytes,
                    is_directory: true,
                    ..Default::default()
                })
            }
            ThisPcHitKind::FolderCard => self.folders.get(idx).map(|f| ExplorerFileItem {
                name: f.name.clone(),
                full_path: f.path.clone(),
                parent_path: parent_directory_of(&f.path),
                type_label: "File folder".to_owned(),
                is_directory: true,
                ..Default::default()
            }),
            _ => None,
        }
    }

    fn path_for_hit(&self, kind: ThisPcHitKind, index: i32) -> String {
        if index < 0 {
            return String::new();
        }
        let idx = index as usize;
        match kind {
            ThisPcHitKind::DriveCard | ThisPcHitKind::DriveDiskMapButton => self
                .drives
                .get(idx)
                .map(|d| d.root_path.clone())
                .unwrap_or_default(),
            ThisPcHitKind::FolderCard => self
                .folders
                .get(idx)
                .map(|f| f.path.clone())
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    pub fn render(
        &mut self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        base_theme: &UiTheme,
        icon_cache: Option<&mut IconCache>,
    ) {
        if self.layout_dirty {
            self.rebuild_layout();
        }
        let theme = resolve_effective_theme(base_theme);
        fill_solid_rect(ctx, renderer, self.bounds, theme.content_layer);
        // SAFETY: Pushing axis-aligned clip for scrolled ThisPcView.
        unsafe {
            ctx.PushAxisAlignedClip(
                &to_d2d_rect(self.bounds),
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
        }

        let ox = self.bounds.left;
        let oy = self.bounds.top - self.scrollbar.offset();
        let mut icon_cache_opt = icon_cache;

        let (Some(section_fmt), Some(body_fmt), Some(caption_fmt), Some(glyph_fmt)) = (
            renderer.get_text_format(TextStyle::Subtitle).cloned(),
            renderer.get_text_format(TextStyle::Body).cloned(),
            renderer.get_text_format(TextStyle::Caption).cloned(),
            renderer.get_text_format(TextStyle::Icon16).cloned(),
        ) else {
            // SAFETY: Popping clip.
            unsafe {
                ctx.PopAxisAlignedClip();
            }
            return;
        };

        for (rect, label, expanded) in [
            (
                self.header_drives_rect,
                format!("Devices and drives ({})", self.drives.len()),
                self.drives_expanded,
            ),
            (
                self.header_folders_rect,
                format!("Folders ({})", self.folders.len()),
                self.folders_expanded,
            ),
        ] {
            let sr = offset_rect(rect, ox, oy);
            let chevron = if expanded {
                K_GLYPH_CHEVRON_DOWN
            } else {
                K_GLYPH_CHEVRON_RIGHT
            };
            draw_clipped_text(
                ctx,
                renderer,
                &glyph_fmt,
                chevron,
                to_d2d_rect(RectF::new(sr.left, sr.top + 6.0, sr.left + 18.0, sr.bottom)),
                theme.text_secondary,
            );
            draw_clipped_text(
                ctx,
                renderer,
                &section_fmt,
                &label,
                to_d2d_rect(RectF::new(
                    sr.left + 22.0,
                    sr.top + 4.0,
                    sr.right,
                    sr.bottom,
                )),
                theme.text,
            );
        }

        for dl in &self.drive_layouts {
            let Some(drive) = self.drives.get(dl.drive_index) else {
                continue;
            };
            let r = offset_rect(dl.card_rect, ox, oy);
            if r.bottom < self.bounds.top || r.top > self.bounds.bottom {
                continue;
            }
            let selected = self.selected_kind == ThisPcHitKind::DriveCard
                && self.selected_index == dl.drive_index as i32;
            let hovered = (self.hovered.kind == ThisPcHitKind::DriveCard
                || self.hovered.kind == ThisPcHitKind::DriveDiskMapButton)
                && self.hovered.index == dl.drive_index as i32;
            let fill = if selected {
                theme.selection_fill
            } else if hovered {
                theme.control_hover
            } else {
                theme.card_fill
            };
            fill_round_rect(ctx, renderer, r, 8.0, fill);
            let stroke = if selected {
                theme.selection_stroke
            } else {
                theme.card_stroke
            };
            stroke_round_rect(ctx, renderer, r, 8.0, 1.0, stroke);

            let icon_rect = RectF::new(r.left + 14.0, r.top + 16.0, r.left + 50.0, r.top + 52.0);
            let mut drew = false;
            if let Some(cache) = icon_cache_opt.as_deref_mut() {
                cache.prefetch(&drive.root_path);
                if let Some(bmp) = cache.get(ctx, &drive.root_path) {
                    // SAFETY: `bmp` is a live D2D bitmap bound to `ctx`.
                    unsafe {
                        ctx.DrawBitmap(
                            &bmp,
                            Some(&to_d2d_rect(icon_rect)),
                            1.0,
                            D2D1_INTERPOLATION_MODE_LINEAR,
                            None,
                            None,
                        );
                    }
                    drew = true;
                }
            }
            if !drew {
                let glyph = match drive.drive_type {
                    DRIVE_REMOVABLE_TYPE => K_GLYPH_DRIVE_REMOVABLE,
                    DRIVE_REMOTE_TYPE => K_GLYPH_DRIVE_NETWORK,
                    DRIVE_CDROM_TYPE => K_GLYPH_DRIVE_OPTICAL,
                    _ => K_GLYPH_DRIVE_FIXED,
                };
                draw_clipped_text(
                    ctx,
                    renderer,
                    &glyph_fmt,
                    glyph,
                    to_d2d_rect(icon_rect),
                    theme.accent,
                );
            }

            if self.is_system_drive(drive) {
                draw_clipped_text(
                    ctx,
                    renderer,
                    &caption_fmt,
                    K_GLYPH_SHIELD,
                    to_d2d_rect(RectF::new(
                        icon_rect.right - 12.0,
                        icon_rect.top - 4.0,
                        icon_rect.right + 6.0,
                        icon_rect.top + 14.0,
                    )),
                    theme.accent,
                );
            }

            draw_clipped_text(
                ctx,
                renderer,
                &body_fmt,
                &drive.display_name(),
                to_d2d_rect(RectF::new(
                    r.left + 60.0,
                    r.top + 10.0,
                    r.right - 90.0,
                    r.top + 32.0,
                )),
                theme.text,
            );

            // Disk Map quick-action pill
            let dmr = offset_rect(dl.disk_map_rect, ox, oy);
            let dm_hovered = self.hovered.kind == ThisPcHitKind::DriveDiskMapButton
                && self.hovered.index == dl.drive_index as i32;
            let dm_fill = if dm_hovered {
                theme.accent_hover
            } else {
                theme.control_fill
            };
            fill_round_rect(ctx, renderer, dmr, 5.0, dm_fill);
            let dm_text_col = if dm_hovered {
                theme.text_on_accent
            } else {
                theme.text
            };
            // SAFETY: Temporarily centering Disk Map button caption.
            unsafe {
                let _ = caption_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            }
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                "Disk Map",
                to_d2d_rect(RectF::new(dmr.left, dmr.top + 3.0, dmr.right, dmr.bottom)),
                dm_text_col,
            );
            // SAFETY: Restoring leading alignment on shared Caption format.
            unsafe {
                let _ = caption_fmt.SetTextAlignment(
                    windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_LEADING,
                );
            }

            // Capacity bar + caption
            let bar_r = RectF::new(r.left + 60.0, r.top + 42.0, r.right - 16.0, r.top + 52.0);
            fill_round_rect(ctx, renderer, bar_r, 3.0, theme.control_fill);
            if drive.space_known && drive.total_bytes > 0 {
                let ratio = drive.used_ratio() as f32;
                let fill_color = if ratio >= 0.90 {
                    theme.drive_bar_critical
                } else if ratio >= 0.75 {
                    theme.drive_bar_caution
                } else {
                    theme.drive_bar_normal
                };
                let fw = (bar_r.width() * ratio).max(4.0).min(bar_r.width());
                fill_round_rect(
                    ctx,
                    renderer,
                    RectF::new(bar_r.left, bar_r.top, bar_r.left + fw, bar_r.bottom),
                    3.0,
                    fill_color,
                );
                let cap = format!(
                    "{} free of {}",
                    format_size(drive.free_bytes),
                    format_size(drive.total_bytes)
                );
                draw_clipped_text(
                    ctx,
                    renderer,
                    &caption_fmt,
                    &cap,
                    to_d2d_rect(RectF::new(
                        r.left + 60.0,
                        r.top + 56.0,
                        r.right - 14.0,
                        r.bottom - 6.0,
                    )),
                    theme.text_secondary,
                );
            } else {
                draw_clipped_text(
                    ctx,
                    renderer,
                    &caption_fmt,
                    &drive.file_system,
                    to_d2d_rect(RectF::new(
                        r.left + 60.0,
                        r.top + 56.0,
                        r.right - 14.0,
                        r.bottom - 6.0,
                    )),
                    theme.text_secondary,
                );
            }
        }

        for fl in &self.folder_layouts {
            let Some(folder) = self.folders.get(fl.folder_index) else {
                continue;
            };
            let r = offset_rect(fl.card_rect, ox, oy);
            if r.bottom < self.bounds.top || r.top > self.bounds.bottom {
                continue;
            }
            let selected = self.selected_kind == ThisPcHitKind::FolderCard
                && self.selected_index == fl.folder_index as i32;
            let hovered = self.hovered.kind == ThisPcHitKind::FolderCard
                && self.hovered.index == fl.folder_index as i32;
            let fill = if selected {
                theme.selection_fill
            } else if hovered {
                theme.control_hover
            } else {
                theme.card_fill
            };
            fill_round_rect(ctx, renderer, r, 8.0, fill);
            stroke_round_rect(
                ctx,
                renderer,
                r,
                8.0,
                1.0,
                if selected {
                    theme.selection_stroke
                } else {
                    theme.card_stroke
                },
            );
            let icon_rect = RectF::new(r.left + 12.0, r.top + 15.0, r.left + 44.0, r.top + 47.0);
            let mut drew = false;
            if let Some(cache) = icon_cache_opt.as_deref_mut() {
                cache.prefetch(K_FOLDER_ICON_KEY);
                if let Some(bmp) = cache.get(ctx, K_FOLDER_ICON_KEY) {
                    // SAFETY: `bmp` is a live D2D bitmap bound to `ctx`.
                    unsafe {
                        ctx.DrawBitmap(
                            &bmp,
                            Some(&to_d2d_rect(icon_rect)),
                            1.0,
                            D2D1_INTERPOLATION_MODE_LINEAR,
                            None,
                            None,
                        );
                    }
                    drew = true;
                }
            }
            if !drew {
                let glyph = if folder.icon_glyph.is_empty() {
                    K_GLYPH_FOLDER
                } else {
                    folder.icon_glyph.as_str()
                };
                draw_clipped_text(
                    ctx,
                    renderer,
                    &glyph_fmt,
                    glyph,
                    to_d2d_rect(icon_rect),
                    theme.accent,
                );
            }
            draw_clipped_text(
                ctx,
                renderer,
                &body_fmt,
                &folder.name,
                to_d2d_rect(RectF::new(
                    r.left + 54.0,
                    r.top + 12.0,
                    r.right - 12.0,
                    r.top + 34.0,
                )),
                theme.text,
            );
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                &folder.parent_caption,
                to_d2d_rect(RectF::new(
                    r.left + 54.0,
                    r.top + 34.0,
                    r.right - 12.0,
                    r.bottom - 8.0,
                )),
                theme.text_secondary,
            );
        }

        // SAFETY: Popping clip pushed above.
        unsafe {
            ctx.PopAxisAlignedClip();
        }
        self.scrollbar.render(ctx, renderer, &theme);
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        if self.scrollbar.is_dragging() {
            return self.scrollbar.on_mouse_move(x, y);
        }
        let sb = self.scrollbar.on_mouse_move(x, y);
        let hit = self.hit_test(x, y);
        let changed = hit != self.hovered || sb;
        self.hovered = hit;
        changed
    }

    pub fn on_mouse_leave(&mut self) -> bool {
        let sb = self.scrollbar.on_mouse_leave();
        let changed = self.hovered.kind != ThisPcHitKind::None || sb;
        self.hovered = ThisPcHitResult::default();
        self.pressed = ThisPcHitResult::default();
        changed
    }

    pub fn on_lbutton_down(&mut self, x: f32, y: f32, _ctrl: bool, _shift: bool) -> bool {
        if !point_in_rect(self.bounds, x, y) {
            return false;
        }
        if self.scrollbar.on_lbutton_down(x, y) {
            return true;
        }
        let hit = self.hit_test(x, y);
        self.pressed = hit;
        match hit.kind {
            ThisPcHitKind::HeaderDrives => {
                self.drives_expanded = !self.drives_expanded;
                self.layout_dirty = true;
                true
            }
            ThisPcHitKind::HeaderFolders => {
                self.folders_expanded = !self.folders_expanded;
                self.layout_dirty = true;
                true
            }
            ThisPcHitKind::DriveDiskMapButton => {
                if let Some(drive) = self.drives.get(hit.index as usize)
                    && let Some(cb) = &self.callbacks.on_open_disk_map
                {
                    cb(&drive.root_path);
                }
                true
            }
            ThisPcHitKind::DriveCard | ThisPcHitKind::FolderCard => {
                self.select_item(hit.kind, hit.index, false);
                true
            }
            ThisPcHitKind::None => {
                self.clear_selection();
                false
            }
        }
    }

    pub fn on_lbutton_up(&mut self, _x: f32, _y: f32) -> bool {
        let sb = self.scrollbar.on_lbutton_up();
        self.pressed = ThisPcHitResult::default();
        sb
    }

    pub fn on_lbutton_dblclk(&mut self, x: f32, y: f32) -> bool {
        let hit = self.hit_test(x, y);
        // The first click selected its item, which may have moved away since.
        if (hit.kind, hit.index) != (self.selected_kind, self.selected_index) {
            return false;
        }
        match hit.kind {
            ThisPcHitKind::DriveCard => {
                if let Some(drive) = self.drives.get(hit.index as usize)
                    && let Some(cb) = &self.callbacks.on_open_path
                {
                    cb(&drive.root_path);
                }
                true
            }
            ThisPcHitKind::FolderCard => {
                if let Some(folder) = self.folders.get(hit.index as usize)
                    && let Some(cb) = &self.callbacks.on_open_path
                {
                    cb(&folder.path);
                }
                true
            }
            _ => false,
        }
    }

    pub fn on_rbutton_up(&mut self, x: f32, y: f32, screen_pt: POINT) -> bool {
        let hit = self.hit_test(x, y);
        if matches!(
            hit.kind,
            ThisPcHitKind::DriveCard | ThisPcHitKind::FolderCard
        ) {
            self.select_item(hit.kind, hit.index, false);
            let path = self.path_for_hit(hit.kind, hit.index);
            if !path.is_empty()
                && let Some(cb) = &self.callbacks.on_context_menu
            {
                cb(&path, screen_pt);
            }
            return true;
        }
        false
    }

    pub fn on_mouse_wheel(&mut self, x: f32, y: f32, wheel_delta: i32) -> bool {
        point_in_rect(self.bounds, x, y) && self.scrollbar.scroll_by_wheel(wheel_delta, 56.0)
    }

    pub fn on_key_down(&mut self, vk: u16) -> bool {
        let total_drives = self.drives.len();
        let total = total_drives + self.folders.len();
        if total == 0 {
            return false;
        }
        let current = match self.selected_kind {
            ThisPcHitKind::DriveCard => Some(self.selected_index as usize),
            ThisPcHitKind::FolderCard => Some(total_drives + self.selected_index as usize),
            _ => None,
        };
        let next = match vk as i32 {
            x if x == VK_RETURN.0 as i32 => {
                let path = self.selected_path();
                if !path.is_empty()
                    && let Some(cb) = &self.callbacks.on_open_path
                {
                    cb(&path);
                    return true;
                }
                return false;
            }
            x if x == VK_HOME.0 as i32 => 0,
            x if x == VK_END.0 as i32 => total - 1,
            x if x == VK_RIGHT.0 as i32 => current.map_or(0, |p| (p + 1).min(total - 1)),
            x if x == VK_LEFT.0 as i32 => current.map_or(0, |p| p.saturating_sub(1)),
            x if x == VK_DOWN.0 as i32 => {
                current.map_or(0, |p| (p + self.drive_cols.max(1)).min(total - 1))
            }
            x if x == VK_UP.0 as i32 => {
                current.map_or(0, |p| p.saturating_sub(self.drive_cols.max(1)))
            }
            _ => return false,
        };
        if next < total_drives {
            self.select_item(ThisPcHitKind::DriveCard, next as i32, true);
        } else {
            self.select_item(
                ThisPcHitKind::FolderCard,
                (next - total_drives) as i32,
                true,
            );
        }
        true
    }

    pub fn collect_uia_nodes(
        &self,
        out: &mut Vec<UiaSurfaceNodeDesc>,
        focus_key: &mut Option<String>,
    ) {
        let mut pane =
            UiaSurfaceNodeDesc::new("view.thispc", "This PC", UIA_CONTROL_PANE, self.bounds);
        pane.automation_id = "ThisPcView".to_owned();
        out.push(pane);

        let ox = self.bounds.left;
        let oy = self.bounds.top - self.scrollbar.offset();
        for dl in &self.drive_layouts {
            let sr = offset_rect(dl.card_rect, ox, oy);
            if sr.bottom < self.bounds.top || sr.top > self.bounds.bottom {
                continue;
            }
            if let Some(drive) = self.drives.get(dl.drive_index) {
                let key = self.uia_item_key(ThisPcHitKind::DriveCard, dl.drive_index);
                let selected = self.selected_kind == ThisPcHitKind::DriveCard
                    && self.selected_index == dl.drive_index as i32;
                if selected {
                    *focus_key = Some(key.clone());
                }
                let mut node =
                    UiaSurfaceNodeDesc::new(key, drive.display_name(), UIA_CONTROL_LIST_ITEM, sr);
                node.parent_key = "view.thispc".to_owned();
                node.value = drive.root_path.clone();
                node.selected = selected;
                out.push(node);
            }
        }
        for fl in &self.folder_layouts {
            let sr = offset_rect(fl.card_rect, ox, oy);
            if sr.bottom < self.bounds.top || sr.top > self.bounds.bottom {
                continue;
            }
            if let Some(folder) = self.folders.get(fl.folder_index) {
                let key = self.uia_item_key(ThisPcHitKind::FolderCard, fl.folder_index);
                let selected = self.selected_kind == ThisPcHitKind::FolderCard
                    && self.selected_index == fl.folder_index as i32;
                if selected {
                    *focus_key = Some(key.clone());
                }
                let mut node =
                    UiaSurfaceNodeDesc::new(key, folder.name.clone(), UIA_CONTROL_LIST_ITEM, sr);
                node.parent_key = "view.thispc".to_owned();
                node.value = folder.path.clone();
                node.selected = selected;
                out.push(node);
            }
        }
    }

    pub fn handle_uia_action(&mut self, scope_hash: u64, kind: UiaNodeMutationKind) -> bool {
        for dl in &self.drive_layouts.clone() {
            let key = self.uia_item_key(ThisPcHitKind::DriveCard, dl.drive_index);
            if uia_hash_str(&key) == scope_hash {
                let idx = dl.drive_index as i32;
                match kind {
                    UiaNodeMutationKind::Invoke => {
                        self.select_item(ThisPcHitKind::DriveCard, idx, true);
                        if let Some(d) = self.drives.get(dl.drive_index)
                            && let Some(ref cb) = self.callbacks.on_open_path
                        {
                            cb(&d.root_path);
                        }
                        return true;
                    }
                    UiaNodeMutationKind::Select
                    | UiaNodeMutationKind::AddToSelection
                    | UiaNodeMutationKind::SetFocus
                    | UiaNodeMutationKind::ScrollIntoView => {
                        self.select_item(ThisPcHitKind::DriveCard, idx, true);
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        for fl in &self.folder_layouts.clone() {
            let key = self.uia_item_key(ThisPcHitKind::FolderCard, fl.folder_index);
            if uia_hash_str(&key) == scope_hash {
                let idx = fl.folder_index as i32;
                match kind {
                    UiaNodeMutationKind::Invoke => {
                        self.select_item(ThisPcHitKind::FolderCard, idx, true);
                        if let Some(f) = self.folders.get(fl.folder_index)
                            && let Some(ref cb) = self.callbacks.on_open_path
                        {
                            cb(&f.path);
                        }
                        return true;
                    }
                    UiaNodeMutationKind::Select
                    | UiaNodeMutationKind::AddToSelection
                    | UiaNodeMutationKind::SetFocus
                    | UiaNodeMutationKind::ScrollIntoView => {
                        self.select_item(ThisPcHitKind::FolderCard, idx, true);
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        false
    }
}

// ===========================================================================
// 3. GalleryView
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GalleryTileSize {
    Small,
    #[default]
    Medium,
    Large,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GalleryMonthGroup {
    pub year: u16,
    pub month: u16,
    pub header_label: String,
    pub start_item_index: usize,
    pub item_count: usize,
}

#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct GalleryViewCallbacks {
    pub on_open_file: Option<Box<dyn Fn(&str)>>,
    pub on_selection_changed: Option<Box<dyn Fn(Option<&ExplorerFileItem>)>>,
    pub on_quick_look: Option<Box<dyn Fn(&ExplorerFileItem)>>,
    pub on_context_menu: Option<Box<dyn Fn(&str, POINT)>>,
    pub on_request_repaint: Option<Box<dyn Fn()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GalleryHitKind {
    #[default]
    None,
    SourcePill,
    RefreshButton,
    SizeSmall,
    SizeMedium,
    SizeLarge,
    Tile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct GalleryHitResult {
    kind: GalleryHitKind,
    index: i32,
}

#[derive(Debug, Clone, Copy, Default)]
struct GalleryGroupLayout {
    group_index: usize,
    header_top_y: f32,
    grid_top_y: f32,
    bottom_y: f32,
    rows: usize,
}

struct GalleryScanPayload {
    generation: u64,
    items: Vec<ExplorerFileItem>,
    groups: Vec<GalleryMonthGroup>,
}

pub struct GalleryView {
    callbacks: GalleryViewCallbacks,
    notify_hwnd: Arc<AtomicU64>,
    bounds: RectF,
    top_bar_rect: RectF,
    grid_viewport: RectF,
    scrollbar: SpecialViewScrollbar,
    custom_source_folders: Vec<String>,
    custom_source_label: String,
    include_downloads: bool,
    tile_size: GalleryTileSize,
    source_pill_rect: RectF,
    refresh_button_rect: RectF,
    size_segmented_rect: RectF,
    size_small_rect: RectF,
    size_medium_rect: RectF,
    size_large_rect: RectF,
    items: Vec<ExplorerFileItem>,
    groups: Vec<GalleryMonthGroup>,
    group_layouts: Vec<GalleryGroupLayout>,
    grid_cols: usize,
    grid_left_padding: f32,
    content_height: f32,
    layout_dirty: bool,
    hovered: GalleryHitResult,
    pressed: GalleryHitResult,
    selected_index: i32,
    pending_payload: Arc<Mutex<Option<GalleryScanPayload>>>,
    scan_generation: Arc<AtomicU64>,
    scanning: Arc<AtomicBool>,
    cancel_flag: Arc<AtomicBool>,
}

impl Default for GalleryView {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Drop for GalleryView {
    fn drop(&mut self) {
        self.stop_scan();
    }
}

impl GalleryView {
    #[must_use]
    pub fn new(notify_hwnd: isize) -> Self {
        Self {
            callbacks: GalleryViewCallbacks::default(),
            notify_hwnd: Arc::new(AtomicU64::new(notify_hwnd as usize as u64)),
            bounds: RectF::default(),
            top_bar_rect: RectF::default(),
            grid_viewport: RectF::default(),
            scrollbar: SpecialViewScrollbar::default(),
            custom_source_folders: Vec::new(),
            custom_source_label: String::new(),
            include_downloads: false,
            tile_size: GalleryTileSize::Medium,
            source_pill_rect: RectF::default(),
            refresh_button_rect: RectF::default(),
            size_segmented_rect: RectF::default(),
            size_small_rect: RectF::default(),
            size_medium_rect: RectF::default(),
            size_large_rect: RectF::default(),
            items: Vec::new(),
            groups: Vec::new(),
            group_layouts: Vec::new(),
            grid_cols: 4,
            grid_left_padding: 24.0,
            content_height: 0.0,
            layout_dirty: true,
            hovered: GalleryHitResult::default(),
            pressed: GalleryHitResult::default(),
            selected_index: -1,
            pending_payload: Arc::new(Mutex::new(None)),
            scan_generation: Arc::new(AtomicU64::new(0)),
            scanning: Arc::new(AtomicBool::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_notify_hwnd(&self, hwnd: isize) {
        self.notify_hwnd
            .store(hwnd as usize as u64, Ordering::Release);
    }

    pub fn set_callbacks(&mut self, callbacks: GalleryViewCallbacks) {
        self.callbacks = callbacks;
    }

    pub fn set_source_folders(&mut self, folders: Vec<String>, label: String) {
        self.custom_source_folders = folders;
        self.custom_source_label = label;
        self.start_refresh();
    }

    pub fn set_include_downloads(&mut self, include: bool) {
        if self.include_downloads != include {
            self.include_downloads = include;
            self.start_refresh();
        }
    }

    pub fn set_tile_size(&mut self, size: GalleryTileSize) {
        if self.tile_size != size {
            self.tile_size = size;
            self.layout_dirty = true;
        }
    }

    #[must_use]
    pub const fn tile_size(&self) -> GalleryTileSize {
        self.tile_size
    }

    #[must_use]
    pub const fn is_scrollbar_dragging(&self) -> bool {
        self.scrollbar.is_dragging()
    }

    #[must_use]
    pub fn is_scanning(&self) -> bool {
        self.scanning.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn selected_item(&self) -> Option<ExplorerFileItem> {
        if self.selected_index >= 0 {
            self.items.get(self.selected_index as usize).cloned()
        } else {
            None
        }
    }

    #[must_use]
    pub fn selected_path(&self) -> String {
        self.selected_item()
            .map(|i| i.full_path)
            .unwrap_or_default()
    }

    pub fn clear_selection(&mut self) {
        if self.selected_index != -1 {
            self.selected_index = -1;
            if let Some(cb) = &self.callbacks.on_selection_changed {
                cb(None);
            }
        }
    }

    fn resolve_active_roots(&self) -> Vec<String> {
        if !self.custom_source_folders.is_empty() {
            return self.custom_source_folders.clone();
        }
        let mut roots = Vec::new();
        let pics = get_known_folder_path_safe(&FOLDERID_Pictures);
        if !pics.is_empty() {
            roots.push(pics);
        }
        if self.include_downloads {
            let dl = get_known_folder_path_safe(&FOLDERID_Downloads);
            if !dl.is_empty() && !roots.iter().any(|r| windows_path_equal(r, &dl)) {
                roots.push(dl);
            }
        }
        roots
    }

    fn active_source_label(&self) -> String {
        if !self.custom_source_label.is_empty() {
            return self.custom_source_label.clone();
        }
        if self.include_downloads {
            "Pictures + Downloads".to_owned()
        } else {
            "Pictures".to_owned()
        }
    }

    /// Never waits for the scan: it may be held up by a network share that does not answer.
    pub fn stop_scan(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.scanning.store(false, Ordering::Release);
    }

    pub fn start_refresh(&mut self) {
        self.stop_scan();
        let generation = self.scan_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Arc::clone(&cancel);
        // Each scan has its own flag, so that the end of an old one does not end this one.
        self.scanning = Arc::new(AtomicBool::new(true));

        let roots = self.resolve_active_roots();
        let pending = Arc::clone(&self.pending_payload);
        let scanning = Arc::clone(&self.scanning);
        let notify = Arc::clone(&self.notify_hwnd);

        let started = WorkerPool::gallery_scans().start("ff-gallery-scan", move || {
            let items = scan_gallery_images(&roots, &cancel);
            let groups = group_gallery_by_month(&items);
            if let Ok(mut guard) = pending.lock() {
                // Under the lock, because a later scan may have put its result here already.
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                *guard = Some(GalleryScanPayload {
                    generation,
                    items,
                    groups,
                });
            }
            scanning.store(false, Ordering::Release);
            let raw_hwnd = notify.load(Ordering::Acquire) as usize as isize;
            if raw_hwnd != 0 {
                // SAFETY: `raw_hwnd` is the host window HWND awaiting `WM_APP_GALLERY_ITEMS_READY`.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw_hwnd as *mut core::ffi::c_void)),
                        WM_APP_GALLERY_ITEMS_READY,
                        WPARAM(generation as usize),
                        LPARAM(0),
                    );
                }
            }
        });
        if !started {
            self.scanning.store(false, Ordering::Release);
        }
    }

    pub fn consume_pending_results(&mut self) -> bool {
        let taken = self.pending_payload.lock().ok().and_then(|mut g| g.take());
        let Some(payload) = taken else {
            return false;
        };
        if payload.generation != self.scan_generation.load(Ordering::Acquire) {
            return false;
        }
        let selected = self.selected_path();
        self.items = payload.items;
        self.groups = payload.groups;
        // Lay the new pictures out now, so that the next click hits what they show.
        self.rebuild_layout();
        let index = self
            .items
            .iter()
            .position(|item| windows_path_equal(&item.full_path, &selected));
        match index {
            Some(index) => self.selected_index = index as i32,
            None => self.clear_selection(),
        }
        true
    }

    pub fn set_bounds(&mut self, bounds: RectF) {
        if (self.bounds.left - bounds.left).abs() > 0.5
            || (self.bounds.top - bounds.top).abs() > 0.5
            || (self.bounds.right - bounds.right).abs() > 0.5
            || (self.bounds.bottom - bounds.bottom).abs() > 0.5
        {
            self.bounds = bounds;
            self.layout_dirty = true;
        }
    }

    fn tile_dip_size(&self) -> f32 {
        match self.tile_size {
            GalleryTileSize::Small => 104.0,
            GalleryTileSize::Medium => 144.0,
            GalleryTileSize::Large => 200.0,
        }
    }

    fn rebuild_layout(&mut self) {
        self.layout_dirty = false;
        self.group_layouts.clear();

        self.top_bar_rect = RectF::new(
            self.bounds.left,
            self.bounds.top,
            self.bounds.right,
            (self.bounds.top + 48.0).min(self.bounds.bottom),
        );
        self.grid_viewport = RectF::new(
            self.bounds.left,
            self.top_bar_rect.bottom,
            self.bounds.right,
            self.bounds.bottom,
        );

        let bar = self.top_bar_rect;
        self.source_pill_rect = RectF::new(
            bar.left + 20.0,
            bar.top + 9.0,
            bar.left + 210.0,
            bar.top + 39.0,
        );
        self.refresh_button_rect = RectF::new(
            self.source_pill_rect.right + 10.0,
            bar.top + 9.0,
            self.source_pill_rect.right + 44.0,
            bar.top + 39.0,
        );

        let seg_right = (bar.right - 20.0).max(self.refresh_button_rect.right + 150.0);
        let seg_left = seg_right - 138.0;
        self.size_segmented_rect = RectF::new(seg_left, bar.top + 9.0, seg_right, bar.top + 39.0);
        let third = 46.0;
        self.size_small_rect =
            RectF::new(seg_left, bar.top + 9.0, seg_left + third, bar.top + 39.0);
        self.size_medium_rect = RectF::new(
            seg_left + third,
            bar.top + 9.0,
            seg_left + third * 2.0,
            bar.top + 39.0,
        );
        self.size_large_rect = RectF::new(
            seg_left + third * 2.0,
            bar.top + 9.0,
            seg_right,
            bar.top + 39.0,
        );

        let tile = self.tile_dip_size();
        let gap = 10.0;
        let avail_w = (self.grid_viewport.width() - 48.0).max(tile);
        let cols = (((avail_w + gap) / (tile + gap)).floor() as usize).max(1);
        self.grid_cols = cols;
        self.grid_left_padding = 24.0;

        let mut y = 8.0;
        for (gi, g) in self.groups.iter().enumerate() {
            let header_top = y;
            let grid_top = y + 34.0;
            let rows = g.item_count.div_ceil(cols);
            let bottom = grid_top + (rows as f32) * (tile + gap);
            self.group_layouts.push(GalleryGroupLayout {
                group_index: gi,
                header_top_y: header_top,
                grid_top_y: grid_top,
                bottom_y: bottom,
                rows,
            });
            y = bottom + 14.0;
        }
        self.content_height = y + 20.0;
        self.scrollbar
            .set_metrics(self.grid_viewport, self.content_height);
    }

    fn tile_content_rect(&self, item_index: usize) -> Option<RectF> {
        let tile = self.tile_dip_size();
        let gap = 10.0;
        for gl in &self.group_layouts {
            let g = &self.groups[gl.group_index];
            if item_index >= g.start_item_index && item_index < g.start_item_index + g.item_count {
                let local = item_index - g.start_item_index;
                let row = local / self.grid_cols;
                let col = local % self.grid_cols;
                let x = self.grid_left_padding + (col as f32) * (tile + gap);
                let y = gl.grid_top_y + (row as f32) * (tile + gap);
                return Some(RectF::new(x, y, x + tile, y + tile));
            }
        }
        None
    }

    fn hit_test(&self, x: f32, y: f32) -> GalleryHitResult {
        if point_in_rect(self.source_pill_rect, x, y) {
            return GalleryHitResult {
                kind: GalleryHitKind::SourcePill,
                index: -1,
            };
        }
        if point_in_rect(self.refresh_button_rect, x, y) {
            return GalleryHitResult {
                kind: GalleryHitKind::RefreshButton,
                index: -1,
            };
        }
        if point_in_rect(self.size_small_rect, x, y) {
            return GalleryHitResult {
                kind: GalleryHitKind::SizeSmall,
                index: -1,
            };
        }
        if point_in_rect(self.size_medium_rect, x, y) {
            return GalleryHitResult {
                kind: GalleryHitKind::SizeMedium,
                index: -1,
            };
        }
        if point_in_rect(self.size_large_rect, x, y) {
            return GalleryHitResult {
                kind: GalleryHitKind::SizeLarge,
                index: -1,
            };
        }
        if !point_in_rect(self.grid_viewport, x, y) || self.scrollbar.hit_test_track(x, y) {
            return GalleryHitResult::default();
        }
        let cx = x - self.grid_viewport.left;
        let cy = y - self.grid_viewport.top + self.scrollbar.offset();
        let tile = self.tile_dip_size();
        let gap = 10.0;
        for gl in &self.group_layouts {
            if cy < gl.grid_top_y || cy >= gl.bottom_y {
                continue;
            }
            let g = &self.groups[gl.group_index];
            let local_y = cy - gl.grid_top_y;
            let row = (local_y / (tile + gap)) as usize;
            let local_x = cx - self.grid_left_padding;
            if local_x < 0.0 || row >= gl.rows {
                continue;
            }
            let col = (local_x / (tile + gap)) as usize;
            if col >= self.grid_cols {
                continue;
            }
            let in_tile_x = local_x - (col as f32) * (tile + gap);
            let in_tile_y = local_y - (row as f32) * (tile + gap);
            if in_tile_x > tile || in_tile_y > tile {
                continue;
            }
            let local_idx = row * self.grid_cols + col;
            if local_idx < g.item_count {
                return GalleryHitResult {
                    kind: GalleryHitKind::Tile,
                    index: (g.start_item_index + local_idx) as i32,
                };
            }
        }
        GalleryHitResult::default()
    }

    fn select_tile(&mut self, index: i32, ensure_visible: bool) {
        self.selected_index = index;
        if ensure_visible
            && index >= 0
            && let Some(r) = self.tile_content_rect(index as usize)
        {
            self.scrollbar.ensure_visible(r.top, r.bottom, 16.0);
        }
        let item = self.selected_item();
        if let Some(cb) = &self.callbacks.on_selection_changed {
            cb(item.as_ref());
        }
    }

    pub fn render(
        &mut self,
        ctx: &ID2D1DeviceContext,
        renderer: &mut D2DRenderer,
        base_theme: &UiTheme,
        mut thumbnail_cache: Option<&mut ThumbnailCache>,
        mut icon_cache: Option<&mut IconCache>,
    ) {
        self.consume_pending_results();
        if self.layout_dirty {
            self.rebuild_layout();
        }
        let theme = resolve_effective_theme(base_theme);
        fill_solid_rect(ctx, renderer, self.bounds, theme.content_layer);

        let (Some(section_fmt), Some(caption_fmt), Some(glyph_fmt)) = (
            renderer.get_text_format(TextStyle::Subtitle).cloned(),
            renderer.get_text_format(TextStyle::Caption).cloned(),
            renderer.get_text_format(TextStyle::Icon16).cloned(),
        ) else {
            return;
        };

        // Top controls bar
        for (rect, kind) in [
            (self.source_pill_rect, GalleryHitKind::SourcePill),
            (self.refresh_button_rect, GalleryHitKind::RefreshButton),
        ] {
            let fill = if self.hovered.kind == kind {
                theme.control_hover
            } else {
                theme.control_fill
            };
            fill_round_rect(ctx, renderer, rect, 6.0, fill);
            stroke_round_rect(ctx, renderer, rect, 6.0, 1.0, theme.control_stroke);
        }
        draw_clipped_text(
            ctx,
            renderer,
            &caption_fmt,
            &format!("Source: {}", self.active_source_label()),
            to_d2d_rect(RectF::new(
                self.source_pill_rect.left + 12.0,
                self.source_pill_rect.top + 7.0,
                self.source_pill_rect.right - 8.0,
                self.source_pill_rect.bottom,
            )),
            theme.text,
        );
        draw_clipped_text(
            ctx,
            renderer,
            &glyph_fmt,
            K_GLYPH_REFRESH,
            to_d2d_rect(RectF::new(
                self.refresh_button_rect.left + 9.0,
                self.refresh_button_rect.top + 7.0,
                self.refresh_button_rect.right,
                self.refresh_button_rect.bottom,
            )),
            theme.text,
        );

        if self.items.len() >= K_GALLERY_MAX_ITEMS {
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                "Showing 20,000 pictures. Choose a smaller source folder to see the rest.",
                to_d2d_rect(RectF::new(
                    self.refresh_button_rect.right + 12.0,
                    self.refresh_button_rect.top + 7.0,
                    self.size_segmented_rect.left - 12.0,
                    self.refresh_button_rect.bottom,
                )),
                theme.text_secondary,
            );
        }

        fill_round_rect(
            ctx,
            renderer,
            self.size_segmented_rect,
            6.0,
            theme.control_fill,
        );
        for (rect, size, label) in [
            (self.size_small_rect, GalleryTileSize::Small, "S"),
            (self.size_medium_rect, GalleryTileSize::Medium, "M"),
            (self.size_large_rect, GalleryTileSize::Large, "L"),
        ] {
            if self.tile_size == size {
                fill_round_rect(ctx, renderer, rect, 5.0, theme.selection_fill);
            }
            // SAFETY: Temporarily centering size pill label.
            unsafe {
                let _ = caption_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            }
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                label,
                to_d2d_rect(RectF::new(
                    rect.left,
                    rect.top + 7.0,
                    rect.right,
                    rect.bottom,
                )),
                theme.text,
            );
            // SAFETY: Restoring leading alignment.
            unsafe {
                let _ = caption_fmt.SetTextAlignment(
                    windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_LEADING,
                );
            }
        }

        // Grid viewport
        // SAFETY: Pushing clip for virtualized GalleryView grid.
        unsafe {
            ctx.PushAxisAlignedClip(
                &to_d2d_rect(self.grid_viewport),
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
        }

        let ox = self.grid_viewport.left;
        let oy = self.grid_viewport.top - self.scrollbar.offset();
        let dpi_scale = renderer.dpi_scale();
        let target_px = ((self.tile_dip_size() * dpi_scale).round() as u32).clamp(64, 512);

        if self.items.is_empty() {
            let msg = if self.is_scanning() {
                "Scanning Pictures for images..."
            } else {
                "No images found in selected source folders."
            };
            draw_clipped_text(
                ctx,
                renderer,
                &caption_fmt,
                msg,
                to_d2d_rect(RectF::new(
                    self.grid_viewport.left + 24.0,
                    self.grid_viewport.top + 24.0,
                    self.grid_viewport.right - 24.0,
                    self.grid_viewport.top + 54.0,
                )),
                theme.text_secondary,
            );
        }

        let tile = self.tile_dip_size();
        let gap = 10.0;
        for gl in &self.group_layouts {
            let header_y = gl.header_top_y + oy;
            if gl.bottom_y + oy < self.grid_viewport.top || header_y > self.grid_viewport.bottom {
                continue;
            }
            let group = &self.groups[gl.group_index];
            draw_clipped_text(
                ctx,
                renderer,
                &section_fmt,
                &group.header_label,
                to_d2d_rect(RectF::new(
                    ox + self.grid_left_padding,
                    header_y + 4.0,
                    self.grid_viewport.right - 24.0,
                    header_y + 30.0,
                )),
                theme.text,
            );

            for local_idx in 0..group.item_count {
                let item_idx = group.start_item_index + local_idx;
                let row = local_idx / self.grid_cols;
                let col = local_idx % self.grid_cols;
                let x = ox + self.grid_left_padding + (col as f32) * (tile + gap);
                let y = gl.grid_top_y + oy + (row as f32) * (tile + gap);
                if y + tile < self.grid_viewport.top || y > self.grid_viewport.bottom {
                    continue;
                }
                let tr = RectF::new(x, y, x + tile, y + tile);
                let item = &self.items[item_idx];
                let selected = self.selected_index == item_idx as i32;
                let hovered = self.hovered.kind == GalleryHitKind::Tile
                    && self.hovered.index == item_idx as i32;

                fill_round_rect(ctx, renderer, tr, 6.0, theme.card_fill);

                let inner =
                    RectF::new(tr.left + 3.0, tr.top + 3.0, tr.right - 3.0, tr.bottom - 3.0);
                let mut drew_thumb = false;
                if !item.is_cloud_placeholder
                    && !is_dehydrated_cloud_placeholder(item.attributes, 0)
                    && let Some(tcache) = thumbnail_cache.as_deref_mut()
                {
                    let rev = ContentRevision::from_item(item);
                    tcache.prefetch_with_revision(&item.full_path, target_px, rev);
                    if let Some(bmp) =
                        tcache.get_with_revision(ctx, &item.full_path, target_px, rev)
                    {
                        // SAFETY: `bmp` is a live D2D bitmap bound to `ctx`.
                        unsafe {
                            let size = bmp.GetSize();
                            let fitted = fit_rect(inner, size.width, size.height);
                            ctx.DrawBitmap(
                                &bmp,
                                Some(&to_d2d_rect(fitted)),
                                1.0,
                                D2D1_INTERPOLATION_MODE_LINEAR,
                                None,
                                None,
                            );
                        }
                        drew_thumb = true;
                    }
                }
                if !drew_thumb && let Some(icache) = icon_cache.as_deref_mut() {
                    let key = icon_key_for_extension(&item.extension);
                    icache.prefetch(&key);
                    if let Some(bmp) = icache.get(ctx, &key) {
                        let ic_r = RectF::new(
                            tr.left + tile * 0.35,
                            tr.top + tile * 0.35,
                            tr.left + tile * 0.65,
                            tr.top + tile * 0.65,
                        );
                        // SAFETY: `bmp` is a live D2D bitmap bound to `ctx`.
                        unsafe {
                            ctx.DrawBitmap(
                                &bmp,
                                Some(&to_d2d_rect(ic_r)),
                                1.0,
                                D2D1_INTERPOLATION_MODE_LINEAR,
                                None,
                                None,
                            );
                        }
                        drew_thumb = true;
                    }
                }
                if !drew_thumb {
                    draw_clipped_text(
                        ctx,
                        renderer,
                        &glyph_fmt,
                        K_GLYPH_PICTURES,
                        to_d2d_rect(RectF::new(
                            tr.left + tile * 0.4,
                            tr.top + tile * 0.4,
                            tr.right,
                            tr.bottom,
                        )),
                        theme.text_secondary,
                    );
                }

                if item.is_cloud_placeholder {
                    let badge =
                        RectF::new(tr.right - 22.0, tr.top + 6.0, tr.right - 6.0, tr.top + 22.0);
                    draw_clipped_text(
                        ctx,
                        renderer,
                        &caption_fmt,
                        K_GLYPH_CLOUD,
                        to_d2d_rect(badge),
                        theme.accent,
                    );
                }

                if selected || hovered {
                    let color = if selected {
                        theme.selection_stroke
                    } else {
                        theme.card_stroke
                    };
                    stroke_round_rect(
                        ctx,
                        renderer,
                        tr,
                        6.0,
                        if selected { 2.0 } else { 1.0 },
                        color,
                    );
                }
            }
        }

        // SAFETY: Popping clip pushed above.
        unsafe {
            ctx.PopAxisAlignedClip();
        }
        self.scrollbar.render(ctx, renderer, &theme);
    }

    pub fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        if self.scrollbar.is_dragging() {
            return self.scrollbar.on_mouse_move(x, y);
        }
        let sb = self.scrollbar.on_mouse_move(x, y);
        let hit = self.hit_test(x, y);
        let changed = hit != self.hovered || sb;
        self.hovered = hit;
        changed
    }

    pub fn on_mouse_leave(&mut self) -> bool {
        let sb = self.scrollbar.on_mouse_leave();
        let changed = self.hovered.kind != GalleryHitKind::None || sb;
        self.hovered = GalleryHitResult::default();
        self.pressed = GalleryHitResult::default();
        changed
    }

    pub fn on_lbutton_down(&mut self, x: f32, y: f32, _ctrl: bool, _shift: bool) -> bool {
        if !point_in_rect(self.bounds, x, y) {
            return false;
        }
        if self.scrollbar.on_lbutton_down(x, y) {
            return true;
        }
        let hit = self.hit_test(x, y);
        self.pressed = hit;
        match hit.kind {
            GalleryHitKind::SourcePill => {
                self.set_include_downloads(!self.include_downloads);
                true
            }
            GalleryHitKind::RefreshButton => {
                self.start_refresh();
                true
            }
            GalleryHitKind::SizeSmall => {
                self.set_tile_size(GalleryTileSize::Small);
                true
            }
            GalleryHitKind::SizeMedium => {
                self.set_tile_size(GalleryTileSize::Medium);
                true
            }
            GalleryHitKind::SizeLarge => {
                self.set_tile_size(GalleryTileSize::Large);
                true
            }
            GalleryHitKind::Tile => {
                self.select_tile(hit.index, false);
                true
            }
            GalleryHitKind::None => {
                self.clear_selection();
                false
            }
        }
    }

    pub fn on_lbutton_up(&mut self, _x: f32, _y: f32) -> bool {
        let sb = self.scrollbar.on_lbutton_up();
        self.pressed = GalleryHitResult::default();
        sb
    }

    pub fn on_lbutton_dblclk(&mut self, x: f32, y: f32) -> bool {
        let hit = self.hit_test(x, y);
        // The first click selected its picture, which may have moved away since.
        if hit.kind == GalleryHitKind::Tile
            && hit.index == self.selected_index
            && let Some(item) = self.items.get(hit.index as usize)
            && let Some(cb) = &self.callbacks.on_open_file
        {
            cb(&item.full_path);
            return true;
        }
        false
    }

    pub fn on_rbutton_up(&mut self, x: f32, y: f32, screen_pt: POINT) -> bool {
        let hit = self.hit_test(x, y);
        if hit.kind == GalleryHitKind::Tile
            && let Some(item) = self.items.get(hit.index as usize)
        {
            let path = item.full_path.clone();
            self.select_tile(hit.index, false);
            if let Some(cb) = &self.callbacks.on_context_menu {
                cb(&path, screen_pt);
            }
            return true;
        }
        false
    }

    pub fn on_mouse_wheel(&mut self, x: f32, y: f32, wheel_delta: i32) -> bool {
        point_in_rect(self.grid_viewport, x, y) && self.scrollbar.scroll_by_wheel(wheel_delta, 72.0)
    }

    pub fn on_key_down(&mut self, vk: u16) -> bool {
        if self.items.is_empty() {
            return false;
        }
        match vk as i32 {
            x if x == VK_RETURN.0 as i32 => {
                if let Some(item) = self.selected_item()
                    && let Some(cb) = &self.callbacks.on_open_file
                {
                    cb(&item.full_path);
                    return true;
                }
                false
            }
            x if x == VK_SPACE.0 as i32 => {
                if let Some(item) = self.selected_item()
                    && let Some(cb) = &self.callbacks.on_quick_look
                {
                    cb(&item);
                    return true;
                }
                false
            }
            x if x == VK_HOME.0 as i32 => {
                self.select_tile(0, true);
                true
            }
            x if x == VK_END.0 as i32 => {
                self.select_tile(self.items.len() as i32 - 1, true);
                true
            }
            x if x == VK_RIGHT.0 as i32 => {
                let next = if self.selected_index < 0 {
                    0
                } else {
                    (self.selected_index + 1).min(self.items.len() as i32 - 1)
                };
                self.select_tile(next, true);
                true
            }
            x if x == VK_LEFT.0 as i32 => {
                let next = if self.selected_index < 0 {
                    0
                } else {
                    (self.selected_index - 1).max(0)
                };
                self.select_tile(next, true);
                true
            }
            x if x == VK_DOWN.0 as i32 => {
                let step = self.grid_cols.max(1) as i32;
                let next = if self.selected_index < 0 {
                    0
                } else {
                    (self.selected_index + step).min(self.items.len() as i32 - 1)
                };
                self.select_tile(next, true);
                true
            }
            x if x == VK_UP.0 as i32 => {
                let step = self.grid_cols.max(1) as i32;
                let next = if self.selected_index < 0 {
                    0
                } else {
                    (self.selected_index - step).max(0)
                };
                self.select_tile(next, true);
                true
            }
            _ => false,
        }
    }

    pub fn collect_uia_nodes(
        &self,
        out: &mut Vec<UiaSurfaceNodeDesc>,
        focus_key: &mut Option<String>,
    ) {
        let mut pane =
            UiaSurfaceNodeDesc::new("view.gallery", "Gallery", UIA_CONTROL_PANE, self.bounds);
        pane.automation_id = "GalleryView".to_owned();
        out.push(pane);

        let mut tb = UiaSurfaceNodeDesc::new(
            "gallery.toolbar",
            "Gallery Controls",
            UIA_CONTROL_TOOLBAR,
            self.top_bar_rect,
        );
        tb.parent_key = "view.gallery".to_owned();
        out.push(tb);

        let ox = self.grid_viewport.left;
        let oy = self.grid_viewport.top - self.scrollbar.offset();
        for (idx, item) in self.items.iter().enumerate() {
            let Some(cr) = self.tile_content_rect(idx) else {
                continue;
            };
            let sr = offset_rect(cr, ox, oy);
            if sr.bottom < self.grid_viewport.top || sr.top > self.grid_viewport.bottom {
                continue;
            }
            let key = gallery_uia_key(idx, item);
            let selected = self.selected_index == idx as i32;
            if selected {
                *focus_key = Some(key.clone());
            }
            let mut node =
                UiaSurfaceNodeDesc::new(key, item.name.clone(), UIA_CONTROL_LIST_ITEM, sr);
            node.parent_key = "view.gallery".to_owned();
            node.value = item.full_path.clone();
            node.selected = selected;
            out.push(node);
        }
    }

    pub fn handle_uia_action(&mut self, scope_hash: u64, kind: UiaNodeMutationKind) -> bool {
        for idx in 0..self.items.len() {
            let key = gallery_uia_key(idx, &self.items[idx]);
            if uia_hash_str(&key) == scope_hash {
                match kind {
                    UiaNodeMutationKind::Invoke => {
                        self.select_tile(idx as i32, true);
                        if let Some(it) = self.items.get(idx)
                            && let Some(ref cb) = self.callbacks.on_open_file
                        {
                            cb(&it.full_path);
                        }
                        return true;
                    }
                    UiaNodeMutationKind::Select
                    | UiaNodeMutationKind::AddToSelection
                    | UiaNodeMutationKind::SetFocus
                    | UiaNodeMutationKind::ScrollIntoView => {
                        self.select_tile(idx as i32, true);
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        false
    }
}

/// See [`HomeView::uia_item_key`].
fn gallery_uia_key(index: usize, item: &ExplorerFileItem) -> String {
    format!("gallery.item.{index}.{}", item.full_path)
}

fn scan_gallery_images(roots: &[String], cancel: &AtomicBool) -> Vec<ExplorerFileItem> {
    let mut results = Vec::new();
    let mut visited_dirs = HashSet::new();
    let mut stack: Vec<(String, usize)> = roots.iter().rev().map(|r| (r.clone(), 0)).collect();

    while let Some((dir, depth)) = stack.pop() {
        if cancel.load(Ordering::Acquire) || results.len() >= K_GALLERY_MAX_ITEMS {
            break;
        }
        let key = dir.to_ascii_lowercase();
        if !visited_dirs.insert(key) {
            continue;
        }
        let pattern = if dir.ends_with('\\') {
            format!("{dir}*")
        } else {
            format!("{dir}\\*")
        };
        let wide_pattern = extended_length_path_wide(&pattern);
        let mut find_data = WIN32_FIND_DATAW::default();
        // SAFETY: `wide_pattern` is NUL-terminated UTF-16 and `find_data` receives directory entries.
        let Ok(handle) = (unsafe {
            FindFirstFileExW(
                PCWSTR(wide_pattern.as_ptr()),
                FindExInfoBasic,
                (&raw mut find_data).cast(),
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        }) else {
            continue;
        };

        loop {
            if cancel.load(Ordering::Acquire) || results.len() >= K_GALLERY_MAX_ITEMS {
                break;
            }
            let name = from_wide_null(&find_data.cFileName);
            if name != "." && name != ".." && !name.is_empty() {
                let attrs = find_data.dwFileAttributes;
                let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                let is_hidden_or_sys =
                    (attrs & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0)) != 0;
                let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
                let full_path = join_path(&dir, &name);

                if is_dir {
                    if !is_hidden_or_sys && !is_reparse && depth < K_GALLERY_MAX_DEPTH {
                        stack.push((full_path, depth + 1));
                    }
                } else {
                    let ext = extract_extension_lower(&name);
                    if is_gallery_image_extension(&ext) {
                        let ft = ((find_data.ftLastWriteTime.dwHighDateTime as u64) << 32)
                            | (find_data.ftLastWriteTime.dwLowDateTime as u64);
                        let size = ((find_data.nFileSizeHigh as u64) << 32)
                            | (find_data.nFileSizeLow as u64);
                        let is_cloud =
                            is_dehydrated_cloud_placeholder(attrs, find_data.dwReserved0);
                        results.push(ExplorerFileItem {
                            name,
                            full_path,
                            parent_path: dir.clone(),
                            type_label: describe_type_label(false, &ext),
                            extension: ext,
                            size_bytes: size,
                            allocated_size_bytes: size,
                            modified_time: ft,
                            attributes: attrs,
                            is_directory: false,
                            is_cloud_placeholder: is_cloud,
                            ..Default::default()
                        });
                    }
                }
            }

            // SAFETY: Advancing enumeration with initialized `handle`.
            if unsafe { FindNextFileW(handle, &mut find_data) }.is_err() {
                break;
            }
        }
        // SAFETY: Closing valid search handle.
        unsafe {
            let _ = FindClose(handle);
        }
    }

    results.sort_by_key(|item| std::cmp::Reverse(item.modified_time));
    results
}

fn group_gallery_by_month(items: &[ExplorerFileItem]) -> Vec<GalleryMonthGroup> {
    let mut groups: Vec<GalleryMonthGroup> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let (year, month) = filetime_year_month(item.modified_time);
        if let Some(last) = groups.last_mut()
            && last.year == year
            && last.month == month
        {
            last.item_count += 1;
        } else {
            groups.push(GalleryMonthGroup {
                year,
                month,
                header_label: format_month_year_label(year, month),
                start_item_index: idx,
                item_count: 1,
            });
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    const BOUNDS: RectF = RectF {
        left: 0.0,
        top: 0.0,
        right: 900.0,
        bottom: 700.0,
    };

    fn center(rect: RectF) -> (f32, f32) {
        (
            (rect.left + rect.right) * 0.5,
            (rect.top + rect.bottom) * 0.5,
        )
    }

    fn show_pictures(view: &mut GalleryView, names: &[&str]) {
        let items: Vec<_> = names
            .iter()
            .map(|name| ExplorerFileItem {
                name: (*name).to_owned(),
                full_path: format!(r"C:\Pics\{name}"),
                ..Default::default()
            })
            .collect();
        *view.pending_payload.lock().unwrap() = Some(GalleryScanPayload {
            generation: view.scan_generation.load(Ordering::Acquire),
            groups: group_gallery_by_month(&items),
            items,
        });
        assert!(view.consume_pending_results());
    }

    #[test]
    fn stopping_a_scan_neither_waits_for_it_nor_shows_its_pictures() {
        let folder = tempfile::tempdir().expect("tempdir");
        std::fs::write(folder.path().join("a.jpg"), b"picture").expect("write");
        let mut view = GalleryView::new(0);
        view.custom_source_folders = vec![folder.path().to_string_lossy().into_owned()];
        let pending = Arc::clone(&view.pending_payload);

        // The scan cannot finish while its result cannot be stored.
        let held = pending.lock().unwrap();
        view.start_refresh();
        assert!(view.is_scanning());
        let first = Arc::clone(&view.scanning);
        view.stop_scan();
        assert!(!view.is_scanning());
        view.start_refresh();
        assert!(!first.load(Ordering::Acquire) && view.is_scanning());
        drop(held);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while view.is_scanning() {
            assert!(std::time::Instant::now() < deadline, "the scan did not end");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(view.consume_pending_results());
        assert_eq!(view.items.len(), 1);
    }

    #[test]
    fn gallery_keeps_the_selected_picture_when_a_new_one_arrives() {
        let opened = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&opened);
        let mut view = GalleryView::new(0);
        view.set_callbacks(GalleryViewCallbacks {
            on_open_file: Some(Box::new(move |p| sink.borrow_mut().push(p.to_owned()))),
            ..Default::default()
        });
        view.set_bounds(BOUNDS);
        show_pictures(&mut view, &["a.jpg", "b.jpg"]);
        let mut rect = view.tile_content_rect(1).unwrap();
        rect.top += view.grid_viewport.top;
        rect.bottom += view.grid_viewport.top;
        let (x, y) = center(rect);
        let mut old_nodes = Vec::new();
        view.collect_uia_nodes(&mut old_nodes, &mut None);
        let old_key = old_nodes.last().unwrap().key.clone();

        assert!(view.on_lbutton_down(x, y, false, false));
        assert_eq!(view.selected_path(), r"C:\Pics\b.jpg");
        show_pictures(&mut view, &["new.jpg", "a.jpg", "b.jpg"]);
        assert_eq!(view.selected_path(), r"C:\Pics\b.jpg");
        // Another picture is now where the first click was.
        assert!(!view.on_lbutton_dblclk(x, y));
        assert!(!view.handle_uia_action(uia_hash_str(&old_key), UiaNodeMutationKind::Invoke));
        assert!(opened.borrow().is_empty());

        assert!(view.on_lbutton_down(x, y, false, false));
        assert!(view.on_lbutton_dblclk(x, y));
        assert_eq!(opened.take(), [r"C:\Pics\a.jpg"]);

        show_pictures(&mut view, &["new.jpg", "b.jpg"]);
        assert_eq!(view.selected_path(), "", "the selected picture was deleted");
    }

    #[test]
    fn home_keeps_the_selected_folder_when_the_recent_list_changes() {
        let recent = |names: &[&str]| -> Vec<HomeListItem> {
            names
                .iter()
                .map(|name| HomeListItem {
                    name: (*name).to_owned(),
                    full_path: format!(r"C:\{name}"),
                    is_directory: true,
                    ..Default::default()
                })
                .collect()
        };
        let mut view = HomeView::new();
        view.set_bounds(BOUNDS);
        view.set_recent_items(recent(&["a", "b"]));
        let entry = view.layout_entries[1];
        let (x, y) = center(entry.rect);
        assert!(view.on_lbutton_down(x, y, false, false));
        assert_eq!(view.selected_path(), r"C:\b");
        view.set_recent_items(recent(&["c", "a", "b"]));
        assert_eq!(view.selected_path(), r"C:\b");
        assert!(!view.on_lbutton_dblclk(x, y));
        view.set_recent_items(recent(&["c", "a"]));
        assert_eq!(view.selected_path(), "");
    }

    #[test]
    fn this_pc_keeps_the_selected_drive_when_another_one_is_plugged_in() {
        let drives = |roots: &[&str]| -> Vec<DriveMetadata> {
            roots
                .iter()
                .map(|root| DriveMetadata {
                    root_path: (*root).to_owned(),
                    ..Default::default()
                })
                .collect()
        };
        let mut view = ThisPcView::new();
        view.set_bounds(BOUNDS);
        view.set_drives(drives(&[r"C:\", r"E:\"]));
        let (x, y) = center(view.drive_layouts[1].card_rect);
        assert!(view.on_lbutton_down(x, y, false, false));
        view.set_drives(drives(&[r"C:\", r"D:\", r"E:\"]));
        assert_eq!(view.selected_path(), r"E:\");
        assert!(!view.on_lbutton_dblclk(x, y));
        view.set_drives(drives(&[r"C:\", r"D:\"]));
        assert_eq!(view.selected_path(), "");
    }
}
