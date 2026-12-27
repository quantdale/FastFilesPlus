//! Canonical semantic state->color resolver shared across selectable surfaces (`UiStatePalette.h`).

use crate::ui_theme::{ColorF, UiTheme, UiVisualState, ui_lerp_color};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SystemHighContrastColors {
    pub window_text: ColorF,
    pub highlight: ColorF,
    pub highlight_text: ColorF,
    pub menu_hilight: ColorF,
    pub gray_text: ColorF,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiStatePalette {
    pub fill: ColorF,
    pub has_fill: bool,
    pub text: ColorF,
    pub secondary: ColorF,
    pub tertiary: ColorF,
    pub ring: ColorF,
    pub has_ring: bool,
}

impl Default for UiStatePalette {
    fn default() -> Self {
        Self {
            fill: ColorF::new(0.0, 0.0, 0.0, 0.0),
            has_fill: false,
            text: ColorF::new(0.0, 0.0, 0.0, 1.0),
            secondary: ColorF::new(0.0, 0.0, 0.0, 1.0),
            tertiary: ColorF::new(0.0, 0.0, 0.0, 1.0),
            ring: ColorF::new(0.0, 0.0, 0.0, 1.0),
            has_ring: false,
        }
    }
}

#[must_use]
pub fn resolve_ui_state_palette(
    theme: &UiTheme,
    state: UiVisualState,
    high_contrast: Option<&SystemHighContrastColors>,
) -> UiStatePalette {
    let mut palette = UiStatePalette::default();
    if let Some(hc) = high_contrast {
        palette.text = hc.window_text;
        palette.secondary = hc.window_text;
        palette.tertiary = hc.window_text;
        match state {
            UiVisualState::SelectedFocused | UiVisualState::SelectedUnfocused => {
                palette.fill = hc.highlight;
                palette.has_fill = true;
                palette.text = hc.highlight_text;
                palette.secondary = hc.highlight_text;
                palette.tertiary = hc.highlight_text;
            }
            UiVisualState::Hover | UiVisualState::Pressed => {
                palette.fill = hc.menu_hilight;
                palette.has_fill = true;
                palette.text = hc.highlight_text;
                palette.secondary = hc.highlight_text;
                palette.tertiary = hc.highlight_text;
            }
            UiVisualState::Disabled => {
                palette.text = hc.gray_text;
                palette.secondary = hc.gray_text;
                palette.tertiary = hc.gray_text;
            }
            UiVisualState::Focused => {
                palette.ring = hc.window_text;
                palette.has_ring = true;
            }
            UiVisualState::Rest | UiVisualState::Busy | UiVisualState::DropTarget => {}
        }
        return palette;
    }

    palette.text = theme.text;
    palette.secondary = theme.text_secondary;
    palette.tertiary = theme.text_tertiary;
    match state {
        UiVisualState::Hover => {
            palette.fill = theme.hover_overlay;
            palette.has_fill = true;
        }
        UiVisualState::Pressed => {
            palette.fill = theme.press_overlay;
            palette.has_fill = true;
        }
        UiVisualState::SelectedUnfocused => {
            palette.fill = theme.selection_soft;
            palette.has_fill = true;
        }
        UiVisualState::SelectedFocused => {
            palette.fill = theme.accent;
            palette.has_fill = true;
            palette.text = theme.text_on_accent;
            palette.secondary = ui_lerp_color(theme.text_on_accent, theme.accent, 0.22);
            palette.tertiary = ui_lerp_color(theme.text_on_accent, theme.accent, 0.38);
        }
        UiVisualState::Disabled => {
            palette.text = theme.text_disabled;
            palette.secondary = theme.text_disabled;
            palette.tertiary = theme.text_disabled;
        }
        UiVisualState::DropTarget => {
            palette.fill = theme.selection_soft;
            palette.has_fill = true;
        }
        UiVisualState::Focused => {
            palette.ring = theme.focus_stroke;
            palette.has_ring = true;
        }
        UiVisualState::Busy | UiVisualState::Rest => {}
    }
    palette
}
