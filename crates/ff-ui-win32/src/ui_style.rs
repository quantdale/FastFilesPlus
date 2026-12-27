//! Win32/Direct2D/DirectWrite styling, color conversion, brush cache, and text helpers (`UiStyle.*`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU8, Ordering};

use ff_ui_core::ui_theme::{ColorF, RectF, ui_lerp_color};
use windows::Win32::Foundation::COLORREF;
use windows::Win32::Foundation::RECT;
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
    CreateSolidBrush, DeleteObject, GetStockObject, GetSysColor, HDC, HGDIOBJ, NULL_PEN, RoundRect,
    SYS_COLOR_INDEX, SelectObject,
};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};
use windows_core::{HSTRING, Interface, Result};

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
