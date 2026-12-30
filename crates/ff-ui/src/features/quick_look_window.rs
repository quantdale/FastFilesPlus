//! Floating Spacebar Fluent 2 Quick Look viewer (`QuickLookWindow.*`).

use crate::app_messages::K_MSG_PREVIEW_READY;
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ff_protocol::windows_path::{is_same_or_descendant_windows_path, windows_path_equal};
use ff_ui_core::explorer_types::ExplorerFileItem;
use ff_ui_core::preview_model::{
    PreviewState, compute_letterbox_rect, is_cloud_placeholder_attributes,
    resolve_preview_state_presentation,
};
use ff_ui_core::seams::treemap_semantics::treemap_format_size;
use ff_ui_core::ui_theme::{RectF, UiTheme, get_ui_theme};
use ff_ui_win32::d2d_renderer::{resolve_ui_icon_font_family, resolve_ui_text_font_family};
use ff_ui_win32::native_chrome::apply_immersive_dark_title_bar;
use ff_ui_win32::owned_message_drain::drain_owned_messages_on_destroy;
use ff_ui_win32::ui_style::{
    draw_rounded_rect, draw_text_at, draw_text_centered, ensure_solid_brush, fill_rounded_rect,
    to_d2d_color, to_d2d_rect,
};
use ff_ui_win32::util::{dpi_scale_for_window, to_wide_null};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_FACTORY_OPTIONS, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
    D2D1CreateFactory, ID2D1Bitmap, ID2D1Brush, ID2D1Factory, ID2D1HwndRenderTarget,
    ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUNDSMALL, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{InvalidateRect, ValidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN,
    VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RIGHT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA,
    GetClientRect, GetWindowLongPtrW, GetWindowRect, IDC_ARROW, IsWindow, IsWindowVisible,
    LoadCursorW, RegisterClassExW, SW_SHOW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow,
    WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_PAINT, WM_SIZE,
    WNDCLASSEXW, WS_CLIPCHILDREN, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW,
};
use windows_core::{HSTRING, Interface, PCWSTR};

const K_WM_MOUSELEAVE: u32 = 0x02A3;

use crate::features::preview_controller::{
    PreviewController, PreviewDeliveryMetrics, PreviewDeliverySlot,
};
use crate::shell_bridge::{
    BridgeHwnd, BridgePreviewDescriptor, BridgePreviewKind, BridgePreviewResult,
    BridgePreviewState, PreviewHost,
};

const K_D2DERR_RECREATE_TARGET: i32 = 0x8899_000Cu32 as i32;
const K_HEADER_H: f32 = 44.0;
const K_GUTTER_W: f32 = 52.0;
const K_LINE_H: f32 = 18.0;

pub type QuickLookPathCallback = Box<dyn Fn(&str) + Send + Sync>;
pub type QuickLookControllerFactory =
    Arc<dyn Fn(Arc<PreviewDeliverySlot>) -> PreviewController + Send + Sync>;

/// Single sibling target entry with optional already-known in-memory metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuickLookSiblingEntry {
    pub path: String,
    pub size_bytes: u64,
    pub attributes: u32,
    pub is_directory: bool,
    pub metadata_known: bool,
}

#[derive(Debug, Clone, Copy)]
struct SiblingSpan {
    start: u32,
    len: u32,
    size_bytes: u64,
    attributes: u32,
    is_directory: bool,
    metadata_known: bool,
    uses_common_dir: bool,
}

/// Compact arena-backed shared sibling view (2 allocations total instead of N+1 `String` clones).
/// Paths are materialized lazily only for the active navigation target (H5/H7).
pub struct QuickLookSiblingView {
    common_dir: String,
    arena: String,
    spans: Vec<SiblingSpan>,
}

impl QuickLookSiblingView {
    #[must_use]
    pub fn from_explorer_items(items: &[ExplorerFileItem]) -> Self {
        let mut non_dir_count = 0usize;
        let mut first_parent: Option<&str> = None;
        let mut total_arena_bytes = 0usize;

        for item in items {
            if item.is_directory {
                continue;
            }
            non_dir_count += 1;
            let parent = parent_prefix(&item.full_path);
            if first_parent.is_none() && !parent.is_empty() {
                first_parent = Some(parent);
            }
            if let Some(common) = first_parent
                && item.full_path.starts_with(common)
            {
                total_arena_bytes += item.full_path.len() - common.len();
            } else {
                total_arena_bytes += item.full_path.len();
            }
        }

        let common_dir = first_parent.unwrap_or("").to_owned();
        let mut arena = String::with_capacity(total_arena_bytes);
        let mut spans = Vec::with_capacity(non_dir_count);

        for item in items {
            if item.is_directory {
                continue;
            }
            let (slice, uses_common_dir) =
                if !common_dir.is_empty() && item.full_path.starts_with(&common_dir) {
                    (&item.full_path[common_dir.len()..], true)
                } else {
                    (item.full_path.as_str(), false)
                };
            let start = arena.len() as u32;
            arena.push_str(slice);
            spans.push(SiblingSpan {
                start,
                len: slice.len() as u32,
                size_bytes: item.size_bytes,
                attributes: item.attributes,
                is_directory: false,
                metadata_known: true,
                uses_common_dir,
            });
        }

        Self {
            common_dir,
            arena,
            spans,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[must_use]
    pub fn get_entry(&self, index: usize) -> Option<QuickLookSiblingEntry> {
        let span = *self.spans.get(index)?;
        let start = span.start as usize;
        let end = start + span.len as usize;
        let tail = &self.arena[start..end];
        let mut path = String::with_capacity(
            if span.uses_common_dir {
                self.common_dir.len()
            } else {
                0
            } + tail.len(),
        );
        if span.uses_common_dir {
            path.push_str(&self.common_dir);
        }
        path.push_str(tail);
        Some(QuickLookSiblingEntry {
            path,
            size_bytes: span.size_bytes,
            attributes: span.attributes,
            is_directory: span.is_directory,
            metadata_known: span.metadata_known,
        })
    }

    #[must_use]
    pub fn position_of(&self, target: &str) -> Option<usize> {
        let mut buf = String::new();
        for (idx, span) in self.spans.iter().enumerate() {
            let start = span.start as usize;
            let end = start + span.len as usize;
            let tail = &self.arena[start..end];
            if span.uses_common_dir {
                buf.clear();
                buf.push_str(&self.common_dir);
                buf.push_str(tail);
                if windows_path_equal(&buf, target) {
                    return Some(idx);
                }
            } else if windows_path_equal(tail, target) {
                return Some(idx);
            }
        }
        None
    }

    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.common_dir.capacity()
            + self.arena.capacity()
            + self.spans.capacity() * std::mem::size_of::<SiblingSpan>()
    }
}

fn parent_prefix(path: &str) -> &str {
    match path.rfind(['\\', '/']) {
        Some(pos) => &path[..=pos],
        None => "",
    }
}

/// Resolution outcome for opening Quick Look on a requested target (H5).
/// Never silently substitutes sibling index 0 when an explicit target is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickLookTargetResolution {
    /// No target was requested or selected.
    Empty,
    /// Target matched the non-directory sibling at `sibling_index`.
    InSiblings { sibling_index: usize },
    /// Explicit target was not present in the non-directory sibling list (e.g. removed,
    /// renamed, or a directory) and must be displayed directly without falling back to index 0.
    ExplicitStandalone(QuickLookSiblingEntry),
}

/// Resolves `target` against `items` without allocating a sibling list or falling back to index 0.
#[must_use]
pub fn resolve_quick_look_target(
    items: &[ExplorerFileItem],
    target: &str,
) -> QuickLookTargetResolution {
    if target.is_empty() {
        return QuickLookTargetResolution::Empty;
    }
    let mut non_dir_idx = 0usize;
    let mut matched_dir: Option<&ExplorerFileItem> = None;
    for item in items {
        if item.is_directory {
            if matched_dir.is_none() && windows_path_equal(&item.full_path, target) {
                matched_dir = Some(item);
            }
            continue;
        }
        if windows_path_equal(&item.full_path, target) {
            return QuickLookTargetResolution::InSiblings {
                sibling_index: non_dir_idx,
            };
        }
        non_dir_idx += 1;
    }
    if let Some(dir_item) = matched_dir {
        QuickLookTargetResolution::ExplicitStandalone(QuickLookSiblingEntry {
            path: dir_item.full_path.clone(),
            size_bytes: 0,
            attributes: dir_item.attributes,
            is_directory: true,
            metadata_known: true,
        })
    } else {
        QuickLookTargetResolution::ExplicitStandalone(QuickLookSiblingEntry {
            path: target.to_owned(),
            size_bytes: 0,
            attributes: 0,
            is_directory: false,
            metadata_known: false,
        })
    }
}

enum QuickLookSiblings {
    Empty,
    Single(QuickLookSiblingEntry),
    Shared(Arc<QuickLookSiblingView>),
    Owned(Vec<QuickLookSiblingEntry>),
}

impl QuickLookSiblings {
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Single(_) => 1,
            Self::Shared(v) => v.len(),
            Self::Owned(v) => v.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, index: usize) -> Option<QuickLookSiblingEntry> {
        match self {
            Self::Empty => None,
            Self::Single(entry) => (index == 0).then(|| entry.clone()),
            Self::Shared(v) => v.get_entry(index),
            Self::Owned(v) => v.get(index).cloned(),
        }
    }
}

struct QuickLookInner {
    hwnd: HWND,
    owner: HWND,
    dark_theme: bool,
    preview_limit_bytes: u64,
    siblings: QuickLookSiblings,
    current_index: usize,
    current_target_path: String,

    window_generation: u64,
    preview_controller: Option<PreviewController>,
    delivery_slot: Arc<PreviewDeliverySlot>,
    controller_factory: Option<QuickLookControllerFactory>,
    callback_alive: Arc<AtomicBool>,
    current_request_id: u64,
    preview: BridgePreviewResult,
    loading: bool,
    current_file_size: u64,
    current_is_dir: bool,
    text_lines: Vec<String>,

    zoom: f32,
    fit_mode: bool,
    pan_x: f32,
    pan_y: f32,
    panning: bool,
    last_mouse: POINT,

    text_scroll_y: f32,
    hovered_btn: Option<usize>,
    tracking_mouse_leave: bool,

    d2d_factory: Option<ID2D1Factory>,
    dwrite_factory: Option<IDWriteFactory>,
    render_target: Option<ID2D1HwndRenderTarget>,
    solid_brush: Option<ID2D1SolidColorBrush>,
    preview_bitmap: Option<ID2D1Bitmap>,
    title_format: Option<IDWriteTextFormat>,
    caption_format: Option<IDWriteTextFormat>,
    code_format: Option<IDWriteTextFormat>,

    header_btn_rects: [RectF; 5],

    open_file_cb: Option<QuickLookPathCallback>,
    copy_path_cb: Option<QuickLookPathCallback>,
}

/// Floating Spacebar Quick Look window.
pub struct QuickLookWindow {
    inner: Box<QuickLookInner>,
}

impl Default for QuickLookWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickLookWindow {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Box::new(QuickLookInner {
                hwnd: HWND::default(),
                owner: HWND::default(),
                dark_theme: true,
                preview_limit_bytes: 4 * 1024 * 1024,
                siblings: QuickLookSiblings::Empty,
                current_index: 0,
                current_target_path: String::new(),
                window_generation: 0,
                preview_controller: None,
                delivery_slot: Arc::new(PreviewDeliverySlot::new_closed()),
                controller_factory: None,
                callback_alive: Arc::new(AtomicBool::new(false)),
                current_request_id: 0,
                preview: BridgePreviewResult::default(),
                loading: false,
                current_file_size: 0,
                current_is_dir: false,
                text_lines: Vec::new(),
                zoom: 1.0,
                fit_mode: true,
                pan_x: 0.0,
                pan_y: 0.0,
                panning: false,
                last_mouse: POINT::default(),
                text_scroll_y: 0.0,
                hovered_btn: None,
                tracking_mouse_leave: false,
                d2d_factory: None,
                dwrite_factory: None,
                render_target: None,
                solid_brush: None,
                preview_bitmap: None,
                title_format: None,
                caption_format: None,
                code_format: None,
                header_btn_rects: [RectF::default(); 5],
                open_file_cb: None,
                copy_path_cb: None,
            }),
        }
    }

    pub fn set_open_file_callback(&mut self, cb: QuickLookPathCallback) {
        self.inner.open_file_cb = Some(cb);
    }

    pub fn set_copy_path_callback(&mut self, cb: QuickLookPathCallback) {
        self.inner.copy_path_cb = Some(cb);
    }

    /// Installs a custom [`PreviewController`] factory bound to each live window's
    /// [`PreviewDeliverySlot`] (used by tests with fake slow providers).
    pub fn set_preview_controller_factory(&mut self, factory: Option<QuickLookControllerFactory>) {
        self.inner.controller_factory = factory;
    }

    pub fn show(
        &mut self,
        owner: HWND,
        sibling_files: Vec<String>,
        initial_index: usize,
        dark_theme: bool,
        preview_limit_bytes: u64,
    ) -> bool {
        if sibling_files.is_empty() {
            return false;
        }
        let entries = sibling_files
            .into_iter()
            .map(|path| QuickLookSiblingEntry {
                path,
                size_bytes: 0,
                attributes: 0,
                is_directory: false,
                metadata_known: false,
            })
            .collect();
        self.show_internal(
            owner,
            QuickLookSiblings::Owned(entries),
            initial_index,
            dark_theme,
            preview_limit_bytes,
        )
    }

    /// Opens Quick Look backed by a compact shared sibling view (zero per-item string clones).
    pub fn show_shared(
        &mut self,
        owner: HWND,
        siblings: Arc<QuickLookSiblingView>,
        initial_index: usize,
        dark_theme: bool,
        preview_limit_bytes: u64,
    ) -> bool {
        if siblings.is_empty() {
            return false;
        }
        self.show_internal(
            owner,
            QuickLookSiblings::Shared(siblings),
            initial_index,
            dark_theme,
            preview_limit_bytes,
        )
    }

    /// Opens Quick Look on a single explicit target (used when target is outside sibling list).
    pub fn show_single(
        &mut self,
        owner: HWND,
        entry: QuickLookSiblingEntry,
        dark_theme: bool,
        preview_limit_bytes: u64,
    ) -> bool {
        if entry.path.is_empty() {
            return false;
        }
        self.show_internal(
            owner,
            QuickLookSiblings::Single(entry),
            0,
            dark_theme,
            preview_limit_bytes,
        )
    }

    /// Opens Quick Look with explicit entries carrying optional in-memory metadata.
    pub fn show_entries(
        &mut self,
        owner: HWND,
        entries: Vec<QuickLookSiblingEntry>,
        initial_index: usize,
        dark_theme: bool,
        preview_limit_bytes: u64,
    ) -> bool {
        if entries.is_empty() {
            return false;
        }
        self.show_internal(
            owner,
            QuickLookSiblings::Owned(entries),
            initial_index,
            dark_theme,
            preview_limit_bytes,
        )
    }

    fn show_internal(
        &mut self,
        owner: HWND,
        siblings: QuickLookSiblings,
        initial_index: usize,
        dark_theme: bool,
        preview_limit_bytes: u64,
    ) -> bool {
        if siblings.is_empty() {
            return false;
        }
        let clamped_index = initial_index.min(siblings.len() - 1);

        // SAFETY: Querying Win32 validity of existing Quick Look HWND before deciding to reuse.
        let live_window =
            !self.inner.hwnd.0.is_null() && unsafe { IsWindow(Some(self.inner.hwnd)).as_bool() };
        if !live_window {
            // Ensure any remnants from an external destruction route are fully retired first.
            self.inner.retire_window();
        }

        self.inner.owner = owner;
        self.inner.dark_theme = dark_theme;
        self.inner.preview_limit_bytes = preview_limit_bytes;
        self.inner.siblings = siblings;
        self.inner.current_index = clamped_index;

        if !live_window {
            let class_name = to_wide_null("FastFilesQuickLookWindow");
            // SAFETY: Registering Quick Look window class once per process.
            let instance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
            // SAFETY: Loading standard arrow cursor from system resources.
            let arrow_cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                // Without this style Windows never sends `WM_LBUTTONDBLCLK`.
                style: CS_DBLCLKS,
                lpfnWndProc: Some(quick_look_wnd_proc),
                hInstance: instance,
                hCursor: arrow_cursor,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            // SAFETY: `class_name` and `quick_look_wnd_proc` remain valid for process lifetime.
            unsafe {
                let _ = RegisterClassExW(&wc);
            }

            let mut owner_rect = RECT {
                left: 100,
                top: 100,
                right: 1200,
                bottom: 850,
            };
            if !owner.0.is_null() {
                // SAFETY: Reading owner window rect for sizing.
                unsafe {
                    let _ = GetWindowRect(owner, &mut owner_rect);
                }
            }
            let ow = (owner_rect.right - owner_rect.left).max(800);
            let oh = (owner_rect.bottom - owner_rect.top).max(600);
            let w = ((ow as f32 * 0.74) as i32).clamp(680, 1280);
            let h = ((oh as f32 * 0.78) as i32).clamp(480, 880);
            let x = owner_rect.left + (ow - w) / 2;
            let y = owner_rect.top + (oh - h) / 2;

            let title = to_wide_null("Quick Look");
            let inner_ptr: *mut QuickLookInner = &mut *self.inner;
            // SAFETY: `self.inner` is heap-allocated (`Box`) and cleared on `WM_DESTROY` / `Drop`.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_APPWINDOW,
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                    x,
                    y,
                    w,
                    h,
                    Some(owner),
                    None,
                    Some(instance),
                    Some(inner_ptr.cast::<c_void>()),
                )
                .unwrap_or_default()
            };
            if hwnd.0.is_null() {
                self.inner.retire_window();
                return false;
            }
            self.inner.hwnd = hwnd;

            // Bind a fresh generation, delivery slot, and controller to the new HWND (H4).
            self.inner.window_generation = self.inner.window_generation.wrapping_add(1).max(1);
            let slot = Arc::new(PreviewDeliverySlot::new_open(
                BridgeHwnd(hwnd.0 as isize),
                K_MSG_PREVIEW_READY,
                self.inner.window_generation,
            ));
            let controller = match self.inner.controller_factory.as_ref() {
                Some(factory) => factory(Arc::clone(&slot)),
                None => PreviewController::with_delivery_slot(Arc::clone(&slot)),
            };
            self.inner.delivery_slot = slot;
            self.inner.preview_controller = Some(controller);
        }

        self.inner.apply_window_chrome();
        self.inner.callback_alive.store(true, Ordering::Release);
        self.inner.load_current_file();

        // SAFETY: Showing and focusing the Quick Look popup window.
        unsafe {
            let _ = ShowWindow(self.inner.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.inner.hwnd);
            let _ = SetFocus(Some(self.inner.hwnd));
        }
        true
    }

    pub fn close(&mut self) {
        let hwnd = self.inner.hwnd;
        let owner = self.inner.owner;
        if !hwnd.0.is_null() {
            // SAFETY: Destroying Quick Look window triggers `WM_DESTROY` -> `retire_window()`.
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        // Idempotent retirement ensures state/controller/slot are released even if HWND was null.
        self.inner.retire_window();
        if !owner.0.is_null() {
            // SAFETY: Restoring focus to owner window when valid.
            unsafe {
                if IsWindow(Some(owner)).as_bool() {
                    let _ = SetForegroundWindow(owner);
                    let _ = SetFocus(Some(owner));
                }
            }
        }
    }

    pub fn step_file(&mut self, delta: isize) {
        self.inner.step_file(delta);
    }

    #[must_use]
    pub fn delivery_slot(&self) -> Arc<PreviewDeliverySlot> {
        Arc::clone(&self.inner.delivery_slot)
    }

    #[must_use]
    pub fn delivery_metrics(&self) -> PreviewDeliveryMetrics {
        self.inner.delivery_slot.metrics()
    }

    #[must_use]
    pub const fn window_generation(&self) -> u64 {
        self.inner.window_generation
    }

    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.inner.loading
    }

    #[must_use]
    pub const fn preview_state(&self) -> BridgePreviewState {
        self.inner.preview.state
    }

    #[must_use]
    pub const fn preview_kind(&self) -> BridgePreviewKind {
        self.inner.preview.kind
    }

    #[must_use]
    pub fn preview_text(&self) -> &str {
        &self.inner.preview.text
    }

    #[must_use]
    pub fn retained_preview_bytes(&self) -> usize {
        self.inner.preview.pixels_bgra.len()
            + self.inner.preview.text.len()
            + self.inner.text_lines.iter().map(String::len).sum::<usize>()
    }

    #[must_use]
    pub fn retained_sibling_count(&self) -> usize {
        self.inner.siblings.len()
    }

    #[must_use]
    pub fn has_active_controller(&self) -> bool {
        self.inner.preview_controller.is_some()
    }

    #[must_use]
    pub fn provider_invocations(&self) -> u64 {
        self.inner
            .preview_controller
            .as_ref()
            .map_or(0, PreviewController::provider_invocations)
    }

    pub fn close_if_matching_paths(&mut self, target_paths: &[String]) -> bool {
        if !self.is_open() || target_paths.is_empty() {
            return false;
        }
        let cur = self.current_file_path();
        if cur.is_empty() {
            return false;
        }
        if target_paths
            .iter()
            .any(|t| is_same_or_descendant_windows_path(&cur, t))
        {
            self.close();
            return true;
        }
        false
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        !self.inner.hwnd.0.is_null()
            // SAFETY: Querying Win32 visibility of owned Quick Look HWND.
            && unsafe { IsWindowVisible(self.inner.hwnd).as_bool() }
    }

    #[must_use]
    pub fn hwnd(&self) -> HWND {
        self.inner.hwnd
    }

    #[must_use]
    pub fn current_file_path(&self) -> String {
        if !self.inner.current_target_path.is_empty() {
            return self.inner.current_target_path.clone();
        }
        self.inner
            .siblings
            .get(self.inner.current_index)
            .map(|e| e.path)
            .unwrap_or_default()
    }

    pub fn apply_theme(&mut self, dark_theme: bool) {
        self.inner.dark_theme = dark_theme;
        if !self.inner.hwnd.0.is_null() {
            self.inner.apply_window_chrome();
            // SAFETY: Repainting Quick Look window after theme switch.
            unsafe {
                let _ = InvalidateRect(Some(self.inner.hwnd), None, false);
            }
        }
    }
}

impl Drop for QuickLookWindow {
    fn drop(&mut self) {
        self.close();
    }
}

impl QuickLookInner {
    fn apply_window_chrome(&self) {
        if self.hwnd.0.is_null() {
            return;
        }
        apply_immersive_dark_title_bar(self.hwnd, self.dark_theme);
        let corner = DWMWCP_ROUNDSMALL.0 as u32;
        // SAFETY: Applying Windows 11 small rounded window corner preference.
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const corner).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }

    fn retire_window(&mut self) {
        self.callback_alive.store(false, Ordering::Release);
        // Close receiver admission BEFORE draining or tearing down worker state (H4/H6).
        self.delivery_slot.close();
        if let Some(ctrl) = self.preview_controller.take() {
            ctrl.retire_nonblocking();
        }
        self.current_request_id = 0;
        self.current_target_path.clear();
        self.current_target_path.shrink_to_fit();
        self.loading = false;
        self.preview = BridgePreviewResult::default();
        self.preview_bitmap = None;
        self.text_lines.clear();
        self.text_lines.shrink_to_fit();
        self.siblings = QuickLookSiblings::Empty;
        self.current_index = 0;
        self.current_file_size = 0;
        self.current_is_dir = false;
        self.discard_d2d_resources();
        self.hwnd = HWND::default();
    }

    fn load_current_file(&mut self) {
        // Revoke old request identity and cancel/drop any in-flight or queued result
        // BEFORE any early target rejection (H5).
        self.current_request_id = 0;
        self.current_target_path.clear();
        self.delivery_slot.invalidate_request();
        if let Some(ctrl) = self.preview_controller.as_ref() {
            ctrl.clear();
        }

        self.preview = BridgePreviewResult::default();
        self.preview_bitmap = None;
        self.text_lines.clear();
        self.zoom = 1.0;
        self.fit_mode = true;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.text_scroll_y = 0.0;
        self.loading = false;
        self.current_file_size = 0;
        self.current_is_dir = false;

        let Some(entry) = self.siblings.get(self.current_index) else {
            self.invalidate();
            return;
        };
        if entry.path.is_empty() {
            self.invalidate();
            return;
        }
        self.current_target_path = entry.path.clone();

        // Fast zero-I/O rejection ONLY when caller already supplied in-memory metadata (H7).
        // Slow path-dependent filesystem checks (GetFileAttributesExW / CfGetPlaceholderState)
        // run off the UI thread inside PreviewController.
        if entry.metadata_known {
            self.current_is_dir = entry.is_directory;
            self.current_file_size = entry.size_bytes;
            if entry.is_directory {
                self.preview.state = BridgePreviewState::Unsupported;
                self.invalidate();
                return;
            }
            if is_cloud_placeholder_attributes(entry.attributes) {
                self.preview.state = BridgePreviewState::CloudPlaceholder;
                self.invalidate();
                return;
            }
            if self.preview_limit_bytes > 0 && entry.size_bytes > self.preview_limit_bytes {
                self.preview.state = BridgePreviewState::TooLarge;
                self.invalidate();
                return;
            }
        }

        if let Some(ctrl) = self.preview_controller.as_ref() {
            self.loading = true;
            self.current_request_id = ctrl.request(BridgePreviewDescriptor {
                path: entry.path,
                size_bytes: if entry.metadata_known {
                    entry.size_bytes
                } else {
                    0
                },
                max_bytes: self.preview_limit_bytes,
                enforce_max_bytes: true,
                attributes: if entry.metadata_known {
                    entry.attributes
                } else {
                    0
                },
                is_directory: entry.metadata_known && entry.is_directory,
                ..Default::default()
            });
        }
        self.invalidate();
    }

    fn step_file(&mut self, delta: isize) {
        if self.siblings.is_empty() {
            return;
        }
        let len = self.siblings.len() as isize;
        let next = (self.current_index as isize + delta).rem_euclid(len) as usize;
        if next != self.current_index {
            self.current_index = next;
            self.load_current_file();
        }
    }

    fn invalidate(&self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: Invalidating client area without erasing background.
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    fn ensure_d2d_resources(&mut self) -> bool {
        if self.d2d_factory.is_none() {
            let opts = D2D1_FACTORY_OPTIONS::default();
            // SAFETY: Creating single-threaded D2D1 factory.
            self.d2d_factory = unsafe {
                D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&opts))
                    .ok()
            };
        }
        if self.dwrite_factory.is_none() {
            // SAFETY: Creating shared DirectWrite factory.
            self.dwrite_factory =
                unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED).ok() };
        }
        if self.render_target.is_none()
            && let Some(factory) = self.d2d_factory.as_ref()
            && !self.hwnd.0.is_null()
        {
            let mut rc = RECT::default();
            // SAFETY: Querying client dimensions of Quick Look window.
            unsafe {
                let _ = GetClientRect(self.hwnd, &raw mut rc);
            }
            let size = D2D_SIZE_U {
                width: (rc.right - rc.left).max(1) as u32,
                height: (rc.bottom - rc.top).max(1) as u32,
            };
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES::default();
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd: self.hwnd,
                pixelSize: size,
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            // SAFETY: Creating `ID2D1HwndRenderTarget` bound to `self.hwnd`.
            if let Ok(rt) = unsafe { factory.CreateHwndRenderTarget(&rt_props, &hwnd_props) } {
                // SAFETY: Setting grayscale text AA for crisp rendering.
                unsafe {
                    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                }
                self.render_target = Some(rt);
            }
        }

        if let Some(dw) = self.dwrite_factory.as_ref()
            && self.title_format.is_none()
        {
            let ui_fam = HSTRING::from(resolve_ui_text_font_family(Some(dw)));
            let locale = HSTRING::from("");
            // SAFETY: Creating DirectWrite text formats for title, caption, and monospace code.
            unsafe {
                self.title_format = dw
                    .CreateTextFormat(
                        &ui_fam,
                        None,
                        DWRITE_FONT_WEIGHT_SEMI_BOLD,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        14.0,
                        &locale,
                    )
                    .ok();
                self.caption_format = dw
                    .CreateTextFormat(
                        &ui_fam,
                        None,
                        DWRITE_FONT_WEIGHT_REGULAR,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        12.0,
                        &locale,
                    )
                    .ok();
                if let Some(cf) = self.caption_format.as_ref() {
                    let _ = cf.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                    let _ = cf.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                    let _ = cf.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                }
                let mono = HSTRING::from("Cascadia Mono");
                let consolas = HSTRING::from("Consolas");
                self.code_format = dw
                    .CreateTextFormat(
                        &mono,
                        None,
                        DWRITE_FONT_WEIGHT_REGULAR,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        12.5,
                        &locale,
                    )
                    .or_else(|_| {
                        dw.CreateTextFormat(
                            &consolas,
                            None,
                            DWRITE_FONT_WEIGHT_REGULAR,
                            DWRITE_FONT_STYLE_NORMAL,
                            DWRITE_FONT_STRETCH_NORMAL,
                            12.5,
                            &locale,
                        )
                    })
                    .ok();
                if let Some(cf) = self.code_format.as_ref() {
                    let _ = cf.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                }
                let _ = resolve_ui_icon_font_family(Some(dw));
            }
        }
        self.render_target.is_some()
    }

    fn discard_d2d_resources(&mut self) {
        self.preview_bitmap = None;
        self.solid_brush = None;
        self.render_target = None;
    }

    fn solid_brush_color(&mut self, color: D2D1_COLOR_F) -> Option<ID2D1Brush> {
        let rt = self.render_target.as_ref()?;
        if self.solid_brush.is_none() {
            // SAFETY: Creating single cached `ID2D1SolidColorBrush` on `render_target`.
            self.solid_brush = unsafe { rt.CreateSolidColorBrush(&color, None).ok() };
        } else if let Some(b) = self.solid_brush.as_ref() {
            // SAFETY: Updating cached solid brush color in place.
            unsafe {
                b.SetColor(&color);
            }
        }
        self.solid_brush
            .as_ref()
            .and_then(|b| b.cast::<ID2D1Brush>().ok())
    }

    fn rebuild_lines(&mut self) {
        self.text_lines = self.preview.text.lines().map(str::to_owned).collect();
    }

    fn paint(&mut self) {
        if !self.ensure_d2d_resources() {
            return;
        }
        let theme = get_ui_theme(self.dark_theme);
        let Some(rt) = self.render_target.clone() else {
            return;
        };

        // Materialize bitmap on demand when an image preview arrived.
        if self.preview.kind == BridgePreviewKind::Image
            && self.preview_bitmap.is_none()
            && self.preview.width > 0
            && self.preview.height > 0
            && self.preview.pixels_bgra.len()
                >= (self.preview.width as usize) * (self.preview.height as usize) * 4
        {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            // SAFETY: Uploading premultiplied `32bppBGRA` preview pixels into `ID2D1Bitmap`.
            self.preview_bitmap = unsafe {
                rt.CreateBitmap(
                    D2D_SIZE_U {
                        width: self.preview.width,
                        height: self.preview.height,
                    },
                    Some(self.preview.pixels_bgra.as_ptr().cast::<c_void>()),
                    self.preview.width * 4,
                    &props,
                )
                .ok()
            };
        }

        // SAFETY: `GetSize` returns DIP size of the `ID2D1HwndRenderTarget`.
        let rt_size = unsafe { rt.GetSize() };
        let w = rt_size.width;
        let h = rt_size.height;

        // Compute header buttons (`Prev`, `Next`, `Open`, `Copy Path`, `Close`).
        let mut bx = w - 12.0;
        let btn_widths = [54.0, 54.0, 58.0, 78.0, 58.0];
        for i in (0..5).rev() {
            let bw = btn_widths[i];
            self.header_btn_rects[i] = RectF::new(bx - bw, 8.0, bx, K_HEADER_H - 8.0);
            bx -= bw + 6.0;
        }

        // SAFETY: `BeginDraw` pairs with `EndDraw` below.
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&to_d2d_color(theme.background)));
        }

        // Header strip.
        if let Some(hdr_b) = self.solid_brush_color(to_d2d_color(theme.surface_subtle)) {
            // SAFETY: Filling Quick Look header strip.
            unsafe {
                rt.FillRectangle(
                    &D2D_RECT_F {
                        left: 0.0,
                        top: 0.0,
                        right: w,
                        bottom: K_HEADER_H,
                    },
                    &hdr_b,
                );
            }
        }

        let file_path = self.current_target_path.clone();
        let file_name = Path::new(&file_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&file_path);
        let title_str = format!(
            "{file_name}  \u{2022}  {}  ({} / {})",
            treemap_format_size(self.current_file_size),
            self.current_index + 1,
            self.siblings.len().max(1)
        );
        if let (Some(fmt), Some(tb)) = (
            self.title_format.clone(),
            self.solid_brush_color(to_d2d_color(theme.text)),
        ) {
            let wide: Vec<u16> = title_str.encode_utf16().collect();
            // SAFETY: Drawing Quick Look title text.
            unsafe {
                rt.DrawText(
                    &wide,
                    &fmt,
                    &D2D_RECT_F {
                        left: 14.0,
                        top: 10.0,
                        right: (self.header_btn_rects[0].left - 10.0).max(20.0),
                        bottom: K_HEADER_H - 6.0,
                    },
                    &tb,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }

        let btn_labels = ["Prev", "Next", "Open", "Copy Path", "Close"];
        for (i, label) in btn_labels.iter().enumerate() {
            let br = self.header_btn_rects[i];
            let bg_col = if self.hovered_btn == Some(i) {
                theme.hover_overlay
            } else {
                theme.surface_elevated
            };
            if let Some(bg_b) = self.solid_brush_color(to_d2d_color(bg_col)) {
                // SAFETY: Drawing header action button background.
                unsafe {
                    rt.FillRectangle(&to_d2d_rect(br), &bg_b);
                }
            }
            if let (Some(fmt), Some(tb)) = (
                self.caption_format.clone(),
                self.solid_brush_color(to_d2d_color(theme.text)),
            ) {
                let wide: Vec<u16> = label.encode_utf16().collect();
                // SAFETY: Drawing button caption.
                unsafe {
                    rt.DrawText(
                        &wide,
                        &fmt,
                        &to_d2d_rect(br),
                        &tb,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            }
        }

        let body = RectF::new(0.0, K_HEADER_H, w, h);
        if self.loading {
            self.paint_state_card(
                &rt,
                &theme,
                body,
                "Loading preview\u{2026}",
                "Reading selected item.",
            );
        } else if self.preview.kind == BridgePreviewKind::Image
            && let Some(bmp) = self.preview_bitmap.clone()
        {
            let fitted = compute_letterbox_rect(
                ff_ui_core::ui_theme::RectF::new(
                    body.left + 16.0,
                    body.top + 16.0,
                    body.right - 16.0,
                    body.bottom - 16.0,
                ),
                self.preview.width as f32,
                self.preview.height as f32,
            );
            let draw_r = if self.fit_mode {
                fitted
            } else {
                let cx = (body.left + body.right) * 0.5 + self.pan_x;
                let cy = (body.top + body.bottom) * 0.5 + self.pan_y;
                let dw = self.preview.width as f32 * self.zoom;
                let dh = self.preview.height as f32 * self.zoom;
                RectF::new(cx - dw * 0.5, cy - dh * 0.5, cx + dw * 0.5, cy + dh * 0.5)
            };
            // SAFETY: Drawing decoded image bitmap centered with letterbox/zoom.
            unsafe {
                rt.DrawBitmap(
                    &bmp,
                    Some(&to_d2d_rect(draw_r)),
                    1.0,
                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    None,
                );
            }
        } else if self.preview.kind == BridgePreviewKind::Text {
            self.paint_text_body(&rt, &theme, body);
        } else {
            let st = match self.preview.state {
                BridgePreviewState::CloudPlaceholder => PreviewState::CloudPlaceholder,
                BridgePreviewState::TooLarge => PreviewState::TooLarge,
                BridgePreviewState::PermissionDenied => PreviewState::PermissionDenied,
                BridgePreviewState::Unavailable => PreviewState::Unavailable,
                BridgePreviewState::Disabled => PreviewState::Disabled,
                _ => PreviewState::Unsupported,
            };
            if let Some(pres) = resolve_preview_state_presentation(st) {
                self.paint_state_card(&rt, &theme, body, pres.title, pres.message);
            }
        }

        // SAFETY: Completing frame and recovering from `D2DERR_RECREATE_TARGET`.
        let end_res = unsafe { rt.EndDraw(None, None) };
        if let Err(err) = end_res
            && err.code().0 == K_D2DERR_RECREATE_TARGET
        {
            self.discard_d2d_resources();
        }
        // Keep `ensure_solid_brush` / `fill_rounded_rect` / `draw_rounded_rect` / `draw_text_*` usage clean.
        let _ = (
            ensure_solid_brush,
            fill_rounded_rect,
            draw_rounded_rect,
            draw_text_at,
            draw_text_centered,
        );
    }

    fn paint_state_card(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        theme: &UiTheme,
        body: RectF,
        title: &str,
        message: &str,
    ) {
        if let (Some(fmt), Some(tb)) = (
            self.title_format.clone(),
            self.solid_brush_color(to_d2d_color(theme.text)),
        ) {
            let wide: Vec<u16> = title.encode_utf16().collect();
            let cy = (body.top + body.bottom) * 0.5;
            // SAFETY: Drawing centered state card title.
            unsafe {
                rt.DrawText(
                    &wide,
                    &fmt,
                    &D2D_RECT_F {
                        left: body.left + 24.0,
                        top: cy - 26.0,
                        right: body.right - 24.0,
                        bottom: cy,
                    },
                    &tb,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
        if let (Some(fmt), Some(tb)) = (
            self.caption_format.clone(),
            self.solid_brush_color(to_d2d_color(theme.text_secondary)),
        ) {
            let wide: Vec<u16> = message.encode_utf16().collect();
            let cy = (body.top + body.bottom) * 0.5;
            // SAFETY: Drawing centered state card explanation.
            unsafe {
                rt.DrawText(
                    &wide,
                    &fmt,
                    &D2D_RECT_F {
                        left: body.left + 24.0,
                        top: cy + 4.0,
                        right: body.right - 24.0,
                        bottom: cy + 30.0,
                    },
                    &tb,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
    }

    fn paint_text_body(&mut self, rt: &ID2D1HwndRenderTarget, theme: &UiTheme, body: RectF) {
        let Some(code_fmt) = self.code_format.clone() else {
            return;
        };
        if let Some(gutter_b) = self.solid_brush_color(to_d2d_color(theme.surface_subtle)) {
            // SAFETY: Filling 52-DIP line-number gutter.
            unsafe {
                rt.FillRectangle(
                    &D2D_RECT_F {
                        left: body.left,
                        top: body.top,
                        right: body.left + K_GUTTER_W,
                        bottom: body.bottom,
                    },
                    &gutter_b,
                );
            }
        }
        // SAFETY: Clipping text rendering to `body`.
        unsafe {
            rt.PushAxisAlignedClip(
                &to_d2d_rect(body),
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED,
            );
        }

        let first = (self.text_scroll_y / K_LINE_H).floor().max(0.0) as usize;
        let vis_count = ((body.bottom - body.top) / K_LINE_H).ceil().max(0.0) as usize + 2;
        let end = (first + vis_count).min(self.text_lines.len());

        let lines_snapshot: Vec<String> = self.text_lines[first..end].to_vec();
        for (off, line) in lines_snapshot.iter().enumerate() {
            let idx = first + off;
            let y0 = body.top + idx as f32 * K_LINE_H - self.text_scroll_y;
            let y1 = y0 + K_LINE_H;

            let num_str = format!("{:>4}", idx + 1);
            if let Some(gb) = self.solid_brush_color(to_d2d_color(theme.text_tertiary)) {
                let w_num: Vec<u16> = num_str.encode_utf16().collect();
                // SAFETY: Drawing line number in gutter.
                unsafe {
                    rt.DrawText(
                        &w_num,
                        &code_fmt,
                        &D2D_RECT_F {
                            left: body.left + 6.0,
                            top: y0,
                            right: body.left + K_GUTTER_W - 6.0,
                            bottom: y1,
                        },
                        &gb,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            }

            let trimmed = line.trim_start();
            let line_col = if trimmed.starts_with("//") || trimmed.starts_with('#') {
                theme.success
            } else if trimmed.starts_with("fn ")
                || trimmed.starts_with("pub ")
                || trimmed.starts_with("struct ")
                || trimmed.starts_with("class ")
                || trimmed.starts_with("import ")
            {
                theme.accent
            } else if trimmed.contains('"') {
                theme.warning
            } else {
                theme.text
            };
            if let Some(tb) = self.solid_brush_color(to_d2d_color(line_col)) {
                let w_line: Vec<u16> = ff_ui_core::preview_model::drawable_line_part(line)
                    .encode_utf16()
                    .collect();
                // SAFETY: Drawing syntax-tinted text line.
                unsafe {
                    rt.DrawText(
                        &w_line,
                        &code_fmt,
                        &D2D_RECT_F {
                            left: body.left + K_GUTTER_W + 10.0,
                            top: y0,
                            right: body.right - 12.0,
                            bottom: y1,
                        },
                        &tb,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            }
        }
        // SAFETY: Matching `PushAxisAlignedClip`.
        unsafe {
            rt.PopAxisAlignedClip();
        }
    }
}

unsafe extern "system" fn quick_look_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `QuickLookInner` is heap-pinned in `QuickLookWindow` while `hwnd` exists.
    unsafe {
        let mut inner_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut QuickLookInner;
        if msg == WM_NCCREATE && lparam.0 != 0 {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            inner_ptr = cs.lpCreateParams.cast::<QuickLookInner>();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, inner_ptr as isize);
        }
        let Some(inner) = inner_ptr.as_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        let dpi = dpi_scale_for_window(hwnd);
        let to_dip = |px: i32| -> f32 { px as f32 / dpi.max(0.5) };
        let unpack = |lp: LPARAM| -> (i32, i32) {
            let raw = lp.0 as usize;
            (
                ((raw & 0xFFFF) as u16) as i16 as i32,
                (((raw >> 16) & 0xFFFF) as u16) as i16 as i32,
            )
        };

        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                inner.paint();
                let _ = ValidateRect(Some(hwnd), None);
                LRESULT(0)
            }
            WM_SIZE => {
                if let Some(rt) = inner.render_target.as_ref() {
                    let w = (lparam.0 & 0xFFFF) as u32;
                    let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                    if w > 0 && h > 0 {
                        let _ = rt.Resize(&D2D_SIZE_U {
                            width: w,
                            height: h,
                        });
                    }
                }
                inner.invalidate();
                LRESULT(0)
            }
            WM_DPICHANGED => {
                ff_ui_win32::util::apply_suggested_dpi_bounds(hwnd, lparam);
                inner.discard_d2d_resources();
                inner.invalidate();
                LRESULT(0)
            }
            x if x == K_MSG_PREVIEW_READY => {
                if inner.callback_alive.load(Ordering::Acquire)
                    && let Some(delivery) = inner.delivery_slot.take_ready(
                        inner.window_generation,
                        inner.current_request_id,
                        &inner.current_target_path,
                    )
                {
                    inner.loading = false;
                    if delivery.result.file_size_bytes > 0 {
                        inner.current_file_size = delivery.result.file_size_bytes;
                    }
                    inner.preview = delivery.result;
                    inner.preview_bitmap = None;
                    if inner.preview.kind == BridgePreviewKind::Text {
                        inner.rebuild_lines();
                    }
                    inner.invalidate();
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if !inner.tracking_mouse_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&raw mut tme);
                    inner.tracking_mouse_leave = true;
                }
                let (px, py) = unpack(lparam);
                if inner.panning {
                    let dx = (px - inner.last_mouse.x) as f32 / dpi.max(0.5);
                    let dy = (py - inner.last_mouse.y) as f32 / dpi.max(0.5);
                    inner.pan_x += dx;
                    inner.pan_y += dy;
                    inner.last_mouse = POINT { x: px, y: py };
                    inner.invalidate();
                    return LRESULT(0);
                }
                let xd = to_dip(px);
                let yd = to_dip(py);
                let prev = inner.hovered_btn;
                inner.hovered_btn = inner
                    .header_btn_rects
                    .iter()
                    .position(|r| r.contains(xd, yd));
                if prev != inner.hovered_btn {
                    inner.invalidate();
                }
                LRESULT(0)
            }
            x if x == K_WM_MOUSELEAVE => {
                inner.tracking_mouse_leave = false;
                if inner.hovered_btn.is_some() {
                    inner.hovered_btn = None;
                    inner.invalidate();
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let (px, py) = unpack(lparam);
                let xd = to_dip(px);
                let yd = to_dip(py);
                if let Some(btn) = inner
                    .header_btn_rects
                    .iter()
                    .position(|r| r.contains(xd, yd))
                {
                    match btn {
                        0 => inner.step_file(-1),
                        1 => inner.step_file(1),
                        2 => {
                            if let Some(cb) = inner.open_file_cb.as_ref()
                                && !inner.current_target_path.is_empty()
                            {
                                cb(&inner.current_target_path);
                            }
                        }
                        3 => {
                            if let Some(cb) = inner.copy_path_cb.as_ref()
                                && !inner.current_target_path.is_empty()
                            {
                                cb(&inner.current_target_path);
                            }
                        }
                        4 => {
                            let _ = DestroyWindow(hwnd);
                        }
                        _ => {}
                    }
                    return LRESULT(0);
                }
                if msg == WM_LBUTTONDBLCLK {
                    if inner.preview.kind == BridgePreviewKind::Image {
                        inner.fit_mode = !inner.fit_mode;
                        inner.zoom = 1.0;
                        inner.pan_x = 0.0;
                        inner.pan_y = 0.0;
                        inner.invalidate();
                    }
                } else if inner.preview.kind == BridgePreviewKind::Image && !inner.fit_mode {
                    inner.panning = true;
                    inner.last_mouse = POINT { x: px, y: py };
                    SetCapture(hwnd);
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                if inner.panning {
                    inner.panning = false;
                    let _ = ReleaseCapture();
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) as u16) as i16 as i32;
                if inner.preview.kind == BridgePreviewKind::Image {
                    inner.fit_mode = false;
                    let factor = if delta > 0 { 1.18 } else { 1.0 / 1.18 };
                    inner.zoom = (inner.zoom * factor).clamp(0.15, 8.0);
                    inner.invalidate();
                } else if inner.preview.kind == BridgePreviewKind::Text {
                    let max_scroll = (inner.text_lines.len() as f32 * K_LINE_H - 200.0).max(0.0);
                    let step = -(delta as f32 / 120.0) * (K_LINE_H * 3.0);
                    inner.text_scroll_y = (inner.text_scroll_y + step).clamp(0.0, max_scroll);
                    inner.invalidate();
                }
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_ESCAPE.0 || vk == VK_SPACE.0 {
                    let _ = DestroyWindow(hwnd);
                } else if vk == VK_LEFT.0 {
                    inner.step_file(-1);
                } else if vk == VK_RIGHT.0 {
                    inner.step_file(1);
                } else if inner.preview.kind == BridgePreviewKind::Text {
                    let max_scroll = (inner.text_lines.len() as f32 * K_LINE_H - 200.0).max(0.0);
                    match vk {
                        x if x == VK_UP.0 => {
                            inner.text_scroll_y = (inner.text_scroll_y - K_LINE_H).max(0.0);
                        }
                        x if x == VK_DOWN.0 => {
                            inner.text_scroll_y = (inner.text_scroll_y + K_LINE_H).min(max_scroll);
                        }
                        x if x == VK_PRIOR.0 => {
                            inner.text_scroll_y = (inner.text_scroll_y - K_LINE_H * 15.0).max(0.0);
                        }
                        x if x == VK_NEXT.0 => {
                            inner.text_scroll_y =
                                (inner.text_scroll_y + K_LINE_H * 15.0).min(max_scroll);
                        }
                        x if x == VK_HOME.0 => inner.text_scroll_y = 0.0,
                        x if x == VK_END.0 => inner.text_scroll_y = max_scroll,
                        _ => {}
                    }
                    inner.invalidate();
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                inner.retire_window();
                drain_owned_messages_on_destroy(hwnd, K_MSG_PREVIEW_READY, |_| {});
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    fn shown_window(files: usize) -> QuickLookWindow {
        let mut window = QuickLookWindow::new();
        let siblings = (0..files)
            .map(|i| format!(r"C:\ff-quick-look-test\missing{i}.png"))
            .collect::<Vec<_>>();
        assert!(window.show(HWND::default(), siblings, 0, false, 1024));
        window
    }

    fn send(window: &QuickLookWindow, msg: u32, wparam: usize, lparam: isize) {
        // SAFETY: Synchronous message to a window of this thread; a pointer in `lparam`
        // refers to a local of the caller.
        unsafe {
            SendMessageW(
                window.inner.hwnd,
                msg,
                Some(WPARAM(wparam)),
                Some(LPARAM(lparam)),
            );
        }
    }

    #[test]
    fn moving_to_a_monitor_with_another_scale_resizes_the_window() {
        let window = shown_window(1);
        let suggested = RECT {
            left: 40,
            top: 30,
            right: 940,
            bottom: 730,
        };
        send(
            &window,
            WM_DPICHANGED,
            144 | (144 << 16),
            (&raw const suggested) as isize,
        );
        let mut actual = RECT::default();
        // SAFETY: `actual` is valid storage for the live window's bounds.
        unsafe { GetWindowRect(window.inner.hwnd, &raw mut actual).unwrap() };
        assert_eq!(actual, suggested);
    }

    #[test]
    fn a_double_click_switches_the_image_size_but_two_fast_clicks_stay_two_button_presses() {
        let mut window = shown_window(4);
        // SAFETY: Querying the class style of a live window.
        let style = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetClassLongPtrW(
                window.inner.hwnd,
                windows::Win32::UI::WindowsAndMessaging::GCL_STYLE,
            )
        };
        assert_ne!(style as u32 & CS_DBLCLKS.0, 0, "Windows must report them");

        window.inner.preview.kind = BridgePreviewKind::Image;
        let fit = window.inner.fit_mode;
        send(&window, WM_LBUTTONDBLCLK, 1, (300 << 16) | 300);
        assert_ne!(window.inner.fit_mode, fit);

        // The second press on "next file" of a fast pair arrives as a double-click.
        window.inner.header_btn_rects[1] = RectF::new(0.0, 0.0, 20.0, 20.0);
        window.inner.header_btn_rects[0] = RectF::default();
        send(&window, WM_LBUTTONDOWN, 1, (5 << 16) | 5);
        window.inner.header_btn_rects[1] = RectF::new(0.0, 0.0, 20.0, 20.0);
        window.inner.header_btn_rects[0] = RectF::default();
        send(&window, WM_LBUTTONDBLCLK, 1, (5 << 16) | 5);
        assert_eq!(window.inner.current_index, 2);
    }
}
