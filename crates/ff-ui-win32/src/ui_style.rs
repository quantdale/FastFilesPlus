//! Win32/Direct2D/DirectWrite styling, color conversion, brush cache, and text helpers (`UiStyle.*`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, Ordering};

use ff_ui_core::ui_theme::{ColorF, RectF, get_ui_theme, ui_lerp_color};
use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_ROUNDED_RECT,
    ID2D1Brush, ID2D1DeviceContext, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, CreateSolidBrush,
    DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
    EndPaint, FillRect, GetStockObject, GetSysColor, HDC, HGDIOBJ, InvalidateRect, LineTo,
    MoveToEx, NULL_BRUSH, NULL_PEN, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SYS_COLOR_INDEX,
    SelectObject, SetBkMode, SetPixel, SetTextColor, TRANSPARENT, UpdateWindow,
};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, IsWindowEnabled};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_GETSTATE, BM_SETCHECK, BM_SETSTATE, BS_3STATE, BS_AUTO3STATE, BS_AUTOCHECKBOX,
    BS_CHECKBOX, BS_TYPEMASK, CallWindowProcW, DefWindowProcW, GWL_STYLE, GWLP_WNDPROC,
    GetClassNameW, GetClientRect, GetPropW, GetWindowLongPtrW, GetWindowTextLengthW,
    GetWindowTextW, IsWindow, RemovePropW, SPI_GETHIGHCONTRAST, SendMessageW, SetPropW,
    SetWindowLongPtrW, SystemParametersInfoW, WM_ENABLE, WM_ERASEBKGND, WM_GETFONT, WM_KEYDOWN,
    WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_NCDESTROY, WM_PAINT, WM_PRINTCLIENT,
    WM_SETFOCUS, WM_SETTEXT, WNDPROC,
};
use windows_core::{HSTRING, Interface, PCWSTR, Result};

use crate::util::to_wide_null;

/// Converts `ff_ui_core::ui_theme::ColorF` to Direct2D `D2D1_COLOR_F`.
#[must_use]
pub const fn to_d2d_color(color: ColorF) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: color.r,
        g: color.g,
        b: color.b,
        a: color.a,
    }
}

/// Converts Direct2D `D2D1_COLOR_F` to `ff_ui_core::ui_theme::ColorF`.
#[must_use]
pub const fn from_d2d_color(color: D2D1_COLOR_F) -> ColorF {
    ColorF::new(color.r, color.g, color.b, color.a)
}

/// Converts `ff_ui_core::ui_theme::RectF` to Direct2D `D2D_RECT_F`.
#[must_use]
pub const fn to_d2d_rect(rect: RectF) -> D2D_RECT_F {
    D2D_RECT_F {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

/// Converts Direct2D `D2D_RECT_F` to `ff_ui_core::ui_theme::RectF`.
#[must_use]
pub const fn from_d2d_rect(rect: D2D_RECT_F) -> RectF {
    RectF::new(rect.left, rect.top, rect.right, rect.bottom)
}

/// Converts `ColorF` to Win32 `COLORREF` (`0x00BBGGRR`).
#[must_use]
pub fn to_colorref(color: ColorF) -> COLORREF {
    COLORREF(color.to_colorref())
}

/// Converts Win32 `COLORREF` (`0x00BBGGRR`) to opaque `D2D1_COLOR_F`.
#[must_use]
pub const fn colorref_to_d2d(color: COLORREF) -> D2D1_COLOR_F {
    to_d2d_color(ColorF::from_colorref(color.0))
}

static HIGH_CONTRAST_CACHE: AtomicU8 = AtomicU8::new(0);

/// Invalidates the cached [`system_high_contrast`] value (call on `WM_SETTINGCHANGE`,
/// `WM_THEMECHANGED`, and `WM_SYSCOLORCHANGE`).
pub fn invalidate_system_high_contrast_cache() {
    HIGH_CONTRAST_CACHE.store(0, Ordering::Release);
}

/// Returns `true` when Windows High Contrast mode is currently active (cached across frames).
#[must_use]
pub fn system_high_contrast() -> bool {
    let cached = HIGH_CONTRAST_CACHE.load(Ordering::Acquire);
    if cached != 0 {
        return cached == 2;
    }
    let mut hc = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: `hc` is initialized with `cbSize` matching `HIGHCONTRASTW`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            Some((&raw mut hc).cast::<c_void>()),
            Default::default(),
        )
        .is_ok()
    };
    let active = ok && (hc.dwFlags & HCF_HIGHCONTRASTON).0 != 0;
    HIGH_CONTRAST_CACHE.store(if active { 2 } else { 1 }, Ordering::Release);
    active
}

/// Queries a Win32 system color and converts it to opaque `D2D1_COLOR_F`.
#[must_use]
pub fn sys_color_d2d(index: SYS_COLOR_INDEX) -> D2D1_COLOR_F {
    // SAFETY: `GetSysColor` is safe for any `SYS_COLOR_INDEX`.
    let raw = unsafe { GetSysColor(index) };
    colorref_to_d2d(COLORREF(raw))
}

/// Linearly interpolates between two `D2D1_COLOR_F` values (`t` clamped to `[0, 1]`).
#[must_use]
pub fn lerp_color(a: D2D1_COLOR_F, b: D2D1_COLOR_F, t: f32) -> D2D1_COLOR_F {
    to_d2d_color(ui_lerp_color(from_d2d_color(a), from_d2d_color(b), t))
}

/// Small fixed-slot brush cache avoiding per-frame D2D solid brush churn.
#[derive(Default)]
pub struct UiBrushCache {
    pub fill: Option<ID2D1SolidColorBrush>,
    pub stroke: Option<ID2D1SolidColorBrush>,
    pub text: Option<ID2D1SolidColorBrush>,
}

impl UiBrushCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.fill = None;
        self.stroke = None;
        self.text = None;
    }

    pub fn ensure_fill(
        &mut self,
        ctx: &ID2D1DeviceContext,
        color: D2D1_COLOR_F,
    ) -> Result<&ID2D1SolidColorBrush> {
        ensure_solid_brush(ctx, color, &mut self.fill)?;
        Ok(self.fill.as_ref().expect("brush just ensured"))
    }

    pub fn ensure_stroke(
        &mut self,
        ctx: &ID2D1DeviceContext,
        color: D2D1_COLOR_F,
    ) -> Result<&ID2D1SolidColorBrush> {
        ensure_solid_brush(ctx, color, &mut self.stroke)?;
        Ok(self.stroke.as_ref().expect("brush just ensured"))
    }

    pub fn ensure_text(
        &mut self,
        ctx: &ID2D1DeviceContext,
        color: D2D1_COLOR_F,
    ) -> Result<&ID2D1SolidColorBrush> {
        ensure_solid_brush(ctx, color, &mut self.text)?;
        Ok(self.text.as_ref().expect("brush just ensured"))
    }
}

/// Lazily creates or updates a cached `ID2D1SolidColorBrush` in `slot`.
pub fn ensure_solid_brush(
    ctx: &ID2D1DeviceContext,
    color: D2D1_COLOR_F,
    slot: &mut Option<ID2D1SolidColorBrush>,
) -> Result<()> {
    if let Some(existing) = slot.as_ref() {
        // SAFETY: `existing` is a valid device-bound `ID2D1SolidColorBrush`.
        let cur = unsafe { existing.GetColor() };
        if cur.r == color.r && cur.g == color.g && cur.b == color.b && cur.a == color.a {
            return Ok(());
        }
        // SAFETY: `SetColor` updates the existing brush in place without COM allocation.
        unsafe {
            existing.SetColor(&color);
        }
        return Ok(());
    }
    // SAFETY: `ctx` is a valid `ID2D1DeviceContext` and `color` is a valid `D2D1_COLOR_F`.
    let brush = unsafe { ctx.CreateSolidColorBrush(&color, None)? };
    *slot = Some(brush);
    Ok(())
}

fn clamp_rounded_rect(rect: D2D_RECT_F, radius: f32) -> D2D1_ROUNDED_RECT {
    let min_side = (rect.right - rect.left).min(rect.bottom - rect.top);
    let max_radius = (min_side * 0.5).max(0.0);
    let r = radius.clamp(0.0, max_radius);
    D2D1_ROUNDED_RECT {
        rect,
        radiusX: r,
        radiusY: r,
    }
}

/// Fills a rounded rectangle, clamping `radius` to half the smaller side.
pub fn fill_rounded_rect(
    ctx: &ID2D1DeviceContext,
    rect: D2D_RECT_F,
    brush: &ID2D1Brush,
    radius: f32,
) {
    let rounded = clamp_rounded_rect(rect, radius);
    // SAFETY: `ctx` and `brush` are valid Direct2D objects on the render thread.
    unsafe {
        ctx.FillRoundedRectangle(&rounded, brush);
    }
}

/// Outlines a rounded rectangle, clamping `radius` to half the smaller side.
pub fn draw_rounded_rect(
    ctx: &ID2D1DeviceContext,
    rect: D2D_RECT_F,
    brush: &ID2D1Brush,
    radius: f32,
    stroke_width: f32,
) {
    let rounded = clamp_rounded_rect(rect, radius);
    // SAFETY: `ctx` and `brush` are valid Direct2D objects on the render thread.
    unsafe {
        ctx.DrawRoundedRectangle(&rounded, brush, stroke_width, None);
    }
}

/// Fills a rounded rectangle using `overlay_color` via a cached solid brush.
pub fn fill_hover_overlay(
    ctx: &ID2D1DeviceContext,
    rect: D2D_RECT_F,
    radius: f32,
    overlay_color: D2D1_COLOR_F,
    slot: &mut Option<ID2D1SolidColorBrush>,
) {
    if ensure_solid_brush(ctx, overlay_color, slot).is_ok()
        && let Some(solid) = slot.as_ref()
        && let Ok(brush) = solid.cast::<ID2D1Brush>()
    {
        fill_rounded_rect(ctx, rect, &brush, radius);
    }
}

/// Pressed-state alias of [`fill_hover_overlay`].
pub fn fill_press_overlay(
    ctx: &ID2D1DeviceContext,
    rect: D2D_RECT_F,
    radius: f32,
    overlay_color: D2D1_COLOR_F,
    slot: &mut Option<ID2D1SolidColorBrush>,
) {
    fill_hover_overlay(ctx, rect, radius, overlay_color, slot);
}

/// Creates a DirectWrite text format using `family` (or `"Segoe UI Variable Text"`),
/// falling back to `"Segoe UI"`, with `DWRITE_WORD_WRAPPING_NO_WRAP`.
pub fn create_text_format(
    factory: &IDWriteFactory,
    size_dip: f32,
    weight: DWRITE_FONT_WEIGHT,
    family: Option<&str>,
) -> Result<IDWriteTextFormat> {
    const PRIMARY: &str = "Segoe UI Variable Text";
    const FALLBACK: &str = "Segoe UI";
    let requested = match family {
        Some(f) if !f.is_empty() => f,
        _ => PRIMARY,
    };

    let locale = HSTRING::from("");
    let primary_h = HSTRING::from(requested);
    // SAFETY: `factory` is a valid `IDWriteFactory`.
    let format = unsafe {
        match factory.CreateTextFormat(
            &primary_h,
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size_dip,
            &locale,
        ) {
            Ok(fmt) => fmt,
            Err(_) if requested != FALLBACK => {
                let fallback_h = HSTRING::from(FALLBACK);
                factory.CreateTextFormat(
                    &fallback_h,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size_dip,
                    &locale,
                )?
            }
            Err(err) => return Err(err),
        }
    };
    // SAFETY: `format` is a valid `IDWriteTextFormat`.
    unsafe {
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
    }
    Ok(format)
}

/// Creates a bounded single-line `IDWriteTextLayout` with character-ellipsis trimming,
/// flattening any explicit line-break characters in the display copy.
pub fn create_single_line_text_layout(
    factory: &IDWriteFactory,
    format: &IDWriteTextFormat,
    text: &str,
    width_dip: f32,
    height_dip: f32,
) -> Result<IDWriteTextLayout> {
    let cleaned: String;
    let display_str = if text.contains(['\r', '\n', '\u{2028}', '\u{2029}']) {
        cleaned = text
            .chars()
            .map(|c| match c {
                '\r' | '\n' | '\u{2028}' | '\u{2029}' => ' ',
                other => other,
            })
            .collect();
        cleaned.as_str()
    } else {
        text
    };

    let wide: Vec<u16> = display_str.encode_utf16().collect();
    // SAFETY: `factory`, `format`, and `wide` are valid for `CreateTextLayout`.
    let layout = unsafe { factory.CreateTextLayout(&wide, format, width_dip, height_dip)? };
    // SAFETY: `layout` and `format` are valid DirectWrite objects.
    unsafe {
        layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        layout.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        let ellipsis = factory.CreateEllipsisTrimmingSign(format)?;
        let trimming = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            delimiter: 0,
            delimiterCount: 0,
        };
        layout.SetTrimming(&trimming, &ellipsis)?;
    }
    Ok(layout)
}

/// Measures a `IDWriteTextLayout` and returns its `DWRITE_TEXT_METRICS`.
pub fn text_layout_metrics(layout: &IDWriteTextLayout) -> Result<DWRITE_TEXT_METRICS> {
    let mut metrics = DWRITE_TEXT_METRICS::default();
    // SAFETY: `layout` is a valid `IDWriteTextLayout` and `metrics` is valid stack storage.
    unsafe {
        layout.GetMetrics(&raw mut metrics)?;
    }
    Ok(metrics)
}

/// Draws single-line text vertically centered within `[top, bottom]` at `x`.
pub fn draw_text_at(
    ctx: &ID2D1DeviceContext,
    format: &IDWriteTextFormat,
    text: &str,
    x: f32,
    top: f32,
    bottom: f32,
    brush: &ID2D1Brush,
) {
    if text.is_empty() {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let line_height = bottom - top;
    // SAFETY: `format` is a valid `IDWriteTextFormat`.
    let font_size = unsafe { format.GetFontSize() };
    let text_height = font_size * 1.4;
    let text_top = top + ((line_height - text_height) * 0.5).max(0.0);
    let layout_rect = D2D_RECT_F {
        left: x,
        top: text_top,
        right: x + 65536.0,
        bottom: text_top + text_height,
    };
    // SAFETY: `ctx`, `format`, `wide`, and `brush` are valid Direct2D/DirectWrite objects.
    unsafe {
        ctx.DrawText(
            &wide,
            format,
            &layout_rect,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// Draws single-line text centered on both axes within `rect`.
pub fn draw_text_centered(
    ctx: &ID2D1DeviceContext,
    format: &IDWriteTextFormat,
    text: &str,
    rect: D2D_RECT_F,
    brush: &ID2D1Brush,
) {
    if text.is_empty() || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: Temporarily centering horizontal and vertical text alignment on `format`,
    // drawing clipped within `rect`, and restoring the prior alignment values.
    unsafe {
        let prev_h = format.GetTextAlignment();
        let prev_v = format.GetParagraphAlignment();
        if prev_h != DWRITE_TEXT_ALIGNMENT_CENTER {
            let _ = format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        }
        if prev_v != DWRITE_PARAGRAPH_ALIGNMENT_CENTER {
            let _ = format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        }
        ctx.DrawText(
            &wide,
            format,
            &rect,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            DWRITE_MEASURING_MODE_NATURAL,
        );
        if prev_h != DWRITE_TEXT_ALIGNMENT_CENTER {
            let _ = format.SetTextAlignment(prev_h);
        }
        if prev_v != DWRITE_PARAGRAPH_ALIGNMENT_CENTER {
            let _ = format.SetParagraphAlignment(prev_v);
        }
    }
}

/// Fills a rounded rectangle using GDI (`RoundRect` with `NULL_PEN`), restoring DC objects.
pub fn gdi_rounded_rect(hdc: HDC, rect: RECT, fill: COLORREF, radius_px: i32) {
    if hdc.0.is_null() {
        return;
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return;
    }
    let clamped = radius_px.clamp(0, width.min(height) / 2);
    // SAFETY: Creating a solid brush, selecting into `hdc`, drawing `RoundRect`, and restoring prior objects.
    unsafe {
        let brush = CreateSolidBrush(fill);
        if brush.0.is_null() {
            return;
        }
        let null_pen = GetStockObject(NULL_PEN);
        let old_brush = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_pen = SelectObject(hdc, null_pen);
        let _ = RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right + 1,
            rect.bottom + 1,
            clamped * 2,
            clamped * 2,
        );
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

const K_CHECKBOX_ORIG_PROC_PROP: &str = "FastFiles.CheckboxOrigProc";
const K_CHECKBOX_DARK_ACTIVE_PROP: &str = "FastFiles.CheckboxDark";
const K_BST_CHECKED: isize = 1;
const K_BST_INDETERMINATE: isize = 2;
const K_BST_PUSHED: isize = 4;
const K_BST_FOCUS: isize = 8;

/// Returns `true` when `hwnd` is a standard Win32 `BUTTON` checkbox control
/// (`BS_CHECKBOX`, `BS_AUTOCHECKBOX`, `BS_3STATE`, or `BS_AUTO3STATE`).
#[must_use]
pub fn is_win32_checkbox_control(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: Validating `hwnd` and querying its Win32 class name and style bits.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        let mut class_buf = [0u16; 32];
        let len = GetClassNameW(hwnd, &mut class_buf);
        if len <= 0 {
            return false;
        }
        let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
        if !class_name.eq_ignore_ascii_case("BUTTON") {
            return false;
        }
        let btn_type = (GetWindowLongPtrW(hwnd, GWL_STYLE) as i32) & BS_TYPEMASK;
        btn_type == BS_CHECKBOX
            || btn_type == BS_AUTOCHECKBOX
            || btn_type == BS_3STATE
            || btn_type == BS_AUTO3STATE
    }
}

fn paint_dark_themed_checkbox(hwnd: HWND, dc: HDC, orig_proc: WNDPROC) {
    if hwnd.0.is_null() || dc.0.is_null() || orig_proc.is_none() {
        return;
    }
    let mut client = RECT::default();
    // SAFETY: Querying client bounds of valid checkbox `hwnd`.
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
    }
    let width = client.right - client.left;
    let height = client.bottom - client.top;
    if width <= 0 || height <= 0 {
        return;
    }

    // SAFETY: Double-buffered GDI painting of dark-mode Fluent checkbox checkmark and label,
    // restoring all selected GDI objects and freeing temporary resources before return.
    unsafe {
        let mem_dc = CreateCompatibleDC(Some(dc));
        let back_buffer = if !mem_dc.0.is_null() {
            CreateCompatibleBitmap(dc, width, height)
        } else {
            Default::default()
        };
        let use_mem = !mem_dc.0.is_null() && !back_buffer.0.is_null();
        let old_bitmap = if use_mem {
            SelectObject(mem_dc, HGDIOBJ(back_buffer.0))
        } else {
            HGDIOBJ::default()
        };
        let target_dc = if use_mem { mem_dc } else { dc };

        let mut dpi = GetDpiForWindow(hwnd);
        if dpi == 0 {
            dpi = 96;
        }
        let scale_px = |dip: i32| -> i32 { ((i64::from(dip) * i64::from(dpi) + 48) / 96) as i32 };
        let theme = get_ui_theme(true);

        let bg_brush = CreateSolidBrush(to_colorref(theme.background));
        if !bg_brush.0.is_null() {
            let local_rect = RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
            FillRect(target_dc, &local_rect, bg_brush);
            let _ = DeleteObject(HGDIOBJ(bg_brush.0));
        }

        let check_state = CallWindowProcW(orig_proc, hwnd, BM_GETCHECK, WPARAM(0), LPARAM(0)).0;
        let btn_state = CallWindowProcW(orig_proc, hwnd, BM_GETSTATE, WPARAM(0), LPARAM(0)).0;
        let enabled = IsWindowEnabled(hwnd).as_bool();
        let checked = check_state == K_BST_CHECKED || check_state == K_BST_INDETERMINATE;
        let pushed = (btn_state & K_BST_PUSHED) != 0;
        let focused = (btn_state & K_BST_FOCUS) != 0 || GetFocus() == hwnd;

        let box_size = 12.max(scale_px(16));
        let box_left = scale_px(2);
        let box_top = (height - box_size) / 2;
        let check_box = RECT {
            left: box_left,
            top: box_top,
            right: box_left + box_size,
            bottom: box_top + box_size,
        };
        let radius = 2.max(scale_px(3));

        if checked {
            let box_fill = to_colorref(if !enabled {
                theme.surface_subtle
            } else if pushed {
                theme.accent_hover
            } else {
                theme.accent
            });
            gdi_rounded_rect(target_dc, check_box, box_fill, radius);

            let mark_color = to_colorref(if enabled {
                theme.text_on_accent
            } else {
                theme.text_disabled
            });
            let pen_width = 2.max(scale_px(2));
            let mark_pen = CreatePen(PS_SOLID, pen_width, mark_color);
            if !mark_pen.0.is_null() {
                let old_pen = SelectObject(target_dc, HGDIOBJ(mark_pen.0));
                if check_state == K_BST_INDETERMINATE {
                    let mid_y = check_box.top + box_size / 2;
                    let x1 = check_box.left + (box_size * 25) / 100;
                    let x2 = check_box.left + (box_size * 75) / 100;
                    let _ = MoveToEx(target_dc, x1, mid_y, None);
                    let _ = LineTo(target_dc, x2 + 1, mid_y);
                } else {
                    let x1 = check_box.left + (box_size * 23) / 100;
                    let y1 = check_box.top + (box_size * 52) / 100;
                    let x2 = check_box.left + (box_size * 43) / 100;
                    let y2 = check_box.top + (box_size * 73) / 100;
                    let x3 = check_box.left + (box_size * 78) / 100;
                    let y3 = check_box.top + (box_size * 28) / 100;
                    let _ = MoveToEx(target_dc, x1, y1, None);
                    let _ = LineTo(target_dc, x2, y2);
                    let _ = LineTo(target_dc, x3, y3);
                    let _ = SetPixel(target_dc, x3, y3, mark_color);
                }
                SelectObject(target_dc, old_pen);
                let _ = DeleteObject(HGDIOBJ(mark_pen.0));
            }
        } else {
            let border_col = to_colorref(if !enabled {
                theme.divider_subtle
            } else {
                theme.text_secondary
            });
            let inner_col = to_colorref(if pushed {
                theme.surface_subtle
            } else {
                theme.surface_elevated
            });
            gdi_rounded_rect(target_dc, check_box, border_col, radius);
            let inner_box = RECT {
                left: check_box.left + 1,
                top: check_box.top + 1,
                right: check_box.right - 1,
                bottom: check_box.bottom - 1,
            };
            if inner_box.right > inner_box.left && inner_box.bottom > inner_box.top {
                gdi_rounded_rect(target_dc, inner_box, inner_col, 1.max(radius - 1));
            }
        }

        let text_len = GetWindowTextLengthW(hwnd);
        if text_len > 0 {
            let mut label = vec![0u16; (text_len as usize) + 1];
            let copied = GetWindowTextW(hwnd, &mut label);
            if copied > 0 {
                label.truncate(copied as usize);
                let font = SendMessageW(hwnd, WM_GETFONT, Some(WPARAM(0)), Some(LPARAM(0)));
                let old_font = if font.0 != 0 {
                    Some(SelectObject(target_dc, HGDIOBJ(font.0 as *mut c_void)))
                } else {
                    None
                };
                SetBkMode(target_dc, TRANSPARENT);
                SetTextColor(
                    target_dc,
                    to_colorref(if enabled {
                        theme.text
                    } else {
                        theme.text_disabled
                    }),
                );
                let mut text_rect = RECT {
                    left: check_box.right + scale_px(8),
                    top: 0,
                    right: width - scale_px(2),
                    bottom: height,
                };
                DrawTextW(
                    target_dc,
                    &mut label,
                    &mut text_rect,
                    DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS,
                );
                if let Some(prev) = old_font
                    && !prev.is_invalid()
                {
                    SelectObject(target_dc, prev);
                }
            }
        }

        if focused {
            let focus_pen = CreatePen(PS_SOLID, 1, to_colorref(theme.focus_stroke));
            if !focus_pen.0.is_null() {
                let old_pen = SelectObject(target_dc, HGDIOBJ(focus_pen.0));
                let hollow = GetStockObject(NULL_BRUSH);
                let old_brush = SelectObject(target_dc, hollow);
                let focus_radius = scale_px(4);
                let _ = RoundRect(
                    target_dc,
                    0,
                    0,
                    width,
                    height,
                    focus_radius * 2,
                    focus_radius * 2,
                );
                SelectObject(target_dc, old_brush);
                SelectObject(target_dc, old_pen);
                let _ = DeleteObject(HGDIOBJ(focus_pen.0));
            }
        }

        if use_mem {
            let _ = BitBlt(dc, 0, 0, width, height, Some(mem_dc), 0, 0, SRCCOPY);
            SelectObject(mem_dc, old_bitmap);
        }
        if !back_buffer.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(back_buffer.0));
        }
        if !mem_dc.0.is_null() {
            let _ = DeleteDC(mem_dc);
        }
    }
}

unsafe extern "system" fn dark_checkbox_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let orig_prop = to_wide_null(K_CHECKBOX_ORIG_PROC_PROP);
    let dark_prop = to_wide_null(K_CHECKBOX_DARK_ACTIVE_PROP);
    // SAFETY: Reading subclass properties attached to `hwnd` by `attach_dark_themed_checkbox`.
    unsafe {
        let raw_orig = GetPropW(hwnd, PCWSTR(orig_prop.as_ptr()));
        if raw_orig.0.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let orig_proc: WNDPROC = Some(std::mem::transmute::<
            *mut c_void,
            unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
        >(raw_orig.0));

        if message == WM_NCDESTROY {
            let _ = RemovePropW(hwnd, PCWSTR(orig_prop.as_ptr()));
            let _ = RemovePropW(hwnd, PCWSTR(dark_prop.as_ptr()));
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, raw_orig.0 as isize);
            return CallWindowProcW(orig_proc, hwnd, message, wparam, lparam);
        }

        let dark_active =
            !GetPropW(hwnd, PCWSTR(dark_prop.as_ptr())).0.is_null() && !system_high_contrast();
        if !dark_active {
            return CallWindowProcW(orig_proc, hwnd, message, wparam, lparam);
        }

        if message == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if message == WM_PAINT {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            paint_dark_themed_checkbox(hwnd, dc, orig_proc);
            let _ = EndPaint(hwnd, &paint);
            return LRESULT(0);
        }
        if message == WM_PRINTCLIENT {
            paint_dark_themed_checkbox(hwnd, HDC(wparam.0 as *mut c_void), orig_proc);
            return LRESULT(0);
        }
        if message == BM_SETCHECK
            || message == BM_SETSTATE
            || message == WM_SETTEXT
            || message == WM_ENABLE
            || message == WM_SETFOCUS
            || message == WM_KILLFOCUS
            || message == WM_LBUTTONDOWN
            || message == WM_LBUTTONUP
            || message == WM_KEYDOWN
            || message == WM_KEYUP
        {
            let result = CallWindowProcW(orig_proc, hwnd, message, wparam, lparam);
            let _ = InvalidateRect(Some(hwnd), None, false);
            if message == BM_SETCHECK || message == WM_LBUTTONUP || message == WM_KEYUP {
                let _ = UpdateWindow(hwnd);
            }
            return result;
        }
        CallWindowProcW(orig_proc, hwnd, message, wparam, lparam)
    }
}

/// Attaches (or updates/disables) the dark-mode owner-painted Fluent checkbox subclass
/// on a Win32 checkbox control (`commit 963b247`), automatically disabling under High Contrast.
pub fn attach_dark_themed_checkbox(hwnd: HWND, dark: bool) {
    if !is_win32_checkbox_control(hwnd) {
        return;
    }
    let orig_prop = to_wide_null(K_CHECKBOX_ORIG_PROC_PROP);
    let dark_prop = to_wide_null(K_CHECKBOX_DARK_ACTIVE_PROP);
    // SAFETY: Subclassing valid checkbox `hwnd` once and toggling dark-active window property.
    unsafe {
        if GetPropW(hwnd, PCWSTR(orig_prop.as_ptr())).0.is_null() {
            let current_proc = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
            let our_proc = dark_checkbox_wnd_proc as *const () as isize;
            if current_proc != 0 && current_proc != our_proc {
                let _ = SetPropW(
                    hwnd,
                    PCWSTR(orig_prop.as_ptr()),
                    Some(HANDLE(current_proc as *mut c_void)),
                );
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, our_proc);
            }
        }
        if dark && !system_high_contrast() {
            let _ = SetPropW(
                hwnd,
                PCWSTR(dark_prop.as_ptr()),
                Some(HANDLE(std::ptr::dangling_mut::<c_void>())),
            );
        } else {
            let _ = RemovePropW(hwnd, PCWSTR(dark_prop.as_ptr()));
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_and_rect_conversions_round_trip() {
        let c = ColorF::from_rgb_alpha(0x60CDFF, 0.5);
        let d2d = to_d2d_color(c);
        assert_eq!(from_d2d_color(d2d), c);

        let r = RectF::new(1.0, 2.0, 100.0, 50.0);
        assert_eq!(from_d2d_rect(to_d2d_rect(r)), r);

        let opaque = ColorF::from_rgb(0x123456);
        let cref = to_colorref(opaque);
        assert_eq!(cref.0, 0x0056_3412);
        let back = from_d2d_color(colorref_to_d2d(cref));
        assert!((back.r - opaque.r).abs() < 0.01);
        assert!((back.g - opaque.g).abs() < 0.01);
        assert!((back.b - opaque.b).abs() < 0.01);

        let mid = lerp_color(
            D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            },
            D2D1_COLOR_F {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
            0.5,
        );
        assert!((mid.r - 0.5).abs() < 1e-6);
    }
}
