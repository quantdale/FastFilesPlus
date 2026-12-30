//! Fluent 2 + Mica Alt design tokens, typography scale, density profiles,
//! and geometry metrics (`UITheme.h`).

/// Normalized RGBA color matching Direct2D `D2D1_COLOR_F`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ColorF {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl ColorF {
    #[must_use]
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    #[must_use]
    pub const fn from_rgb(rgb: u32) -> Self {
        Self::from_rgb_alpha(rgb, 1.0)
    }

    #[must_use]
    pub const fn from_rgb_alpha(rgb: u32, a: f32) -> Self {
        Self {
            r: ((rgb >> 16) & 0xFF) as f32 / 255.0,
            g: ((rgb >> 8) & 0xFF) as f32 / 255.0,
            b: (rgb & 0xFF) as f32 / 255.0,
            a,
        }
    }

    /// Converts to Win32 `COLORREF` (`0x00BBGGRR`).
    #[must_use]
    pub fn to_colorref(self) -> u32 {
        let r = (self.r.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        let g = (self.g.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        let b = (self.b.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        (b << 16) | (g << 8) | r
    }

    /// Converts from Win32 `COLORREF` (`0x00BBGGRR`) with opaque alpha.
    #[must_use]
    pub const fn from_colorref(colorref: u32) -> Self {
        Self {
            r: (colorref & 0xFF) as f32 / 255.0,
            g: ((colorref >> 8) & 0xFF) as f32 / 255.0,
            b: ((colorref >> 16) & 0xFF) as f32 / 255.0,
            a: 1.0,
        }
    }
}

/// DIP-space rectangle matching Direct2D `D2D1_RECT_F`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RectF {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RectF {
    #[must_use]
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    #[must_use]
    pub const fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    #[must_use]
    pub const fn width(&self) -> f32 {
        if self.right > self.left {
            self.right - self.left
        } else {
            0.0
        }
    }

    #[must_use]
    pub const fn height(&self) -> f32 {
        if self.bottom > self.top {
            self.bottom - self.top
        } else {
            0.0
        }
    }
}

/// Complete Windows 11 23H2/24H2 Fluent 2 + Mica Alt semantic palette.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct UiTheme {
    // Surfaces
    pub background: ColorF,
    pub surface: ColorF,
    pub border: ColorF,
    // Text
    pub text: ColorF,
    pub text_secondary: ColorF,
    pub text_on_accent: ColorF,
    // Accent / selection
    pub accent: ColorF,
    pub accent_hover: ColorF,
    // Glyphs
    pub folder_glyph: ColorF,
    pub file_glyph: ColorF,
    // Status
    pub error: ColorF,
    pub badge_active_bg: ColorF,
    pub badge_active_text: ColorF,
    pub badge_degraded_bg: ColorF,
    pub badge_degraded_text: ColorF,
    pub treemap_calculating: ColorF,
    // Search edit
    pub search_border: ColorF,
    pub search_text: ColorF,
    pub search_placeholder: ColorF,
    // Surface hierarchy and interaction overlays
    pub surface_elevated: ColorF,
    pub surface_subtle: ColorF,
    pub hover_overlay: ColorF,
    pub press_overlay: ColorF,
    pub selection_soft: ColorF,
    pub divider_subtle: ColorF,
    pub focus_stroke: ColorF,
    // Semantic extensions
    pub text_tertiary: ColorF,
    pub text_disabled: ColorF,
    pub success: ColorF,
    pub warning: ColorF,
    pub info: ColorF,
    pub drop_target_stroke: ColorF,
    // Fluent 2 Mica Alt elevation rungs & Explorer semantic tokens
    pub mica_fallback: ColorF,
    pub mica_plate: ColorF,
    pub mica_plate_opaque: ColorF,
    pub content_layer: ColorF,
    pub content_layer_opaque: ColorF,
    pub card_fill: ColorF,
    pub card_stroke: ColorF,
    pub control_fill: ColorF,
    pub control_hover: ColorF,
    pub control_press: ColorF,
    pub control_stroke: ColorF,
    pub input_active_bg: ColorF,
    pub tab_active_fill: ColorF,
    pub tab_inactive_hover: ColorF,
    pub selection_fill: ColorF,
    pub selection_stroke: ColorF,
    pub close_hover_bg: ColorF,
    pub drive_bar_normal: ColorF,
    pub drive_bar_caution: ColorF,
    pub drive_bar_critical: ColorF,
}

#[must_use]
pub const fn get_ui_theme(dark: bool) -> UiTheme {
    if dark {
        let mica_plate = ColorF::from_rgb_alpha(0x3A3A3A, 0.45);
        UiTheme {
            background: ColorF::from_rgb(0x191919),
            surface: ColorF::from_rgb(0x202020),
            border: ColorF::from_rgb(0x3D3D3D),
            text: ColorF::from_rgb(0xFFFFFF),
            text_secondary: ColorF::from_rgb(0xC8C8C8),
            text_on_accent: ColorF::from_rgb(0x000000),
            accent: ColorF::from_rgb(0x60CDFF),
            accent_hover: ColorF::from_rgb(0x76D4FF),
            folder_glyph: ColorF::from_rgb(0x60CDFF),
            file_glyph: ColorF::from_rgb(0xC8C8C8),
            error: ColorF::from_rgb(0xFF99A4),
            badge_active_bg: ColorF::from_rgb(0x183525),
            badge_active_text: ColorF::from_rgb(0x6CCB5F),
            badge_degraded_bg: ColorF::from_rgb(0x3D3112),
            badge_degraded_text: ColorF::from_rgb(0xFCE100),
            treemap_calculating: ColorF::from_rgb(0x4A3B14),
            search_border: ColorF::from_rgb(0x484848),
            search_text: ColorF::from_rgb(0xFFFFFF),
            search_placeholder: ColorF::from_rgb(0xA6A6A6),
            surface_elevated: ColorF::from_rgb(0x2C2C2C),
            surface_subtle: ColorF::from_rgb(0x242424),
            hover_overlay: ColorF::new(1.0, 1.0, 1.0, 0.060),
            press_overlay: ColorF::new(1.0, 1.0, 1.0, 0.100),
            selection_soft: ColorF::from_rgb_alpha(0x60CDFF, 0.16),
            divider_subtle: ColorF::new(1.0, 1.0, 1.0, 0.084),
            focus_stroke: ColorF::from_rgb(0x60CDFF),
            text_tertiary: ColorF::from_rgb(0x9E9E9E),
            text_disabled: ColorF::from_rgb(0x787878),
            success: ColorF::from_rgb(0x6CCB5F),
            warning: ColorF::from_rgb(0xFCE100),
            info: ColorF::from_rgb(0x60CDFF),
            drop_target_stroke: ColorF::from_rgb(0x60CDFF),
            mica_fallback: ColorF::from_rgb(0x0A0A0A),
            mica_plate,
            mica_plate_opaque: ColorF::from_rgb(0x202020),
            content_layer: ColorF::from_rgb_alpha(0x262626, 0.72),
            content_layer_opaque: ColorF::from_rgb(0x1E1E1E),
            card_fill: ColorF::new(1.0, 1.0, 1.0, 0.055),
            card_stroke: ColorF::new(1.0, 1.0, 1.0, 0.075),
            control_fill: ColorF::new(1.0, 1.0, 1.0, 0.060),
            control_hover: ColorF::new(1.0, 1.0, 1.0, 0.085),
            control_press: ColorF::new(1.0, 1.0, 1.0, 0.035),
            control_stroke: ColorF::new(1.0, 1.0, 1.0, 0.080),
            input_active_bg: ColorF::from_rgb_alpha(0x1C1C1C, 0.88),
            tab_active_fill: mica_plate,
            tab_inactive_hover: ColorF::new(1.0, 1.0, 1.0, 0.060),
            selection_fill: ColorF::from_rgb_alpha(0x60CDFF, 0.16),
            selection_stroke: ColorF::from_rgb_alpha(0x60CDFF, 0.45),
            close_hover_bg: ColorF::from_rgb(0xC42B1C),
            drive_bar_normal: ColorF::from_rgb(0x60CDFF),
            drive_bar_caution: ColorF::from_rgb(0xFCE100),
            drive_bar_critical: ColorF::from_rgb(0xFF6B70),
        }
    } else {
        let mica_plate = ColorF::new(1.0, 1.0, 1.0, 0.70);
        UiTheme {
            background: ColorF::from_rgb(0xF3F3F3),
            surface: ColorF::from_rgb(0xFFFFFF),
            border: ColorF::from_rgb(0xDCDCDC),
            text: ColorF::from_rgb(0x1A1A1A),
            text_secondary: ColorF::from_rgb(0x5C5C5C),
            text_on_accent: ColorF::from_rgb(0xFFFFFF),
            accent: ColorF::from_rgb(0x005FB8),
            accent_hover: ColorF::from_rgb(0x0052A3),
            folder_glyph: ColorF::from_rgb(0x005FB8),
            file_glyph: ColorF::from_rgb(0x5C5C5C),
            error: ColorF::from_rgb(0xC42B1C),
            badge_active_bg: ColorF::from_rgb(0xDFF6DD),
            badge_active_text: ColorF::from_rgb(0x0F7B0F),
            badge_degraded_bg: ColorF::from_rgb(0xFFF4CE),
            badge_degraded_text: ColorF::from_rgb(0x835B00),
            treemap_calculating: ColorF::from_rgb(0xFFF4CE),
            search_border: ColorF::from_rgb(0xCCCCCC),
            search_text: ColorF::from_rgb(0x1A1A1A),
            search_placeholder: ColorF::from_rgb(0x616161),
            surface_elevated: ColorF::from_rgb(0xFFFFFF),
            surface_subtle: ColorF::from_rgb(0xEAEAEA),
            hover_overlay: ColorF::new(0.0, 0.0, 0.0, 0.038),
            press_overlay: ColorF::new(0.0, 0.0, 0.0, 0.068),
            selection_soft: ColorF::from_rgb_alpha(0x005FB8, 0.11),
            divider_subtle: ColorF::new(0.0, 0.0, 0.0, 0.058),
            focus_stroke: ColorF::from_rgb(0x005FB8),
            text_tertiary: ColorF::from_rgb(0x6B6B6B),
            text_disabled: ColorF::from_rgb(0x9E9E9E),
            success: ColorF::from_rgb(0x0F7B0F),
            warning: ColorF::from_rgb(0x9D5D00),
            info: ColorF::from_rgb(0x005FB8),
            drop_target_stroke: ColorF::from_rgb(0x005FB8),
            mica_fallback: ColorF::from_rgb(0xDADADA),
            mica_plate,
            mica_plate_opaque: ColorF::from_rgb(0xF4F4F4),
            content_layer: ColorF::from_rgb_alpha(0xFCFCFC, 0.86),
            content_layer_opaque: ColorF::from_rgb(0xFFFFFF),
            card_fill: ColorF::new(1.0, 1.0, 1.0, 0.80),
            card_stroke: ColorF::new(0.0, 0.0, 0.0, 0.065),
            control_fill: ColorF::new(1.0, 1.0, 1.0, 0.72),
            control_hover: ColorF::from_rgb_alpha(0xF9F9F9, 0.55),
            control_press: ColorF::from_rgb_alpha(0xF9F9F9, 0.35),
            control_stroke: ColorF::new(0.0, 0.0, 0.0, 0.080),
            input_active_bg: ColorF::from_rgb(0xFFFFFF),
            tab_active_fill: mica_plate,
            tab_inactive_hover: ColorF::new(1.0, 1.0, 1.0, 0.45),
            selection_fill: ColorF::from_rgb_alpha(0x005FB8, 0.11),
            selection_stroke: ColorF::from_rgb_alpha(0x005FB8, 0.40),
            close_hover_bg: ColorF::from_rgb(0xC42B1C),
            drive_bar_normal: ColorF::from_rgb(0x0078D4),
            drive_bar_caution: ColorF::from_rgb(0xD88A00),
            drive_bar_critical: ColorF::from_rgb(0xC42B1C),
        }
    }
}

/// Adjusts a raw Windows DWM `AccentColor` ABGR DWORD for legibility against dark/light surfaces.
#[must_use]
pub fn adjust_system_accent_color(abgr: Option<u32>, dark: bool) -> ColorF {
    let fallback = if dark {
        ColorF::from_rgb(0x60CDFF)
    } else {
        ColorF::from_rgb(0x005FB8)
    };
    let Some(abgr) = abgr else {
        return fallback;
    };
    if (abgr & 0x00FF_FFFF) == 0 {
        return fallback;
    }
    let mut r = (abgr & 0xFF) as f32 / 255.0;
    let mut g = ((abgr >> 8) & 0xFF) as f32 / 255.0;
    let mut b = ((abgr >> 16) & 0xFF) as f32 / 255.0;

    let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if dark && luminance < 0.35 {
        const LIFT: f32 = 0.45;
        r += (1.0 - r) * LIFT;
        g += (1.0 - g) * LIFT;
        b += (1.0 - b) * LIFT;
    } else if !dark && luminance > 0.65 {
        const SCALE: f32 = 0.65;
        r *= SCALE;
        g *= SCALE;
        b *= SCALE;
    }
    ColorF::new(r, g, b, 1.0)
}

/// Centralized DIP layout metrics (`UiMetrics`).
pub struct UiMetrics;

impl UiMetrics {
    pub const CHROME_HEIGHT: f32 = 72.0;
    pub const COLUMN_WIDTH: f32 = 240.0;
    pub const ROW_HEIGHT: f32 = 38.0;
    pub const BADGE_HEIGHT: f32 = 28.0;
    pub const CONTROL_HEIGHT: f32 = 32.0;
    pub const PALETTE_WIDTH: f32 = 560.0;
    pub const PALETTE_MAX_HEIGHT: f32 = 360.0;
    pub const PALETTE_MARGIN: f32 = 20.0;
    pub const PALETTE_VERTICAL_CLEARANCE: f32 = 80.0;
    pub const PALETTE_QUERY_EXTRA_HEIGHT: f32 = 6.0;
    pub const RADIUS_SMALL: f32 = 6.0;
    pub const RADIUS_MEDIUM: f32 = 8.0;
    pub const SPACE_XXS: f32 = 2.0;
    pub const SPACE_XS: f32 = 4.0;
    pub const SPACE_S: f32 = 8.0;
    pub const SPACE_SM: f32 = 12.0;
    pub const SPACE_M: f32 = 16.0;
    pub const SPACE_L: f32 = 24.0;
    pub const SPACE_XL: f32 = 32.0;
    pub const ICON_SIZE: f32 = 16.0;
    pub const ICON_SIZE_LG: f32 = 20.0;
    pub const TARGET_MIN_SIZE: f32 = 28.0;
    pub const RADIUS_FIELD: f32 = 7.0;
    pub const FONT_SIZE_CAPTION: f32 = 12.0;
    pub const FONT_SIZE_BODY: f32 = 14.0;
    pub const FONT_SIZE_SUBTITLE: f32 = 16.0;
    pub const FONT_SIZE_TITLE: f32 = 20.0;
    pub const FONT_SIZE_LARGE_TITLE: f32 = 28.0;
    pub const TAB_BAR_HEIGHT: f32 = 40.0;
    pub const TAB_BAR_HEIGHT_MAXIMIZED: f32 = 32.0;
    pub const NAV_BAR_HEIGHT: f32 = 44.0;
    pub const COMMAND_BAR_HEIGHT: f32 = 44.0;
    pub const STATUS_BAR_HEIGHT: f32 = 28.0;
    pub const SIDEBAR_DEFAULT_WIDTH: f32 = 240.0;
    pub const DETAILS_PANE_DEFAULT_WIDTH: f32 = 300.0;
    pub const EXPLORER_ROW_HEIGHT: f32 = 34.0;
    pub const EXPLORER_HEADER_HEIGHT: f32 = 32.0;
    pub const RADIUS_CONTROL: f32 = 4.0;
    pub const RADIUS_SURFACE: f32 = 8.0;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiTypeRole {
    Caption,
    Body,
    BodyStrong,
    Subtitle,
    PageTitle,
    LargeTitle,
}

#[must_use]
pub const fn ui_type_size(role: UiTypeRole) -> f32 {
    match role {
        UiTypeRole::Caption => UiMetrics::FONT_SIZE_CAPTION,
        UiTypeRole::Body | UiTypeRole::BodyStrong => UiMetrics::FONT_SIZE_BODY,
        UiTypeRole::Subtitle => UiMetrics::FONT_SIZE_SUBTITLE,
        UiTypeRole::PageTitle => UiMetrics::FONT_SIZE_TITLE,
        UiTypeRole::LargeTitle => UiMetrics::FONT_SIZE_LARGE_TITLE,
    }
}

#[must_use]
pub const fn ui_type_semibold(role: UiTypeRole) -> bool {
    matches!(
        role,
        UiTypeRole::BodyStrong
            | UiTypeRole::Subtitle
            | UiTypeRole::PageTitle
            | UiTypeRole::LargeTitle
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiDensityProfile {
    #[default]
    Compact,
    Comfortable,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiDensity {
    pub row_height: f32,
    pub control_height: f32,
    pub icon_size: f32,
    pub row_gap: f32,
    pub command_gap: f32,
}

#[must_use]
pub const fn get_ui_density(profile: UiDensityProfile) -> UiDensity {
    match profile {
        UiDensityProfile::Comfortable => UiDensity {
            row_height: 44.0,
            control_height: 36.0,
            icon_size: 20.0,
            row_gap: 8.0,
            command_gap: 8.0,
        },
        UiDensityProfile::Compact => UiDensity {
            row_height: UiMetrics::ROW_HEIGHT,
            control_height: UiMetrics::CONTROL_HEIGHT,
            icon_size: UiMetrics::ICON_SIZE,
            row_gap: UiMetrics::SPACE_XS,
            command_gap: UiMetrics::SPACE_XS,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiVisualState {
    Rest,
    Hover,
    Pressed,
    Focused,
    SelectedFocused,
    SelectedUnfocused,
    Disabled,
    Busy,
    DropTarget,
}

#[must_use]
pub fn ui_lerp_color(a: ColorF, b: ColorF, t: f32) -> ColorF {
    let t = t.clamp(0.0, 1.0);
    ColorF {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

fn relative_luminance(color: ColorF) -> f32 {
    let linear = |c: f32| {
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

fn contrast_ratio(a: ColorF, b: ColorF) -> f32 {
    let (a, b) = (relative_luminance(a), relative_luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The high-contrast highlight color made transparent enough that `text`, which the views keep
/// on hovered and selected items, stays readable over it. The highlight color itself is only
/// meant to be read with its own text color and is often close to the normal one.
#[must_use]
pub fn high_contrast_item_fill(highlight: ColorF, background: ColorF, text: ColorF) -> ColorF {
    const READABLE: f32 = 7.0;
    let alpha = (1..=20u8)
        .rev()
        .map(|step| f32::from(step) / 20.0)
        .find(|&t| contrast_ratio(ui_lerp_color(background, highlight, t), text) >= READABLE)
        .unwrap_or(0.05);
    ColorF {
        a: alpha,
        ..highlight
    }
}

#[must_use]
pub fn ui_category_tile_color(category_id: &str, dark: bool) -> ColorF {
    if category_id.is_empty() {
        return ColorF::from_rgb(if dark { 0x283242 } else { 0xDCE4F0 });
    }
    if category_id.eq_ignore_ascii_case("video") || category_id.eq_ignore_ascii_case("videos") {
        return ColorF::from_rgb(if dark { 0x6E2B3E } else { 0xF8B4C4 });
    }
    if category_id.eq_ignore_ascii_case("image") || category_id.eq_ignore_ascii_case("images") {
        return ColorF::from_rgb(if dark { 0x4D3175 } else { 0xD8C2F8 });
    }
    if category_id.eq_ignore_ascii_case("audio") || category_id.eq_ignore_ascii_case("music") {
        return ColorF::from_rgb(if dark { 0x1B5668 } else { 0xA8E0F0 });
    }
    if category_id.eq_ignore_ascii_case("document") || category_id.eq_ignore_ascii_case("documents")
    {
        return ColorF::from_rgb(if dark { 0x1D5945 } else { 0xAEE8D2 });
    }
    if category_id.eq_ignore_ascii_case("archive") || category_id.eq_ignore_ascii_case("archives") {
        return ColorF::from_rgb(if dark { 0x6B4B19 } else { 0xF8D99E });
    }
    if category_id.eq_ignore_ascii_case("development")
        || category_id.eq_ignore_ascii_case("code")
        || category_id.eq_ignore_ascii_case("dev")
    {
        return ColorF::from_rgb(if dark { 0x1E467A } else { 0xB3D4FC });
    }
    if category_id.eq_ignore_ascii_case("executable")
        || category_id.eq_ignore_ascii_case("executables")
    {
        return ColorF::from_rgb(if dark { 0x70391D } else { 0xFAC4A6 });
    }
    if category_id.eq_ignore_ascii_case("vm")
        || category_id.eq_ignore_ascii_case("vm-image")
        || category_id.eq_ignore_ascii_case("vms")
    {
        return ColorF::from_rgb(if dark { 0x3B4B6B } else { 0xC5D2EA });
    }
    if category_id.eq_ignore_ascii_case("game") || category_id.eq_ignore_ascii_case("games") {
        return ColorF::from_rgb(if dark { 0x5B2F5E } else { 0xE8BCEB });
    }
    if category_id.eq_ignore_ascii_case("folder") {
        return ColorF::from_rgb(if dark { 0x243044 } else { 0xD5E2F5 });
    }
    ColorF::from_rgb(if dark { 0x2B3340 } else { 0xDFE6F0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_contrast_items_stay_readable_and_visible() {
        // (highlight, window, window text) of the Windows 11 contrast themes.
        for (highlight, window, text) in [
            (0x8EE3F0, 0x202020, 0xFFFFFF), // Aquatic
            (0x903909, 0xFFFAEF, 0x3D3D3D), // Desert
            (0xA1BFDE, 0x2D3236, 0xFFFFFF), // Dusk
            (0xD6B4FD, 0x000000, 0xFFFFFF), // Night sky
        ] {
            let window = ColorF::from_rgb(window);
            let text = ColorF::from_rgb(text);
            let fill = high_contrast_item_fill(ColorF::from_rgb(highlight), window, text);
            let shown = ui_lerp_color(window, ColorF { a: 1.0, ..fill }, fill.a);
            assert!(contrast_ratio(shown, text) >= 7.0, "{highlight:06X}");
            assert!(contrast_ratio(shown, window) > 1.2, "{highlight:06X}");
        }
    }
}
