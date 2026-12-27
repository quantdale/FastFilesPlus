//! Responsive details-pane / disclosure-rail layout (`DetailsLayout.h`).

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DetailsLayoutRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetailsPresentation {
    #[default]
    Hidden,
    DisclosureRail,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DetailsLayout {
    pub viewport_width_dip: f32,
    pub viewport_height_dip: f32,
    pub available_column_width_dip: f32,
    pub pane_width_dip: f32,
    pub details_rect: DetailsLayoutRect,
    pub column_clip_rect: DetailsLayoutRect,
    pub pane_visible: bool,
    pub pane_collapsed: bool,
    pub presentation: DetailsPresentation,
}

#[must_use]
pub fn compute_details_layout(
    viewport_width_pixels: f32,
    viewport_height_pixels: f32,
    details_pane_visible: bool,
    dpi_scale: f32,
    dual_pane: bool,
) -> DetailsLayout {
    let scale = dpi_scale.max(0.01);
    let width_dip = (viewport_width_pixels / scale).max(0.0);
    let height_dip = (viewport_height_pixels / scale).max(0.0);

    const DETAILS_MIN_WIDTH_DIP: f32 = 280.0;
    const DETAILS_MAX_WIDTH_DIP: f32 = 320.0;
    const DETAILS_WIDTH_FRACTION: f32 = 0.25;
    const COLLAPSED_WIDTH_DIP: f32 = 36.0;
    const MINIMUM_SINGLE_PANE_WORKSPACE_DIP: f32 = 420.0;
    const MINIMUM_DUAL_PANE_WORKSPACE_DIP: f32 = 720.0;
    const MINIMUM_RAIL_WORKSPACE_DIP: f32 = 160.0;

    let mut result = DetailsLayout {
        viewport_width_dip: width_dip,
        viewport_height_dip: height_dip,
        pane_visible: details_pane_visible,
        ..Default::default()
    };

    let preferred_details_width =
        (width_dip * DETAILS_WIDTH_FRACTION).clamp(DETAILS_MIN_WIDTH_DIP, DETAILS_MAX_WIDTH_DIP);
    let minimum_workspace_width = if dual_pane {
        MINIMUM_DUAL_PANE_WORKSPACE_DIP
    } else {
        MINIMUM_SINGLE_PANE_WORKSPACE_DIP
    };

    let mut reserved_width = 0.0;
    if details_pane_visible && width_dip >= preferred_details_width + minimum_workspace_width {
        reserved_width = preferred_details_width;
        result.presentation = DetailsPresentation::Full;
    } else if details_pane_visible && width_dip > COLLAPSED_WIDTH_DIP + MINIMUM_RAIL_WORKSPACE_DIP {
        reserved_width = COLLAPSED_WIDTH_DIP;
        result.pane_collapsed = true;
        result.presentation = DetailsPresentation::DisclosureRail;
    }

    result.available_column_width_dip = (width_dip - reserved_width).max(0.0);
    result.pane_width_dip = if dual_pane {
        result.available_column_width_dip / 2.0
    } else {
        result.available_column_width_dip
    };
    result.column_clip_rect = DetailsLayoutRect {
        left: 0.0,
        top: 0.0,
        right: result.available_column_width_dip,
        bottom: height_dip,
    };
    if reserved_width > 0.0 {
        result.details_rect = DetailsLayoutRect {
            left: result.available_column_width_dip,
            top: 0.0,
            right: width_dip,
            bottom: height_dip,
        };
    }
    result
}
