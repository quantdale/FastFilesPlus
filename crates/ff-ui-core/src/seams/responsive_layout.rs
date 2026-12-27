//! Responsive shell content-width breakpoints (`ResponsiveLayout.h`).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiResponsiveState {
    Narrow,
    #[default]
    Normal,
    Wide,
}

pub const K_UI_NARROW_BELOW_DIP: f32 = 640.0;
pub const K_UI_WIDE_FROM_DIP: f32 = 1040.0;

#[must_use]
pub const fn classify_content_width(content_width_dip: f32, dual_pane: bool) -> UiResponsiveState {
    let clamped = if content_width_dip > 0.0 {
        content_width_dip
    } else {
        0.0
    };
    let effective = if dual_pane { clamped * 0.5 } else { clamped };
    if effective < K_UI_NARROW_BELOW_DIP {
        UiResponsiveState::Narrow
    } else if effective >= K_UI_WIDE_FROM_DIP {
        UiResponsiveState::Wide
    } else {
        UiResponsiveState::Normal
    }
}
