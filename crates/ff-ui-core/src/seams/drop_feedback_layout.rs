//! Headless geometry seam for drag-drop target feedback (`DropFeedbackLayout.h`).

use super::shell_layout::MainShellLayout;

pub const K_DROP_FEEDBACK_VIEWPORT_INSET: f32 = 4.0;
pub const K_DROP_FEEDBACK_PANE_HALF_STRIP: f32 = 1.5;
pub const K_DROP_FEEDBACK_OUTLINE_INSET: f32 = 1.0;
pub const K_DROP_FEEDBACK_OUTLINE_STROKE: f32 = 2.0;
pub const K_DROP_FEEDBACK_OUTLINE_RADIUS: f32 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DropFeedbackKind {
    #[default]
    None,
    PaneSplitStrip,
    ViewportOutline,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DropFeedbackGeometry {
    pub kind: DropFeedbackKind,
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub corner_radius: f32,
    pub stroke_width: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DropFeedbackInput {
    pub shell_layout: MainShellLayout,
    pub drop_x_dip: f32,
    pub active_pane_count: usize,
    pub active: bool,
    pub valid: bool,
}

#[must_use]
pub fn compute_drop_feedback_geometry(input: &DropFeedbackInput) -> DropFeedbackGeometry {
    if !input.active || !input.valid {
        return DropFeedbackGeometry::default();
    }
    let layout = &input.shell_layout;
    let viewport_width = layout.details.available_column_width_dip;
    if viewport_width <= 0.0 || !viewport_width.is_finite() {
        return DropFeedbackGeometry::default();
    }
    let top = layout.column_viewport_rect.top + K_DROP_FEEDBACK_VIEWPORT_INSET;
    let bottom = layout.column_viewport_rect.bottom - K_DROP_FEEDBACK_VIEWPORT_INSET;
    if bottom < top {
        return DropFeedbackGeometry::default();
    }

    if input.active_pane_count >= 2 {
        let split_x = layout.content_rect.left
            + if input.drop_x_dip < viewport_width / 2.0 {
                viewport_width / 2.0
            } else {
                viewport_width
            };
        return DropFeedbackGeometry {
            kind: DropFeedbackKind::PaneSplitStrip,
            left: split_x - K_DROP_FEEDBACK_PANE_HALF_STRIP,
            top,
            right: split_x + K_DROP_FEEDBACK_PANE_HALF_STRIP,
            bottom,
            corner_radius: 0.0,
            stroke_width: 0.0,
        };
    }

    DropFeedbackGeometry {
        kind: DropFeedbackKind::ViewportOutline,
        left: layout.column_viewport_rect.left + K_DROP_FEEDBACK_OUTLINE_INSET,
        top,
        right: layout.column_viewport_rect.right - K_DROP_FEEDBACK_OUTLINE_INSET,
        bottom,
        corner_radius: K_DROP_FEEDBACK_OUTLINE_RADIUS,
        stroke_width: K_DROP_FEEDBACK_OUTLINE_STROKE,
    }
}
