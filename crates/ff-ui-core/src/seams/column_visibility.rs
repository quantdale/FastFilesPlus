//! Column reveal scroll offset helper (`ColumnVisibility.h`).

#[must_use]
pub fn column_reveal_scroll_offset(
    column_index: isize,
    column_width: f32,
    content_width: f32,
    viewport_width: f32,
    current_scroll: f32,
) -> f32 {
    if viewport_width <= 0.0 || column_width <= 0.0 || column_index < 0 {
        return current_scroll;
    }
    let maximum = (content_width - viewport_width).max(0.0);
    let mut target = current_scroll.clamp(0.0, maximum);
    let left = column_index as f32 * column_width;
    if column_width >= viewport_width || left < target {
        target = left;
    } else if left + column_width > target + viewport_width {
        target = left + column_width - viewport_width;
    }
    target.clamp(0.0, maximum)
}
