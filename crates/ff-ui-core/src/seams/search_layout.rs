//! Responsive Search surface geometry (`SearchLayout.h`).

use super::shell_layout::ShellLayoutRect;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SearchSurfaceLayout {
    pub query: ShellLayoutRect,
    pub scope: ShellLayoutRect,
    pub sort: ShellLayoutRect,
    pub direction: ShellLayoutRect,
    pub status: ShellLayoutRect,
    pub clear_history: ShellLayoutRect,
    pub list: ShellLayoutRect,
    pub compact: bool,
}

#[must_use]
pub fn compute_search_surface_layout(surface_rect: &ShellLayoutRect) -> SearchSurfaceLayout {
    let mut result = SearchSurfaceLayout::default();
    const INSET: f32 = 12.0;
    const GAP: f32 = 8.0;
    const CONTROL_HEIGHT: f32 = 32.0;
    const DIRECTION_HEIGHT: f32 = 32.0;
    const SINGLE_ROW_MINIMUM_WIDTH: f32 = 698.0;
    const SCOPE_WIDTH: f32 = 210.0;
    const SORT_WIDTH: f32 = 126.0;
    const DIRECTION_WIDTH: f32 = 146.0;

    let width = surface_rect.width();
    let left = surface_rect.left + INSET;
    let right = (surface_rect.right - INSET).max(left);
    if width >= SINGLE_ROW_MINIMUM_WIDTH {
        let direction_left = right - DIRECTION_WIDTH;
        let sort_left = direction_left - GAP - SORT_WIDTH;
        let scope_left = sort_left - GAP - SCOPE_WIDTH;
        let query_right = scope_left - GAP;
        result.query = ShellLayoutRect::new(
            left,
            surface_rect.top,
            query_right.max(left),
            surface_rect.top + CONTROL_HEIGHT,
        );
        result.scope = ShellLayoutRect::new(
            scope_left,
            surface_rect.top,
            scope_left + SCOPE_WIDTH,
            surface_rect.top + CONTROL_HEIGHT,
        );
        result.sort = ShellLayoutRect::new(
            sort_left,
            surface_rect.top,
            sort_left + SORT_WIDTH,
            surface_rect.top + CONTROL_HEIGHT,
        );
        result.direction = ShellLayoutRect::new(
            direction_left,
            surface_rect.top,
            direction_left + DIRECTION_WIDTH,
            surface_rect.top + DIRECTION_HEIGHT,
        );
        result.status = ShellLayoutRect::new(
            left,
            surface_rect.top + 40.0,
            (surface_rect.right - 150.0).max(left),
            surface_rect.top + 64.0,
        );
        result.clear_history = ShellLayoutRect::new(
            (surface_rect.right - 126.0).max(left),
            surface_rect.top + 36.0,
            surface_rect.right - INSET,
            surface_rect.top + 62.0,
        );
        result.list = ShellLayoutRect::new(
            left,
            surface_rect.top + 82.0,
            right,
            (surface_rect.bottom - 12.0).max(surface_rect.top + 82.0),
        );
        return result;
    }

    result.compact = true;
    let control_width = (right - left).max(0.0);
    let row_top = surface_rect.top;
    const STACK_STEP: f32 = CONTROL_HEIGHT + GAP;
    result.query = ShellLayoutRect::new(
        left,
        row_top,
        left + control_width,
        row_top + CONTROL_HEIGHT,
    );
    result.scope = ShellLayoutRect::new(
        left,
        row_top + STACK_STEP,
        left + control_width,
        row_top + STACK_STEP + CONTROL_HEIGHT,
    );
    result.sort = ShellLayoutRect::new(
        left,
        row_top + 2.0 * STACK_STEP,
        left + control_width,
        row_top + 2.0 * STACK_STEP + CONTROL_HEIGHT,
    );
    result.direction = ShellLayoutRect::new(
        left,
        row_top + 3.0 * STACK_STEP,
        left + control_width,
        row_top + 3.0 * STACK_STEP + DIRECTION_HEIGHT,
    );
    let clear_left = (surface_rect.right - INSET - 114.0).max(left);
    result.status = ShellLayoutRect::new(
        left,
        row_top + 4.0 * STACK_STEP,
        (clear_left - GAP).max(left),
        row_top + 4.0 * STACK_STEP + 24.0,
    );
    result.clear_history = ShellLayoutRect::new(
        clear_left,
        row_top + 4.0 * STACK_STEP - 4.0,
        (surface_rect.right - INSET).max(clear_left),
        row_top + 4.0 * STACK_STEP + 22.0,
    );
    result.list = ShellLayoutRect::new(
        left,
        row_top + 5.0 * STACK_STEP,
        right,
        (surface_rect.bottom - INSET).max(row_top + 5.0 * STACK_STEP),
    );
    result
}
