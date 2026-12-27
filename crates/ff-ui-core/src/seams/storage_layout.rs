//! Responsive Storage Analysis surface layout (`StorageLayout.h`).

use super::shell_layout::ShellLayoutRect;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StorageSurfaceLayout {
    pub buttons: [ShellLayoutRect; 8],
    pub category_filter: ShellLayoutRect,
    pub status: ShellLayoutRect,
    pub list: ShellLayoutRect,
    pub overview: ShellLayoutRect,
    pub view_label: ShellLayoutRect,
    pub view_selector: ShellLayoutRect,
    pub compact_modes: bool,
    pub button_rows: usize,
}

#[must_use]
pub const fn storage_status_rect(layout: &StorageSurfaceLayout, treemap: bool) -> ShellLayoutRect {
    if treemap {
        ShellLayoutRect::new(
            layout.category_filter.left,
            layout.status.top,
            layout.status.right,
            layout.status.bottom,
        )
    } else {
        layout.status
    }
}

#[must_use]
pub fn compute_storage_surface_layout(surface_rect: &ShellLayoutRect) -> StorageSurfaceLayout {
    let mut result = StorageSurfaceLayout::default();
    const BUTTON_WIDTHS: [f32; 8] = [80.0, 80.0, 100.0, 110.0, 120.0, 110.0, 110.0, 90.0];
    const LEFT_INSET: f32 = 12.0;
    const RIGHT_INSET: f32 = 12.0;
    const GAP: f32 = 8.0;
    const BUTTON_HEIGHT: f32 = 32.0;
    const LABEL_FIT_BUTTON_WIDTH: f32 = 118.0;
    const CATEGORY_STATUS_GAP: f32 = 4.0;
    const MINIMUM_STATUS_WIDTH: f32 = 100.0;
    const FULL_TOOLBAR_WIDTH: f32 = 1104.0;

    let width = surface_rect.width();
    let inner_width = (width - LEFT_INSET - RIGHT_INSET).max(0.0);
    let top = surface_rect.top;
    let left = surface_rect.left + LEFT_INSET;
    let full_toolbar = width >= FULL_TOOLBAR_WIDTH;

    result.compact_modes = inner_width < 370.0;
    if result.compact_modes {
        let navigation_gap = GAP.min(inner_width);
        let half_width = (inner_width - navigation_gap) / 2.0;
        result.buttons[0] = ShellLayoutRect::new(left, top, left + half_width, top + BUTTON_HEIGHT);
        result.buttons[1] = ShellLayoutRect::new(
            left + half_width + navigation_gap,
            top,
            left + inner_width,
            top + BUTTON_HEIGHT,
        );
        result.button_rows = 1;
        let view_top = top + BUTTON_HEIGHT + GAP;
        result.view_label = ShellLayoutRect::new(
            left,
            view_top,
            (left + 40.0).min(left + inner_width),
            view_top + BUTTON_HEIGHT,
        );
        result.view_selector = ShellLayoutRect::new(
            (result.view_label.right + GAP).min(left + inner_width),
            view_top,
            left + inner_width,
            view_top + BUTTON_HEIGHT,
        );
        let category_top = view_top + BUTTON_HEIGHT + GAP;
        result.category_filter = ShellLayoutRect::new(
            left,
            category_top,
            left + inner_width,
            category_top + BUTTON_HEIGHT,
        );
        result.status = ShellLayoutRect::new(
            left,
            result.category_filter.bottom + GAP,
            left + inner_width,
            result.category_filter.bottom + GAP + 20.0,
        );
    } else if full_toolbar {
        const BUTTON_LEFTS: [f32; 8] = [12.0, 96.0, 180.0, 284.0, 398.0, 522.0, 636.0, 750.0];
        for (index, &w) in BUTTON_WIDTHS.iter().enumerate() {
            let button_left = surface_rect.left + BUTTON_LEFTS[index];
            result.buttons[index] =
                ShellLayoutRect::new(button_left, top, button_left + w, top + BUTTON_HEIGHT);
        }
        result.button_rows = 1;

        let category_left = surface_rect.left + 844.0;
        let max_status_width =
            (surface_rect.right - RIGHT_INSET - category_left - CATEGORY_STATUS_GAP - 140.0)
                .max(MINIMUM_STATUS_WIDTH);
        let status_width = max_status_width.min(280.0);
        let status_left = surface_rect.right - RIGHT_INSET - status_width;
        result.category_filter = ShellLayoutRect::new(
            category_left,
            top,
            status_left - CATEGORY_STATUS_GAP,
            top + BUTTON_HEIGHT,
        );
        result.status = ShellLayoutRect::new(
            status_left,
            top + 4.0,
            surface_rect.right - RIGHT_INSET,
            top + 24.0,
        );
    } else {
        let columns = (((inner_width + GAP) / (LABEL_FIT_BUTTON_WIDTH + GAP)) as usize).clamp(1, 8);
        let button_width = ((inner_width - (columns - 1) as f32 * GAP) / columns as f32).max(0.0);
        result.button_rows = BUTTON_WIDTHS.len().div_ceil(columns);
        for index in 0..BUTTON_WIDTHS.len() {
            let row = index / columns;
            let column = index % columns;
            let button_left = left + (column as f32) * (button_width + GAP);
            let button_top = top + (row as f32) * (BUTTON_HEIGHT + GAP);
            result.buttons[index] = ShellLayoutRect::new(
                button_left,
                button_top,
                button_left + button_width,
                button_top + BUTTON_HEIGHT,
            );
        }
        let secondary_top = top + (result.button_rows as f32) * (BUTTON_HEIGHT + GAP);
        result.category_filter = ShellLayoutRect::new(
            left,
            secondary_top,
            left + inner_width,
            secondary_top + BUTTON_HEIGHT,
        );
        result.status = ShellLayoutRect::new(
            left,
            result.category_filter.bottom + GAP,
            left + inner_width,
            result.category_filter.bottom + GAP + 20.0,
        );
    }

    let list_top = result.category_filter.bottom.max(result.status.bottom) + 8.0;
    let list_left = surface_rect.left + LEFT_INSET;
    let list_right = (surface_rect.right - RIGHT_INSET).max(list_left);
    let list_bottom = (surface_rect.bottom - 12.0).max(list_top);
    result.list = ShellLayoutRect::new(list_left, list_top, list_right, list_bottom);
    result.overview = result.list;
    result
}
