//! Search result row context layout (`SearchRowLayout.h`).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SearchContextLayout {
    pub location_left: i32,
    pub location_right: i32,
    pub metadata_left: i32,
    pub metadata_right: i32,
}

#[must_use]
pub fn compute_search_context_layout(
    text_left: i32,
    row_right: i32,
    padding: i32,
    gap: i32,
    metadata_width: i32,
) -> SearchContextLayout {
    let right = text_left.max(row_right - padding.max(0));
    let available = right - text_left;
    let cap = ((i64::from(available) * 45) / 100) as i32;
    let width = metadata_width.max(0).min(cap);
    let metadata_left = right - width;
    let location_right = text_left.max(metadata_left - gap.max(0));
    SearchContextLayout {
        location_left: text_left,
        location_right,
        metadata_left,
        metadata_right: right,
    }
}
