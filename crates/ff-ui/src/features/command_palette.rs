//! Fluent 2 Command Palette popup (`CommandPalette.*`), implementing
//! [`CommandPaletteHost`] with double-buffered GDI paint, subclassed
//! `LBS_OWNERDRAWFIXED` list box, `PaletteFocus` focus verification, and
//! inert disabled-reason status footer.

use std::ffi::c_void;

use ff_protocol::settings::{load_legacy_shortcut_settings, shortcut_settings_path};
use ff_ui_core::commands::{
    CommandContext, CommandRegistry, SelectionKind, ShortcutMap, command_display_glyph,
    noop_handler, register_baseline_commands, search_commands,
};
use ff_ui_core::seams::palette_focus::probe_palette_focus_ready;
use ff_ui_core::seams::window_probe::WindowId;
use ff_ui_core::ui_theme::{UiMetrics, get_ui_theme};
use ff_ui_win32::d2d_renderer::{resolve_ui_icon_font_family, resolve_ui_text_font_family};
use ff_ui_win32::guards::{OwnedHbrush, OwnedHfont, SubclassGuard};
use ff_ui_win32::native_chrome::apply_immersive_dark_title_bar;
use ff_ui_win32::ui_style::{gdi_rounded_rect, system_high_contrast, to_colorref};
use ff_ui_win32::util::{Win32WindowProbe, dpi_scale_for_window, from_wide, to_wide_null};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetSysColor, HDC, HGDIOBJ,
    InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::NotifyWinEvent;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED, ODT_LISTBOX};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, SetFocus, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_DROPSHADOW, CreateWindowExW, DefWindowProcW, DestroyWindow, EN_CHANGE,
    ES_AUTOHSCROLL, EVENT_OBJECT_FOCUS, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, HMENU, IDC_ARROW, IsWindow, IsWindowVisible,
    LB_ADDSTRING, LB_GETCOUNT, LB_GETCURSEL, LB_RESETCONTENT, LB_SETCURSEL, LB_SETITEMHEIGHT,
    LBN_DBLCLK, LBS_HASSTRINGS, LBS_NOTIFY, LBS_OWNERDRAWFIXED, LoadCursorW, OBJID_CLIENT,
    RegisterClassExW, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_ACTIVATE, WM_CHAR, WM_COMMAND, WM_CREATE, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_DESTROY,
    WM_DPICHANGED, WM_DRAWITEM, WM_ERASEBKGND, WM_KEYDOWN, WM_MEASUREITEM, WM_NCCREATE, WM_PAINT,
    WM_SETFONT, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
    WS_VSCROLL,
};
use windows_core::PCWSTR;

const K_EM_SETSEL: u32 = 0x00B1;
const K_WM_GETDLGCODE: u32 = 0x0087;
const K_DLGC_WANTALLKEYS: isize = 0x0004;

use crate::shell_bridge::{BridgeCommandContext, BridgeHwnd, CommandPaletteHost};

const K_EDIT_ID: usize = 2001;
const K_LIST_ID: usize = 2002;
const K_LIST_SUBCLASS_ID: usize = 0x4643_5031; // 'FCP1'
const K_EDIT_SUBCLASS_ID: usize = 0x4643_5032; // 'FCP2'
const WA_INACTIVE_VAL: usize = 0;

/// Loads the shortcuts in effect: those of the shortcut file or, without a usable one, those that
/// older versions kept in the settings file.
pub(crate) fn load_shortcuts_from_disk(registry: &CommandRegistry, shortcuts: &mut ShortcutMap) {
    shortcuts.reset_defaults(registry);
    if let Some(path) = shortcut_settings_path()
        && let Ok(json) = std::fs::read_to_string(&path)
        && shortcuts.load_json_str(&json, registry, |_| {})
    {
        return;
    }
    let legacy = load_legacy_shortcut_settings().bindings;
    if !legacy.is_empty() {
        let _ = shortcuts.import_legacy(&legacy, registry, |_| {});
    }
}

pub type CommandExecuteCallback = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
struct CachedPaletteRow {
    command_id: String,
    display_name: String,
    category: String,
    shortcut_text: String,
    disabled_reason: String,
    glyph: &'static str,
    enabled: bool,
}

struct PaletteInner {
    owner: HWND,
    frame: HWND,
    edit: HWND,
    list: HWND,
    registry: CommandRegistry,
    shortcuts: ShortcutMap,
    on_execute: CommandExecuteCallback,
    context: CommandContext,
    results: Vec<CachedPaletteRow>,
    inline_status: String,
    input_box_rect: RECT,
    divider_y: i32,
    status_top_y: i32,
    visible: bool,
    dark_theme: bool,
    palette_font: Option<OwnedHfont>,
    glyph_font: Option<OwnedHfont>,
    badge_font: Option<OwnedHfont>,
    ctl_edit_brush: Option<OwnedHbrush>,
    ctl_list_brush: Option<OwnedHbrush>,
    edit_subclass: Option<SubclassGuard<HWND>>,
    list_subclass: Option<SubclassGuard<ListRedirectState>>,
}

fn edit_subclass_proc(
    _hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    frame_hwnd: &mut HWND,
) -> Option<LRESULT> {
    if msg == K_WM_GETDLGCODE {
        return Some(LRESULT(K_DLGC_WANTALLKEYS));
    }
    if msg == WM_KEYDOWN {
        let vk = wparam.0 as u16;
        if vk == VK_UP.0 || vk == VK_DOWN.0 || vk == VK_RETURN.0 || vk == VK_ESCAPE.0 {
            if !frame_hwnd.0.is_null() {
                // SAFETY: Forwarding navigation, Execute, and Escape keys directly from `EDIT` to palette frame.
                unsafe {
                    let _ = SendMessageW(*frame_hwnd, WM_KEYDOWN, Some(wparam), Some(lparam));
                }
            }
            return Some(LRESULT(0));
        }
    } else if msg == WM_CHAR && (wparam.0 == 0x0D || wparam.0 == 0x1B) {
        // Swallow Return/Escape WM_CHAR to prevent Win32 single-line EDIT beep.
        return Some(LRESULT(0));
    }
    None
}

struct ListRedirectState {
    edit_hwnd: HWND,
    frame_hwnd: HWND,
}

fn list_subclass_proc(
    _hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    state: &mut ListRedirectState,
) -> Option<LRESULT> {
    if msg == K_WM_GETDLGCODE {
        return Some(LRESULT(K_DLGC_WANTALLKEYS));
    }
    if msg == WM_CHAR && !state.edit_hwnd.0.is_null() {
        // SAFETY: Redirecting character typing back to the single-line `EDIT`.
        unsafe {
            let _ = SetFocus(Some(state.edit_hwnd));
            let _ = SendMessageW(state.edit_hwnd, WM_CHAR, Some(wparam), Some(lparam));
        }
        return Some(LRESULT(0));
    }
    if msg == WM_KEYDOWN {
        let vk = wparam.0 as u16;
        if vk == VK_RETURN.0 || vk == VK_ESCAPE.0 {
            // SAFETY: Forwarding Return / Escape to palette frame.
            unsafe {
                let _ = SendMessageW(state.frame_hwnd, WM_KEYDOWN, Some(wparam), Some(lparam));
            }
            return Some(LRESULT(0));
        }
        if vk != VK_UP.0 && vk != VK_DOWN.0 && !state.edit_hwnd.0.is_null() {
            // SAFETY: Redirecting caret/typing keys to the `EDIT` control.
            unsafe {
                let _ = SetFocus(Some(state.edit_hwnd));
                let _ = SendMessageW(state.edit_hwnd, WM_KEYDOWN, Some(wparam), Some(lparam));
            }
            return Some(LRESULT(0));
        }
    }
    None
}

/// Fluent 2 Command Palette overlay implementing [`CommandPaletteHost`].
pub struct CommandPalette {
    inner: Box<PaletteInner>,
}

impl CommandPalette {
    #[must_use]
    pub fn new(owner_hwnd: BridgeHwnd, on_execute: CommandExecuteCallback) -> Self {
        let mut registry = CommandRegistry::new();
        let _ = register_baseline_commands(&mut registry, &|_| noop_handler());
        let mut shortcuts = ShortcutMap::new();
        load_shortcuts_from_disk(&registry, &mut shortcuts);

        let mut palette = Self {
            inner: Box::new(PaletteInner {
                owner: HWND(owner_hwnd.0 as *mut c_void),
                frame: HWND::default(),
                edit: HWND::default(),
                list: HWND::default(),
                registry,
                shortcuts,
                on_execute,
                context: CommandContext::default(),
                results: Vec::new(),
                inline_status: String::new(),
                input_box_rect: RECT::default(),
                divider_y: 0,
                status_top_y: 0,
                visible: false,
                dark_theme: true,
                palette_font: None,
                glyph_font: None,
                badge_font: None,
                ctl_edit_brush: None,
                ctl_list_brush: None,
                edit_subclass: None,
                list_subclass: None,
            }),
        };
        if owner_hwnd.0 != 0 {
            palette.inner.create_frame();
        }
        palette
    }

    /// Exposes the underlying command registry for testing or shortcut inspection.
    #[must_use]
    pub fn registry(&self) -> &CommandRegistry {
        &self.inner.registry
    }

    /// Exposes the underlying shortcut map.
    #[must_use]
    pub fn shortcuts(&self) -> &ShortcutMap {
        &self.inner.shortcuts
    }

    /// Updates the shortcut map when user rebinds shortcuts in Settings.
    pub fn set_shortcuts(&mut self, shortcuts: ShortcutMap) {
        self.inner.shortcuts = shortcuts;
        if self.inner.visible {
            self.inner.refresh_results();
        }
    }
}

impl Drop for CommandPalette {
    fn drop(&mut self) {
        self.inner.edit_subclass = None;
        self.inner.list_subclass = None;
        if !self.inner.frame.0.is_null() {
            let frame = self.inner.frame;
            // SAFETY: Destroying owned popup frame HWND on drop.
            unsafe {
                if IsWindow(Some(frame)).as_bool() {
                    let _ = DestroyWindow(frame);
                }
            }
            self.inner.frame = HWND::default();
        }
    }
}

fn to_core_context(ctx: &BridgeCommandContext) -> CommandContext {
    let selection_kind = if !ctx.has_selection || ctx.selection_count == 0 {
        SelectionKind::Empty
    } else if ctx.selection_count == 1 {
        if ctx.is_directory {
            SelectionKind::SingleFolder
        } else {
            SelectionKind::SingleFile
        }
    } else if ctx.is_directory {
        SelectionKind::MultipleFolders
    } else {
        SelectionKind::MultipleFiles
    };
    CommandContext {
        selection_kind,
        clipboard_compatible: ctx.can_paste,
        browse_workspace: ctx.in_folder_view,
        file_operations_outstanding: ctx.file_operations_outstanding,
    }
}

impl PaletteInner {
    fn scaled(&self, dip: i32) -> i32 {
        let target = if !self.frame.0.is_null() {
            self.frame
        } else {
            self.owner
        };
        let scale = dpi_scale_for_window(target);
        (dip as f32 * scale + 0.5) as i32
    }

    fn create_frame(&mut self) {
        if !self.frame.0.is_null() {
            return;
        }
        let class_name = to_wide_null("FastFilesCommandPaletteFrame");
        // SAFETY: Registering popup window class with `CS_DROPSHADOW` once per process.
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
        // SAFETY: Loading standard arrow cursor from system resources.
        let arrow_cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(palette_frame_wnd_proc),
            hInstance: instance,
            hCursor: arrow_cursor,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `class_name` and `palette_frame_wnd_proc` remain valid for process lifetime.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let self_ptr: *mut PaletteInner = self;
        let empty = to_wide_null("");
        // SAFETY: `self` is heap-pinned inside `CommandPalette` (`Box<PaletteInner>`) and destroyed on `Drop`.
        let frame = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(empty.as_ptr()),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                self.scaled(560),
                self.scaled(420),
                Some(self.owner),
                None,
                Some(instance),
                Some(self_ptr.cast::<c_void>()),
            )
            .unwrap_or_default()
        };
        if frame.0.is_null() {
            return;
        }
        self.frame = frame;
        self.rebuild_fonts();
        self.reset_theme_brushes();
        self.apply_window_chrome();
        self.reposition();
    }

    fn rebuild_fonts(&mut self) {
        let ui_fam = to_wide_null(resolve_ui_text_font_family(None));
        let icon_fam = to_wide_null(resolve_ui_icon_font_family(None));
        let body_h = -self.scaled(UiMetrics::FONT_SIZE_BODY as i32);
        let badge_h = -self.scaled(UiMetrics::FONT_SIZE_CAPTION as i32);
        let glyph_h = -self.scaled(14);
        // SAFETY: Creating DPI-scaled GDI fonts stored in RAII `OwnedHfont` wrappers.
        unsafe {
            self.palette_font = OwnedHfont::from_raw(CreateFontW(
                body_h,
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
                CLEARTYPE_QUALITY,
                u32::from(DEFAULT_PITCH.0),
                PCWSTR(ui_fam.as_ptr()),
            ));
            self.badge_font = OwnedHfont::from_raw(CreateFontW(
                badge_h,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                u32::from(DEFAULT_PITCH.0),
                PCWSTR(ui_fam.as_ptr()),
            ));
            self.glyph_font = OwnedHfont::from_raw(CreateFontW(
                glyph_h,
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
                CLEARTYPE_QUALITY,
                u32::from(DEFAULT_PITCH.0),
                PCWSTR(icon_fam.as_ptr()),
            ));
        }
        if !self.edit.0.is_null()
            && let Some(f) = self.palette_font.as_ref()
        {
            // SAFETY: Applying `palette_font` to edit and list controls.
            unsafe {
                let fw = WPARAM(f.as_raw().0 as usize);
                let _ = SendMessageW(self.edit, WM_SETFONT, Some(fw), Some(LPARAM(1)));
                if !self.list.0.is_null() {
                    let _ = SendMessageW(self.list, WM_SETFONT, Some(fw), Some(LPARAM(1)));
                    let _ = SendMessageW(
                        self.list,
                        LB_SETITEMHEIGHT,
                        Some(WPARAM(0)),
                        Some(LPARAM(self.scaled(36) as isize)),
                    );
                }
            }
        }
    }

    fn reset_theme_brushes(&mut self) {
        let hc = system_high_contrast();
        let theme = get_ui_theme(self.dark_theme);
        // SAFETY: Querying Win32 colors and allocating GDI brushes.
        unsafe {
            let edit_col = if hc {
                COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
            } else {
                to_colorref(theme.surface_elevated)
            };
            let list_col = if hc {
                COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
            } else {
                to_colorref(theme.surface)
            };
            self.ctl_edit_brush = OwnedHbrush::from_raw(CreateSolidBrush(edit_col));
            self.ctl_list_brush = OwnedHbrush::from_raw(CreateSolidBrush(list_col));
        }
    }

    fn apply_window_chrome(&self) {
        if self.frame.0.is_null() {
            return;
        }
        let hc = system_high_contrast();
        apply_immersive_dark_title_bar(self.frame, self.dark_theme && !hc);
        let corner = DWMWCP_ROUND.0 as u32;
        let border = if hc {
            // SAFETY: Querying high-contrast system border color.
            unsafe { GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT) }
        } else {
            to_colorref(get_ui_theme(self.dark_theme).border).0
        };
        // SAFETY: Configuring Windows 11 rounded corners and subtle border color on `frame`.
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.frame,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const corner).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                self.frame,
                DWMWA_BORDER_COLOR,
                (&raw const border).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }

    fn read_query(&self) -> String {
        if self.edit.0.is_null() {
            return String::new();
        }
        // SAFETY: Reading current query string from child `EDIT`.
        unsafe {
            let len = GetWindowTextLengthW(self.edit);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let copied = GetWindowTextW(self.edit, &mut buf);
            from_wide(&buf[..copied as usize])
        }
    }

    fn refresh_results(&mut self) {
        let query = self.read_query();
        let found = search_commands(&self.registry, &self.shortcuts, &self.context, &query);
        self.results = found
            .into_iter()
            .map(|r| CachedPaletteRow {
                command_id: r.command.command_id.clone(),
                display_name: r.command.display_name.clone(),
                category: r.command.category.clone(),
                shortcut_text: r.shortcut_text,
                disabled_reason: r.command.disabled_reason.clone(),
                glyph: command_display_glyph(&r.command.command_id),
                enabled: r.enabled,
            })
            .collect();

        if !self.list.0.is_null() {
            // SAFETY: Populating owner-drawn `LISTBOX` items via `LB_RESETCONTENT` / `LB_ADDSTRING`.
            unsafe {
                let _ = SendMessageW(self.list, LB_RESETCONTENT, Some(WPARAM(0)), Some(LPARAM(0)));
                for row in &self.results {
                    let w = to_wide_null(&row.display_name);
                    let _ = SendMessageW(
                        self.list,
                        LB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(w.as_ptr() as isize)),
                    );
                }
                if !self.results.is_empty() {
                    let _ = SendMessageW(self.list, LB_SETCURSEL, Some(WPARAM(0)), Some(LPARAM(0)));
                }
            }
        }
        self.reposition();
    }

    fn execute_selected(&mut self) {
        if self.list.0.is_null() {
            return;
        }
        // SAFETY: Reading currently selected list index.
        let sel =
            unsafe { SendMessageW(self.list, LB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 };
        if sel < 0 || (sel as usize) >= self.results.len() {
            return;
        }
        let row = self.results[sel as usize].clone();
        if !row.enabled {
            self.inline_status = if row.disabled_reason.is_empty() {
                "Command is unavailable in the current view.".to_owned()
            } else {
                row.disabled_reason
            };
            // Makes room for the reason below the list.
            self.reposition();
            return;
        }
        self.inline_status.clear();
        let cmd_id = row.command_id;
        self.hide_internal();
        (self.on_execute)(&cmd_id);
    }

    fn hide_internal(&mut self) {
        self.visible = false;
        self.inline_status.clear();
        if !self.frame.0.is_null() {
            // SAFETY: Hiding palette popup frame.
            unsafe {
                let _ = ShowWindow(self.frame, SW_HIDE);
            }
        }
        if !self.owner.0.is_null() {
            // SAFETY: Restoring focus to owner window when palette hides.
            unsafe {
                if IsWindow(Some(self.owner)).as_bool() {
                    let _ = SetFocus(Some(self.owner));
                }
            }
        }
    }

    fn reposition(&mut self) {
        if self.frame.0.is_null() || self.owner.0.is_null() {
            return;
        }
        let mut client_rc = RECT::default();
        // SAFETY: Reading owner client rect for centered anchoring.
        unsafe {
            let _ = GetClientRect(self.owner, &raw mut client_rc);
        }
        let mut top_left = windows::Win32::Foundation::POINT {
            x: client_rc.left,
            y: client_rc.top,
        };
        // SAFETY: Converting owner client origin to screen coordinates.
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::ClientToScreen(self.owner, &raw mut top_left);
        }

        let owner_w = (client_rc.right - client_rc.left).max(self.scaled(580));
        let owner_h = (client_rc.bottom - client_rc.top).max(self.scaled(460));
        let frame_w = self.scaled(560).min(owner_w - self.scaled(24));
        let max_frame_h = self.scaled(420);
        let row_h = self.scaled(36);
        let visible_rows = self.results.len().min(8) as i32;
        let status_h = if self.inline_status.is_empty() {
            0
        } else {
            self.scaled(28)
        };
        let list_h = visible_rows * row_h;
        let top_pad = self.scaled(12);
        let input_h = self.scaled(36);
        let gap = self.scaled(10);
        let frame_h =
            (top_pad + input_h + gap + list_h + status_h + self.scaled(10)).min(max_frame_h);

        let x = top_left.x + (owner_w - frame_w) / 2;
        // Anchored to max envelope so typing never shifts the input box vertically.
        let y = top_left.y + ((owner_h - max_frame_h) / 4).max(self.scaled(16));

        self.input_box_rect = RECT {
            left: self.scaled(12),
            top: top_pad,
            right: frame_w - self.scaled(12),
            bottom: top_pad + input_h,
        };
        self.divider_y = self.input_box_rect.bottom + gap / 2;
        self.status_top_y = frame_h - status_h - self.scaled(6);

        // SAFETY: Repositioning palette frame and child `EDIT` / `LISTBOX` controls.
        unsafe {
            let _ = SetWindowPos(
                self.frame,
                None,
                x,
                y,
                frame_w,
                frame_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if !self.edit.0.is_null() {
                let _ = SetWindowPos(
                    self.edit,
                    None,
                    self.input_box_rect.left + self.scaled(34),
                    self.input_box_rect.top + self.scaled(7),
                    (self.input_box_rect.right - self.input_box_rect.left) - self.scaled(44),
                    input_h - self.scaled(12),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if !self.list.0.is_null() {
                let list_top = self.divider_y + gap / 2;
                let list_actual_h = (self.status_top_y - list_top).max(0);
                let _ = SetWindowPos(
                    self.list,
                    None,
                    self.scaled(8),
                    list_top,
                    frame_w - self.scaled(16),
                    list_actual_h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let _ = InvalidateRect(Some(self.frame), None, false);
        }
    }

    fn paint_frame(&self, dc: HDC) {
        let mut rc = RECT::default();
        // SAFETY: Querying client bounds of palette popup frame.
        unsafe {
            let _ = GetClientRect(self.frame, &raw mut rc);
        }
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        let hc = system_high_contrast();
        let theme = get_ui_theme(self.dark_theme);

        // Double-buffered GDI paint.
        // SAFETY: Creating memory DC & bitmap, painting Fluent 2 surface, and BitBlt to screen DC.
        unsafe {
            let mem_dc = CreateCompatibleDC(Some(dc));
            let mem_bmp = CreateCompatibleBitmap(dc, w, h);
            let old_bmp = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));

            let bg_col = if hc {
                COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
            } else {
                to_colorref(theme.surface)
            };
            if let Some(bg_b) = OwnedHbrush::from_raw(CreateSolidBrush(bg_col)) {
                FillRect(mem_dc, &rc, bg_b.as_raw());
            }

            let well_col = if hc {
                COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
            } else {
                to_colorref(theme.surface_elevated)
            };
            gdi_rounded_rect(mem_dc, self.input_box_rect, well_col, self.scaled(6));

            // 2-DIP bottom accent focus bar inside input well.
            let bar_rc = RECT {
                left: self.input_box_rect.left + self.scaled(4),
                top: self.input_box_rect.bottom - self.scaled(2),
                right: self.input_box_rect.right - self.scaled(4),
                bottom: self.input_box_rect.bottom,
            };
            if let Some(acc_b) = OwnedHbrush::from_raw(CreateSolidBrush(to_colorref(theme.accent)))
            {
                FillRect(mem_dc, &bar_rc, acc_b.as_raw());
            }

            // Search glyph inside input box.
            if let Some(gf) = self.glyph_font.as_ref() {
                let prev_f = SelectObject(mem_dc, HGDIOBJ(gf.as_raw().0));
                SetBkMode(mem_dc, TRANSPARENT);
                SetTextColor(mem_dc, to_colorref(theme.text_secondary));
                let mut glyph_w: Vec<u16> = "\u{E721}".encode_utf16().collect();
                let mut g_rc = RECT {
                    left: self.input_box_rect.left + self.scaled(8),
                    top: self.input_box_rect.top,
                    right: self.input_box_rect.left + self.scaled(30),
                    bottom: self.input_box_rect.bottom,
                };
                DrawTextW(
                    mem_dc,
                    &mut glyph_w,
                    &mut g_rc,
                    DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
                SelectObject(mem_dc, prev_f);
            }

            // Subtle divider below input.
            let div_rc = RECT {
                left: self.scaled(12),
                top: self.divider_y,
                right: w - self.scaled(12),
                bottom: self.divider_y + 1,
            };
            if let Some(db) = OwnedHbrush::from_raw(CreateSolidBrush(to_colorref(theme.border))) {
                FillRect(mem_dc, &div_rc, db.as_raw());
            }

            // Inline disabled reason footer when an unavailable item was activated.
            if !self.inline_status.is_empty()
                && let Some(bf) = self.badge_font.as_ref()
            {
                let prev_f = SelectObject(mem_dc, HGDIOBJ(bf.as_raw().0));
                SetBkMode(mem_dc, TRANSPARENT);
                SetTextColor(mem_dc, to_colorref(theme.warning));
                let mut st_w: Vec<u16> = self.inline_status.encode_utf16().collect();
                let mut st_rc = RECT {
                    left: self.scaled(16),
                    top: self.status_top_y,
                    right: w - self.scaled(16),
                    bottom: h - self.scaled(4),
                };
                DrawTextW(
                    mem_dc,
                    &mut st_w,
                    &mut st_rc,
                    DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                SelectObject(mem_dc, prev_f);
            }

            let _ = BitBlt(dc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
            SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
            let _ = DeleteDC(mem_dc);
        }
    }

    fn handle_draw_item(&self, item: &DRAWITEMSTRUCT) -> bool {
        if item.CtlType != ODT_LISTBOX || item.CtlID != K_LIST_ID as u32 {
            return false;
        }
        let idx = item.itemID as usize;
        if idx >= self.results.len() {
            return false;
        }
        let row = &self.results[idx];
        let hc = system_high_contrast();
        let theme = get_ui_theme(self.dark_theme);
        let selected = (item.itemState.0 & ODS_SELECTED.0) != 0;
        let dc = item.hDC;
        let rc = item.rcItem;

        // SAFETY: Drawing owner-drawn `LISTBOX` item row into `item.hDC`.
        unsafe {
            let bg = if hc {
                COLORREF(GetSysColor(if selected {
                    windows::Win32::Graphics::Gdi::COLOR_HIGHLIGHT
                } else {
                    windows::Win32::Graphics::Gdi::COLOR_WINDOW
                }))
            } else if selected {
                to_colorref(theme.selection_fill)
            } else {
                to_colorref(theme.surface)
            };
            if let Some(bg_b) = OwnedHbrush::from_raw(CreateSolidBrush(bg)) {
                FillRect(dc, &rc, bg_b.as_raw());
            }

            SetBkMode(dc, TRANSPARENT);
            let text_col = if hc {
                COLORREF(GetSysColor(if selected {
                    windows::Win32::Graphics::Gdi::COLOR_HIGHLIGHTTEXT
                } else {
                    windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT
                }))
            } else if !row.enabled {
                to_colorref(theme.text_tertiary)
            } else {
                to_colorref(theme.text)
            };
            SetTextColor(dc, text_col);

            if !row.glyph.is_empty()
                && let Some(gf) = self.glyph_font.as_ref()
            {
                let prev = SelectObject(dc, HGDIOBJ(gf.as_raw().0));
                let mut g_w: Vec<u16> = row.glyph.encode_utf16().collect();
                let mut g_rc = RECT {
                    left: rc.left + self.scaled(10),
                    top: rc.top,
                    right: rc.left + self.scaled(32),
                    bottom: rc.bottom,
                };
                DrawTextW(
                    dc,
                    &mut g_w,
                    &mut g_rc,
                    DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
                SelectObject(dc, prev);
            }

            if let Some(pf) = self.palette_font.as_ref() {
                let prev = SelectObject(dc, HGDIOBJ(pf.as_raw().0));
                let title = format!("{}  \u{2022}  {}", row.category, row.display_name);
                let mut t_w: Vec<u16> = title.encode_utf16().collect();
                let mut t_rc = RECT {
                    left: rc.left + self.scaled(36),
                    top: rc.top,
                    right: rc.right - self.scaled(120),
                    bottom: rc.bottom,
                };
                DrawTextW(
                    dc,
                    &mut t_w,
                    &mut t_rc,
                    DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                SelectObject(dc, prev);
            }

            if !row.shortcut_text.is_empty()
                && let Some(bf) = self.badge_font.as_ref()
            {
                let prev = SelectObject(dc, HGDIOBJ(bf.as_raw().0));
                SetTextColor(dc, to_colorref(theme.text_secondary));
                let mut s_w: Vec<u16> = row.shortcut_text.encode_utf16().collect();
                let mut s_rc = RECT {
                    left: rc.right - self.scaled(116),
                    top: rc.top,
                    right: rc.right - self.scaled(12),
                    bottom: rc.bottom,
                };
                DrawTextW(
                    dc,
                    &mut s_w,
                    &mut s_rc,
                    DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_NOPREFIX,
                );
                SelectObject(dc, prev);
            }
        }
        true
    }
}

unsafe extern "system" fn palette_frame_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `PaletteInner` is heap-pinned by `CommandPalette` while `frame` exists.
    unsafe {
        let mut inner_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PaletteInner;
        if msg == WM_NCCREATE && lparam.0 != 0 {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            inner_ptr = cs.lpCreateParams.cast::<PaletteInner>();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, inner_ptr as isize);
        }
        let Some(inner) = inner_ptr.as_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        match msg {
            WM_CREATE => {
                let ed_cls = to_wide_null("EDIT");
                let empty = to_wide_null("");
                inner.edit = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(ed_cls.as_ptr()),
                    PCWSTR(empty.as_ptr()),
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    0,
                    0,
                    10,
                    10,
                    Some(hwnd),
                    Some(HMENU(K_EDIT_ID as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();

                let lb_cls = to_wide_null("LISTBOX");
                inner.list = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(lb_cls.as_ptr()),
                    PCWSTR(empty.as_ptr()),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_VSCROLL
                        | WINDOW_STYLE((LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOTIFY) as u32),
                    0,
                    0,
                    10,
                    10,
                    Some(hwnd),
                    Some(HMENU(K_LIST_ID as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();

                if !inner.edit.0.is_null() {
                    inner.edit_subclass = SubclassGuard::attach(
                        inner.edit,
                        K_EDIT_SUBCLASS_ID,
                        hwnd,
                        edit_subclass_proc,
                    );
                }

                if !inner.list.0.is_null() {
                    inner.list_subclass = SubclassGuard::attach(
                        inner.list,
                        K_LIST_SUBCLASS_ID,
                        ListRedirectState {
                            edit_hwnd: inner.edit,
                            frame_hwnd: hwnd,
                        },
                        list_subclass_proc,
                    );
                }
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &raw mut ps);
                inner.paint_frame(dc);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_MEASUREITEM => {
                let mi = &mut *(lparam.0 as *mut MEASUREITEMSTRUCT);
                if mi.CtlID == K_LIST_ID as u32 {
                    mi.itemHeight = inner.scaled(36) as u32;
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_DRAWITEM => {
                let di = &*(lparam.0 as *const DRAWITEMSTRUCT);
                if inner.handle_draw_item(di) {
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CTLCOLOREDIT => {
                let dc = HDC(wparam.0 as *mut c_void);
                let theme = get_ui_theme(inner.dark_theme);
                let hc = system_high_contrast();
                SetTextColor(
                    dc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
                    } else {
                        to_colorref(theme.text)
                    },
                );
                SetBkColor(
                    dc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
                    } else {
                        to_colorref(theme.surface_elevated)
                    },
                );
                inner
                    .ctl_edit_brush
                    .as_ref()
                    .map_or(LRESULT(0), |b| LRESULT(b.as_raw().0 as isize))
            }
            WM_CTLCOLORLISTBOX => {
                let dc = HDC(wparam.0 as *mut c_void);
                let theme = get_ui_theme(inner.dark_theme);
                let hc = system_high_contrast();
                SetTextColor(
                    dc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
                    } else {
                        to_colorref(theme.text)
                    },
                );
                SetBkColor(
                    dc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
                    } else {
                        to_colorref(theme.surface)
                    },
                );
                inner
                    .ctl_list_brush
                    .as_ref()
                    .map_or(LRESULT(0), |b| LRESULT(b.as_raw().0 as isize))
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if id == K_EDIT_ID && code == EN_CHANGE {
                    inner.inline_status.clear();
                    inner.refresh_results();
                    if inner.results.is_empty() {
                        inner.inline_status = "No matching commands.".to_owned();
                        inner.reposition();
                    }
                    return LRESULT(0);
                }
                if id == K_LIST_ID && code == LBN_DBLCLK {
                    inner.execute_selected();
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_ESCAPE.0 {
                    inner.hide_internal();
                    return LRESULT(0);
                }
                if vk == VK_RETURN.0 {
                    inner.execute_selected();
                    return LRESULT(0);
                }
                if (vk == VK_UP.0 || vk == VK_DOWN.0) && !inner.list.0.is_null() {
                    let count =
                        SendMessageW(inner.list, LB_GETCOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0
                            as isize;
                    if count > 0 {
                        let cur = SendMessageW(
                            inner.list,
                            LB_GETCURSEL,
                            Some(WPARAM(0)),
                            Some(LPARAM(0)),
                        )
                        .0 as isize;
                        let next = if vk == VK_DOWN.0 {
                            (cur + 1).min(count - 1)
                        } else {
                            (cur - 1).max(0)
                        };
                        let _ = SendMessageW(
                            inner.list,
                            LB_SETCURSEL,
                            Some(WPARAM(next as usize)),
                            Some(LPARAM(0)),
                        );
                        // The edit box keeps the focus, so screen readers are told of the row.
                        NotifyWinEvent(
                            EVENT_OBJECT_FOCUS,
                            inner.list,
                            OBJID_CLIENT.0,
                            next as i32 + 1,
                        );
                    }
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xFFFF) == WA_INACTIVE_VAL && inner.visible {
                    inner.hide_internal();
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                inner.rebuild_fonts();
                inner.reposition();
                LRESULT(0)
            }
            WM_DESTROY => {
                inner.edit_subclass = None;
                inner.list_subclass = None;
                inner.visible = false;
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

impl CommandPaletteHost for CommandPalette {
    fn show(&mut self, context: BridgeCommandContext) {
        load_shortcuts_from_disk(&self.inner.registry, &mut self.inner.shortcuts);
        if self.inner.frame.0.is_null() && !self.inner.owner.0.is_null() {
            self.inner.create_frame();
        }
        if !self.inner.edit.0.is_null() && self.inner.edit_subclass.is_none() {
            self.inner.edit_subclass = SubclassGuard::attach(
                self.inner.edit,
                K_EDIT_SUBCLASS_ID,
                self.inner.frame,
                edit_subclass_proc,
            );
        }
        self.inner.context = to_core_context(&context);
        self.inner.inline_status.clear();
        if !self.inner.edit.0.is_null() {
            let empty = to_wide_null("");
            // SAFETY: Clearing query text and selecting all on show.
            unsafe {
                let _ = SetWindowTextW(self.inner.edit, PCWSTR(empty.as_ptr()));
                let _ = SendMessageW(
                    self.inner.edit,
                    K_EM_SETSEL,
                    Some(WPARAM(0)),
                    Some(LPARAM(-1)),
                );
            }
        }
        self.inner.refresh_results();
        self.inner.visible = true;
        if !self.inner.frame.0.is_null() {
            // SAFETY: Showing palette popup frame and acquiring edit focus.
            unsafe {
                let _ = ShowWindow(self.inner.frame, SW_SHOW);
            }
        }
        let _ = self.ensure_edit_focus();
    }

    fn hide(&mut self) {
        self.inner.hide_internal();
    }

    fn update_context(&mut self, context: BridgeCommandContext) {
        self.inner.context = to_core_context(&context);
        // Update enabled flags in place without resetting query text or list selection.
        for row in &mut self.inner.results {
            if let Some(cmd) = self.inner.registry.find(&row.command_id) {
                row.enabled = ff_ui_core::commands::command_enabled(cmd, &self.inner.context);
            }
        }
        if !self.inner.list.0.is_null() {
            // SAFETY: Repainting list items in place.
            unsafe {
                let _ = InvalidateRect(Some(self.inner.list), None, false);
            }
        }
    }

    fn is_visible(&self) -> bool {
        self.inner.visible
            && !self.inner.frame.0.is_null()
            // SAFETY: Querying Win32 visibility of owned `frame` HWND.
            && unsafe { IsWindowVisible(self.inner.frame).as_bool() }
    }

    fn ensure_edit_focus(&mut self) -> bool {
        if self.inner.edit.0.is_null() {
            return false;
        }
        // SAFETY: Requesting focus on the palette query `EDIT` control.
        unsafe {
            let _ = SetFocus(Some(self.inner.edit));
        }
        self.edit_has_focus()
    }

    fn edit_has_focus(&self) -> bool {
        // SAFETY: `GetFocus` returns the current thread's focused `HWND`.
        let focused = unsafe { GetFocus() };
        probe_palette_focus_ready(
            &Win32WindowProbe,
            WindowId(self.inner.edit.0 as usize),
            WindowId(focused.0 as usize),
        )
    }

    fn set_dark_theme(&mut self, dark: bool) {
        self.inner.dark_theme = dark;
        self.inner.reset_theme_brushes();
        self.inner.apply_window_chrome();
        if !self.inner.frame.0.is_null() {
            // SAFETY: Repainting palette popup after theme change.
            unsafe {
                let _ = InvalidateRect(Some(self.inner.frame), None, true);
            }
        }
    }

    fn on_dpi_changed(&mut self) {
        self.inner.rebuild_fonts();
        self.inner.reposition();
    }

    fn reposition(&mut self) {
        self.inner.reposition();
    }
}
