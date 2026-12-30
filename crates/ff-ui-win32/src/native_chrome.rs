//! DWM Mica Alt backdrop, dark titlebar, rounded corners, high-contrast detection,
//! native control theme palettes, and custom non-client frame helpers (`NativeChrome*`, `UITheme.h`).

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::OnceLock;

use ff_ui_core::ui_theme::{ColorF, get_ui_theme};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    COLOR_3DFACE, COLOR_3DSHADOW, COLOR_BTNTEXT, COLOR_HIGHLIGHT, COLOR_WINDOW, COLOR_WINDOWTEXT,
    GetSysColor, ScreenToClient,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTMAXBUTTON, HTRIGHT, HTTOP,
    HTTOPLEFT, HTTOPRIGHT, IsWindow, IsZoomed, NCCALCSIZE_PARAMS, PostMessageW, SC_MAXIMIZE,
    SC_RESTORE, SM_CXPADDEDBORDER, SM_CYFRAME, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSEMOVE,
    WM_SYSCOMMAND,
};
use windows_core::{BOOL, HRESULT, PCSTR, PCWSTR};

pub use crate::ui_style::system_high_contrast;
use crate::util::to_wide_null;

const DWMWA_USE_IMMERSIVE_DARK_MODE_LEGACY: u32 = 19;
const DWMWA_SYSTEMBACKDROP_TYPE_ATTR: u32 = 38;
const DWMWA_LEGACY_MICA_ATTR: u32 = 1029;
const DWMSBT_NONE_VAL: u32 = 1;
const DWMSBT_MAINWINDOW_VAL: u32 = 2;
const DWMSBT_TABBEDWINDOW_VAL: u32 = 4;

fn uxtheme_module() -> Option<HMODULE> {
    static UXTHEME: OnceLock<isize> = OnceLock::new();
    let raw = *UXTHEME.get_or_init(|| {
        let name = to_wide_null("uxtheme.dll");
        // SAFETY: Loads `uxtheme.dll` strictly from `System32` (DLL search-order hardening).
        let h = unsafe { GetModuleHandleW(PCWSTR(name.as_ptr())) }
            .ok()
            .filter(|m| !m.is_invalid())
            .or_else(|| unsafe {
                LoadLibraryExW(PCWSTR(name.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()
            });
        h.map_or(0, |m| m.0 as isize)
    });
    if raw == 0 {
        None
    } else {
        Some(HMODULE(raw as *mut c_void))
    }
}

/// Enables Windows 10 1903+ / Windows 11 dark-mode native popup menus via System32 `uxtheme.dll`.
pub fn enable_native_dark_popup_menus(dark: bool) {
    let Some(uxtheme) = uxtheme_module() else {
        return;
    };
    type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
    type FlushMenuThemesFn = unsafe extern "system" fn();

    // SAFETY: Resolving ordinal 135 (`SetPreferredAppMode`) and 136 (`FlushMenuThemes`) from System32 `uxtheme.dll`.
    unsafe {
        if let Some(proc) = GetProcAddress(uxtheme, PCSTR(135usize as *const u8)) {
            let set_preferred: SetPreferredAppModeFn = std::mem::transmute(proc);
            let _ = set_preferred(if dark { 2 } else { 0 });
        }
        if let Some(proc) = GetProcAddress(uxtheme, PCSTR(136usize as *const u8)) {
            let flush_menus: FlushMenuThemesFn = std::mem::transmute(proc);
            flush_menus();
        }
    }
}

/// Applies dark/light immersive titlebar attribute and Windows 11 rounded corners to `hwnd`.
pub fn apply_immersive_dark_title_bar(hwnd: HWND, dark: bool) {
    if hwnd.0.is_null() {
        return;
    }
    // SAFETY: Validating `hwnd` before DWM calls.
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    let dark_val = BOOL::from(dark);
    // SAFETY: `dark_val` is a stack `BOOL` of size 4 bytes matching `DWMWA_USE_IMMERSIVE_DARK_MODE`.
    unsafe {
        if DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark_val).cast(),
            std::mem::size_of::<BOOL>() as u32,
        )
        .is_err()
        {
            let _ = DwmSetWindowAttribute(
                hwnd,
                windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(
                    DWMWA_USE_IMMERSIVE_DARK_MODE_LEGACY as i32,
                ),
                (&raw const dark_val).cast(),
                std::mem::size_of::<BOOL>() as u32,
            );
        }
        let corner_pref = DWMWCP_ROUND.0 as u32;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner_pref).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// Configures Windows 11 Mica Alt (`DWMSBT_TABBEDWINDOW`) backdrop on `hwnd`.
///
/// Returns `true` when Mica Alt / Mica + full-client frame extension succeeded
/// (caller clears transparent over `BLACK_BRUSH`), or `false` when unavailable
/// or High Contrast is active (caller paints opaque `mica_fallback`).
#[must_use]
pub fn apply_mica_alt_backdrop(hwnd: HWND, dark: bool) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: Validating `hwnd` before DWM backdrop configuration.
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }

    apply_immersive_dark_title_bar(hwnd, dark);

    let backdrop_attr =
        windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(DWMWA_SYSTEMBACKDROP_TYPE_ATTR as i32);
    if system_high_contrast() {
        let none_val = DWMSBT_NONE_VAL;
        // SAFETY: Setting `DWMSBT_NONE` (`1`) when High Contrast is enabled.
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                backdrop_attr,
                (&raw const none_val).cast(),
                std::mem::size_of::<u32>() as u32,
            );
        }
        return false;
    }

    let mut backdrop_applied = false;
    let mica_alt = DWMSBT_TABBEDWINDOW_VAL;
    // SAFETY: Probing `DWMSBT_TABBEDWINDOW` -> `DWMSBT_MAINWINDOW` -> legacy `1029`.
    unsafe {
        if DwmSetWindowAttribute(
            hwnd,
            backdrop_attr,
            (&raw const mica_alt).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
        {
            backdrop_applied = true;
        } else {
            let mica_main = DWMSBT_MAINWINDOW_VAL;
            if DwmSetWindowAttribute(
                hwnd,
                backdrop_attr,
                (&raw const mica_main).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
            {
                backdrop_applied = true;
            } else {
                let legacy_attr = windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(
                    DWMWA_LEGACY_MICA_ATTR as i32,
                );
                let legacy_on = BOOL::from(true);
                if DwmSetWindowAttribute(
                    hwnd,
                    legacy_attr,
                    (&raw const legacy_on).cast(),
                    std::mem::size_of::<BOOL>() as u32,
                )
                .is_ok()
                {
                    backdrop_applied = true;
                }
            }
        }
    }

    if !backdrop_applied {
        return false;
    }

    // Suppress classic/DWM non-client caption text, icon, and system-menu chrome so only
    // our Direct2D Fluent 2 custom titlebar and caption buttons render cleanly.
    if let Some(uxtheme) = uxtheme_module() {
        #[repr(C)]
        struct WtaOptions {
            flags: u32,
            mask: u32,
        }
        const WTA_NONCLIENT: u32 = 1;
        const WTNCA_NODRAWCAPTION: u32 = 0x0000_0001;
        const WTNCA_NODRAWICON: u32 = 0x0000_0002;
        const WTNCA_NOSYSMENU: u32 = 0x0000_0004;
        const WTNCA_NOMIRRORHELP: u32 = 0x0000_0008;
        const ALL_MASK: u32 =
            WTNCA_NODRAWCAPTION | WTNCA_NODRAWICON | WTNCA_NOSYSMENU | WTNCA_NOMIRRORHELP;
        type SetWindowThemeAttributeFn =
            unsafe extern "system" fn(HWND, u32, *const c_void, u32) -> HRESULT;
        let proc_name = c"SetWindowThemeAttribute";
        // SAFETY: Resolving `SetWindowThemeAttribute` from System32 `uxtheme.dll`.
        if let Some(proc) = unsafe { GetProcAddress(uxtheme, PCSTR(proc_name.as_ptr().cast())) } {
            // SAFETY: Signature matches `uxtheme!SetWindowThemeAttribute`.
            let set_attr: SetWindowThemeAttributeFn = unsafe { std::mem::transmute(proc) };
            let opts = WtaOptions {
                flags: ALL_MASK,
                mask: ALL_MASK,
            };
            // SAFETY: `opts` is valid stack storage with exact `size_of::<WtaOptions>()`.
            unsafe {
                let _ = set_attr(
                    hwnd,
                    WTA_NONCLIENT,
                    (&raw const opts).cast(),
                    std::mem::size_of::<WtaOptions>() as u32,
                );
            }
        }
    }

    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    // SAFETY: Extending the DWM glass/Mica sheet across the entire client area.
    unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins).is_ok() }
}

/// Visual style kind for [`apply_native_explorer_theme`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeExplorerTheme {
    Explorer,
    Combo,
}

/// Applies `"DarkMode_Explorer"` / `"Explorer"` / `"DarkMode_CFD"` / `"CFD"` visual style
/// to a native child control HWND, resetting to system theme in High Contrast.
pub fn apply_native_explorer_theme(hwnd: HWND, dark: bool, kind: NativeExplorerTheme) {
    if hwnd.0.is_null() {
        return;
    }
    // SAFETY: Checking `IsWindow` before invoking `SetWindowTheme`.
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    let Some(uxtheme) = uxtheme_module() else {
        return;
    };
    type SetWindowThemeFn = unsafe extern "system" fn(HWND, PCWSTR, PCWSTR) -> HRESULT;
    let proc_name = c"SetWindowTheme";
    // SAFETY: Resolving `SetWindowTheme` from System32 `uxtheme.dll`.
    let Some(proc) = (unsafe { GetProcAddress(uxtheme, PCSTR(proc_name.as_ptr().cast())) }) else {
        return;
    };
    // SAFETY: `SetWindowTheme` has the exact `(HWND, PCWSTR, PCWSTR) -> HRESULT` signature.
    let set_window_theme: SetWindowThemeFn = unsafe { std::mem::transmute(proc) };

    if system_high_contrast() {
        crate::ui_style::attach_dark_themed_checkbox(hwnd, false);
        let empty = to_wide_null("");
        // SAFETY: Resetting theme name in High Contrast mode.
        unsafe {
            let _ = set_window_theme(hwnd, PCWSTR(empty.as_ptr()), PCWSTR::null());
        }
        return;
    }
    let theme_name = match kind {
        NativeExplorerTheme::Combo => {
            if dark {
                "DarkMode_CFD"
            } else {
                "CFD"
            }
        }
        NativeExplorerTheme::Explorer => {
            if dark {
                "DarkMode_Explorer"
            } else {
                "Explorer"
            }
        }
    };
    let wide = to_wide_null(theme_name);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    unsafe {
        let _ = set_window_theme(hwnd, PCWSTR(wide.as_ptr()), PCWSTR::null());
    }
    crate::ui_style::attach_dark_themed_checkbox(hwnd, dark);
}

/// Disables visual styles on a control HWND so custom/owner-draw painting applies.
/// Uses a thread-local re-entry guard against `WM_THEMECHANGED` recursion.
pub fn disable_native_window_theme(hwnd: HWND) {
    thread_local! {
        static THEME_DEPTH: Cell<u32> = const { Cell::new(0) };
    }
    if hwnd.0.is_null() {
        return;
    }
    // SAFETY: Validating `hwnd`.
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    let Some(uxtheme) = uxtheme_module() else {
        return;
    };
    type SetWindowThemeFn = unsafe extern "system" fn(HWND, PCWSTR, PCWSTR) -> HRESULT;
    let proc_name = c"SetWindowTheme";
    // SAFETY: Resolving `SetWindowTheme` from System32 `uxtheme.dll`.
    let Some(proc) = (unsafe { GetProcAddress(uxtheme, PCSTR(proc_name.as_ptr().cast())) }) else {
        return;
    };
    // SAFETY: Signature matches `uxtheme!SetWindowTheme`.
    let set_window_theme: SetWindowThemeFn = unsafe { std::mem::transmute(proc) };

    THEME_DEPTH.with(|depth| {
        if depth.get() > 0 {
            return;
        }
        depth.set(depth.get() + 1);
        let empty = to_wide_null("");
        // SAFETY: Passing `("", "")` disables visual styles on `hwnd`.
        unsafe {
            let _ = set_window_theme(hwnd, PCWSTR(empty.as_ptr()), PCWSTR(empty.as_ptr()));
        }
        depth.set(depth.get().saturating_sub(1));
    });
}

/// Tokenized palette for owner-painted `SysHeader32` (`NativeChromePaint.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeHeaderPalette {
    pub background: u32,
    pub text: u32,
    pub divider: u32,
    pub sort_glyph: u32,
    pub use_system_header: bool,
}

#[must_use]
pub fn resolve_native_header_palette(dark: bool, high_contrast: bool) -> NativeHeaderPalette {
    if high_contrast {
        // SAFETY: `GetSysColor` returns Win32 `COLORREF`s safely.
        let (bg, text, divider) = unsafe {
            (
                GetSysColor(COLOR_3DFACE),
                GetSysColor(COLOR_BTNTEXT),
                GetSysColor(COLOR_3DSHADOW),
            )
        };
        return NativeHeaderPalette {
            background: bg,
            text,
            divider,
            sort_glyph: text,
            use_system_header: true,
        };
    }
    let theme = get_ui_theme(dark);
    NativeHeaderPalette {
        background: theme.surface_subtle.to_colorref(),
        text: theme.text_secondary.to_colorref(),
        divider: theme.border.to_colorref(),
        sort_glyph: theme.text_tertiary.to_colorref(),
        use_system_header: false,
    }
}

/// Tokenized palette for owner-painted `TabCtrl` (`NativeChromePaint.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeTabPalette {
    pub strip_background: u32,
    pub selected_fill: u32,
    pub selected_text: u32,
    pub unselected_text: u32,
    pub accent_bar: u32,
    pub focus_stroke: u32,
    pub use_system_tab: bool,
}

#[must_use]
pub fn resolve_native_tab_palette(dark: bool, high_contrast: bool) -> NativeTabPalette {
    if high_contrast {
        // SAFETY: `GetSysColor` returns Win32 `COLORREF`s safely.
        let (strip_bg, sel_fill, sel_text, unsel_text, accent, focus) = unsafe {
            (
                GetSysColor(COLOR_3DFACE),
                GetSysColor(COLOR_WINDOW),
                GetSysColor(COLOR_WINDOWTEXT),
                GetSysColor(COLOR_BTNTEXT),
                GetSysColor(COLOR_HIGHLIGHT),
                GetSysColor(COLOR_WINDOWTEXT),
            )
        };
        return NativeTabPalette {
            strip_background: strip_bg,
            selected_fill: sel_fill,
            selected_text: sel_text,
            unselected_text: unsel_text,
            accent_bar: accent,
            focus_stroke: focus,
            use_system_tab: true,
        };
    }
    let theme = get_ui_theme(dark);
    NativeTabPalette {
        strip_background: theme.background.to_colorref(),
        selected_fill: theme.surface_elevated.to_colorref(),
        selected_text: theme.text.to_colorref(),
        unselected_text: theme.text_secondary.to_colorref(),
        accent_bar: theme.accent.to_colorref(),
        focus_stroke: theme.focus_stroke.to_colorref(),
        use_system_tab: false,
    }
}

/// Helper converting `ColorF` to GDI `COLORREF`.
#[must_use]
pub fn colorf_to_colorref(c: ColorF) -> u32 {
    c.to_colorref()
}

/// Handles `WM_NCCALCSIZE` for a custom non-client frame while preserving native
/// resize shadows and compensating for maximized frame + auto-hide taskbar.
///
/// Returns `Some(LRESULT)` when the caller should return directly from `WndProc`.
pub fn handle_wm_nccalcsize(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    if wparam.0 == 0 || lparam.0 == 0 {
        return None;
    }
    let params_ptr = lparam.0 as *mut NCCALCSIZE_PARAMS;
    // SAFETY: When `wparam != 0` in `WM_NCCALCSIZE`, `lparam` points to `NCCALCSIZE_PARAMS`.
    unsafe {
        let orig_top = (*params_ptr).rgrc[0].top;
        let def_res = DefWindowProcW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::WM_NCCALCSIZE,
            wparam,
            lparam,
        );
        if def_res.0 != 0 {
            return Some(def_res);
        }
        (*params_ptr).rgrc[0].top = orig_top;
        if IsZoomed(hwnd).as_bool() {
            // The frame is as thick as the monitor of the window makes it.
            let dpi = GetDpiForWindow(hwnd);
            let frame_y = GetSystemMetricsForDpi(SM_CYFRAME, dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
            (*params_ptr).rgrc[0].top += frame_y;
            let mut abd = APPBARDATA {
                cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                ..Default::default()
            };
            if (SHAppBarMessage(ABM_GETSTATE, &mut abd) & (ABS_AUTOHIDE as usize)) != 0 {
                (*params_ptr).rgrc[0].bottom -= 2;
            }
        }
        Some(LRESULT(0))
    }
}

/// Extracts signed 16-bit X and Y coordinates packed into `LPARAM` (`GET_X_LPARAM` / `GET_Y_LPARAM`).
#[must_use]
pub const fn unpack_lparam_point(lparam: LPARAM) -> (i32, i32) {
    let raw = lparam.0 as usize;
    let x = ((raw & 0xFFFF) as u16) as i16 as i32;
    let y = (((raw >> 16) & 0xFFFF) as u16) as i16 as i32;
    (x, y)
}

/// Handles `WM_NCHITTEST` for a custom non-client frame:
/// 1. Delegates to `DefWindowProcW` for left/right/bottom resize borders.
/// 2. Converts screen coordinates to client DIPs and applies the top 6-DIP resize border when unmaximized.
/// 3. Invokes `chrome_hit_test(x_dip, y_dip, is_maximized)` which returns `HTMAXBUTTON`, `HTCAPTION`, or `HTCLIENT`.
pub fn handle_wm_nchittest<F>(
    hwnd: HWND,
    lparam: LPARAM,
    dpi_scale: f32,
    dip_width: f32,
    chrome_hit_test: F,
) -> LRESULT
where
    F: FnOnce(f32, f32, bool) -> u32,
{
    // SAFETY: Calling `DefWindowProcW` for standard side/bottom resize borders.
    let def_hit = unsafe {
        DefWindowProcW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::WM_NCHITTEST,
            WPARAM(0),
            lparam,
        )
    };
    let code = def_hit.0 as u32;
    if code == HTLEFT
        || code == HTRIGHT
        || code == HTBOTTOM
        || code == HTBOTTOMLEFT
        || code == HTBOTTOMRIGHT
    {
        return def_hit;
    }

    let (sx, sy) = unpack_lparam_point(lparam);
    let mut pt = POINT { x: sx, y: sy };
    // SAFETY: `pt` is valid stack storage and `hwnd` is the window receiving `WM_NCHITTEST`.
    let is_max = unsafe {
        let _ = ScreenToClient(hwnd, &mut pt);
        IsZoomed(hwnd).as_bool()
    };

    let scale = if dpi_scale > 0.0 { dpi_scale } else { 1.0 };
    let x_dip = pt.x as f32 / scale;
    let y_dip = pt.y as f32 / scale;

    if !is_max && (0.0..6.0).contains(&y_dip) {
        if x_dip < 12.0 {
            return LRESULT(HTTOPLEFT as isize);
        }
        if x_dip > dip_width - 12.0 {
            return LRESULT(HTTOPRIGHT as isize);
        }
        return LRESULT(HTTOP as isize);
    }

    LRESULT(chrome_hit_test(x_dip, y_dip, is_max) as isize)
}

/// Non-client maximize button interaction state for Windows 11 Snap Layouts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NcMaximizeButtonState {
    pub hovered: bool,
    pub pressed: bool,
    pub nc_tracking: bool,
}

/// Outcome returned by non-client mouse handlers.
#[derive(Debug, Clone, Copy)]
pub struct NcMouseOutcome {
    pub lresult: LRESULT,
    pub needs_repaint: bool,
}

/// Handles `WM_NCMOUSEMOVE` for `HTMAXBUTTON`: tracks non-client hover/leave and
/// **forwards to `DefWindowProcW`** so the Windows 11 Snap Layouts flyout appears.
pub fn handle_wm_ncmousemove(
    hwnd: HWND,
    wparam: WPARAM,
    lparam: LPARAM,
    state: &mut NcMaximizeButtonState,
) -> NcMouseOutcome {
    let mut repaint = false;
    if wparam.0 as u32 == HTMAXBUTTON {
        if !state.nc_tracking {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_NONCLIENT | TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: `tme` is properly initialized with `cbSize` and `hwnd`.
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            state.nc_tracking = true;
        }
        if !state.hovered {
            state.hovered = true;
            repaint = true;
        }
    } else if state.hovered {
        state.hovered = false;
        repaint = true;
    }

    // SAFETY: Forwarding `WM_NCMOUSEMOVE` to `DefWindowProcW` is required for Win11 Snap Layouts on `HTMAXBUTTON`.
    let lresult = unsafe { DefWindowProcW(hwnd, WM_NCMOUSEMOVE, wparam, lparam) };
    NcMouseOutcome {
        lresult,
        needs_repaint: repaint,
    }
}

/// Handles `WM_NCMOUSELEAVE` for custom non-client maximize button state.
pub fn handle_wm_ncmouseleave(state: &mut NcMaximizeButtonState) -> NcMouseOutcome {
    state.nc_tracking = false;
    let repaint = state.hovered || state.pressed;
    state.hovered = false;
    state.pressed = false;
    NcMouseOutcome {
        lresult: LRESULT(0),
        needs_repaint: repaint,
    }
}

/// Handles `WM_NCLBUTTONDOWN`, suppressing `DefWindowProcW` classic button paint on `HTMAXBUTTON`.
pub fn handle_wm_nclbuttondown(
    hwnd: HWND,
    wparam: WPARAM,
    lparam: LPARAM,
    state: &mut NcMaximizeButtonState,
) -> NcMouseOutcome {
    if wparam.0 as u32 == HTMAXBUTTON {
        state.pressed = true;
        return NcMouseOutcome {
            lresult: LRESULT(0),
            needs_repaint: true,
        };
    }
    // SAFETY: Non-maximize non-client clicks delegate to `DefWindowProcW`.
    let lresult = unsafe { DefWindowProcW(hwnd, WM_NCLBUTTONDOWN, wparam, lparam) };
    NcMouseOutcome {
        lresult,
        needs_repaint: false,
    }
}

/// Handles `WM_NCLBUTTONUP`, posting `WM_SYSCOMMAND` (`SC_RESTORE` / `SC_MAXIMIZE`)
/// when releasing a pressed `HTMAXBUTTON`.
pub fn handle_wm_nclbuttonup(
    hwnd: HWND,
    wparam: WPARAM,
    lparam: LPARAM,
    state: &mut NcMaximizeButtonState,
) -> NcMouseOutcome {
    if wparam.0 as u32 == HTMAXBUTTON {
        let was_pressed = state.pressed;
        state.pressed = false;
        if was_pressed {
            // SAFETY: Checking `IsZoomed` and posting `WM_SYSCOMMAND` to `hwnd`.
            unsafe {
                let cmd = if IsZoomed(hwnd).as_bool() {
                    SC_RESTORE
                } else {
                    SC_MAXIMIZE
                };
                let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(cmd as usize), LPARAM(0));
            }
        }
        return NcMouseOutcome {
            lresult: LRESULT(0),
            needs_repaint: true,
        };
    }
    // SAFETY: Non-maximize non-client releases delegate to `DefWindowProcW`.
    let lresult = unsafe { DefWindowProcW(hwnd, WM_NCLBUTTONUP, wparam, lparam) };
    NcMouseOutcome {
        lresult,
        needs_repaint: false,
    }
}

/// Helper re-exporting standard non-client hit-test constants used by chrome.
pub mod hit_test {
    pub use windows::Win32::UI::WindowsAndMessaging::{
        HTCAPTION, HTCLIENT, HTMAXBUTTON, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    };
}

/// Sanity helper ensuring a `RECT` has non-negative dimensions.
#[must_use]
pub const fn rect_width(rect: &RECT) -> i32 {
    if rect.right > rect.left {
        rect.right - rect.left
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_and_lparam_unpacking() {
        let dark_hdr = resolve_native_header_palette(true, false);
        let light_hdr = resolve_native_header_palette(false, false);
        let hc_hdr = resolve_native_header_palette(true, true);
        assert!(!dark_hdr.use_system_header);
        assert!(!light_hdr.use_system_header);
        assert!(hc_hdr.use_system_header);
        assert_ne!(dark_hdr.background, light_hdr.background);

        let hc_tab = resolve_native_tab_palette(false, true);
        assert!(hc_tab.use_system_tab);

        let packed = (((-42i16 as u16) as usize) << 16) | ((123i16 as u16) as usize);
        assert_eq!(unpack_lparam_point(LPARAM(packed as isize)), (123, -42));
    }
}
