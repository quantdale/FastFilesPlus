//! Pure headless layout seam for the Home surface (`HomeLayout.h`).

use super::responsive_layout::{UiResponsiveState, classify_content_width};

pub const K_HOME_MARGIN: f32 = 16.0;
pub const K_HOME_SPACE_S: f32 = 8.0;
pub const K_HOME_SPACE_M: f32 = 16.0;
pub const K_HOME_SECTION_GAP: f32 = 24.0;
pub const K_HOME_RADIUS_SMALL: f32 = 6.0;
pub const K_HOME_RADIUS_MEDIUM: f32 = 8.0;
pub const K_HOME_HEADER_HEIGHT: f32 = 44.0;
pub const K_HOME_ROW_HEIGHT: f32 = 52.0;
pub const K_HOME_CARD_HEIGHT: f32 = 56.0;
pub const K_HOME_SINGLE_ROW_HEIGHT: f32 = 40.0;
pub const K_HOME_MAX_CONTENT_WIDTH: f32 = 960.0;
pub const K_HOME_NARROW_MAX_WIDTH: f32 = 480.0;
pub const K_HOME_WIDE_MIN_WIDTH: f32 = 1100.0;
pub const K_HOME_MIN_COLUMN_WIDTH: f32 = 220.0;
pub const K_HOME_MAX_ITEMS: usize = 200;
pub const K_HOME_ACTION_COUNT: usize = 5;

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeSectionKind {
    #[default]
    Pinned = 0,
    RecentFolders = 1,
    RecentSearches = 2,
    CommonLocations = 3,
    QuickActions = 4,
}

#[must_use]
pub const fn home_section_item_height(kind: HomeSectionKind, column_count: usize) -> f32 {
    let two_line = matches!(
        kind,
        HomeSectionKind::Pinned | HomeSectionKind::RecentFolders
    );
    if !two_line {
        return K_HOME_SINGLE_ROW_HEIGHT;
    }
    if column_count == 2 {
        K_HOME_CARD_HEIGHT
    } else {
        K_HOME_ROW_HEIGHT
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HomeLayoutInput {
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub pinned_count: usize,
    pub recent_folder_count: usize,
    pub recent_search_count: usize,
    pub known_folder_count: usize,
    pub show_actions: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HomeItemLayout {
    pub section_index: i32,
    pub index_in_section: usize,
    pub global_index: usize,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub radius: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HomeSectionLayout {
    pub section_index: i32,
    pub item_start: usize,
    pub item_count: usize,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub header_x: f32,
    pub header_y: f32,
    pub header_width: f32,
    pub header_height: f32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HomeLayoutResult {
    pub content_x: f32,
    pub content_y: f32,
    pub content_width: f32,
    pub content_height: f32,
    pub column_count: usize,
    pub responsive_state: UiResponsiveState,
    pub sections: Vec<HomeSectionLayout>,
    pub items: Vec<HomeItemLayout>,
    pub total_item_count: usize,
}

#[must_use]
pub fn compute_home_layout(input: &HomeLayoutInput) -> HomeLayoutResult {
    let mut result = HomeLayoutResult::default();
    let viewport_width = input.viewport_width.max(0.0);

    let mut content_width = if viewport_width >= K_HOME_WIDE_MIN_WIDTH {
        (viewport_width - 2.0 * K_HOME_MARGIN).min(K_HOME_MAX_CONTENT_WIDTH)
    } else {
        viewport_width - 2.0 * K_HOME_MARGIN
    };
    content_width = content_width.max(0.0);

    let content_x = K_HOME_MARGIN;
    let content_y = K_HOME_MARGIN;

    let column_count = if viewport_width < K_HOME_NARROW_MAX_WIDTH {
        1
    } else if content_width >= 2.0 * K_HOME_MIN_COLUMN_WIDTH + K_HOME_SPACE_S {
        2
    } else {
        1
    };

    result.content_x = content_x;
    result.content_y = content_y;
    result.content_width = content_width;
    result.column_count = column_count;
    result.responsive_state = classify_content_width(content_width, false);

    let mut defs = [
        (
            HomeSectionKind::Pinned,
            input.pinned_count.min(K_HOME_MAX_ITEMS),
        ),
        (
            HomeSectionKind::RecentFolders,
            input.recent_folder_count.min(K_HOME_MAX_ITEMS),
        ),
        (
            HomeSectionKind::RecentSearches,
            input.recent_search_count.min(K_HOME_MAX_ITEMS),
        ),
        (
            HomeSectionKind::CommonLocations,
            input.known_folder_count.min(K_HOME_MAX_ITEMS),
        ),
        (
            HomeSectionKind::QuickActions,
            if input.show_actions {
                K_HOME_ACTION_COUNT
            } else {
                0
            },
        ),
    ];

    let mut budget = K_HOME_MAX_ITEMS;
    for (_, count) in &mut defs {
        let allotted = (*count).min(budget);
        *count = allotted;
        budget -= allotted;
    }

    let col_gap = K_HOME_SPACE_S;
    let col_width = if column_count == 1 {
        content_width
    } else {
        (content_width - col_gap) / 2.0
    };

    let mut current_y = content_y;
    let mut content_bottom = content_y;
    let mut global_index = 0usize;

    for (kind, count) in defs {
        if count == 0 {
            continue;
        }
        let section_index = kind as i32;
        let item_start = result.items.len();
        let items_top = current_y + K_HOME_HEADER_HEIGHT;
        let item_height = home_section_item_height(kind, column_count);

        for i in 0..count {
            let col = i % column_count;
            let row = i / column_count;
            result.items.push(HomeItemLayout {
                section_index,
                index_in_section: i,
                global_index,
                x: content_x + (col as f32) * (col_width + col_gap),
                y: items_top + (row as f32) * (item_height + K_HOME_SPACE_S),
                width: col_width,
                height: item_height,
                radius: if column_count == 2 {
                    K_HOME_RADIUS_MEDIUM
                } else {
                    K_HOME_RADIUS_SMALL
                },
            });
            global_index += 1;
        }

        let row_count = count.div_ceil(column_count);
        let items_bottom = items_top
            + (row_count as f32) * item_height
            + (row_count.saturating_sub(1) as f32) * K_HOME_SPACE_S;

        result.sections.push(HomeSectionLayout {
            section_index,
            item_start,
            item_count: count,
            x: content_x,
            y: current_y,
            width: content_width,
            height: items_bottom - current_y,
            header_x: content_x,
            header_y: current_y,
            header_width: content_width,
            header_height: K_HOME_HEADER_HEIGHT,
        });

        current_y = items_bottom + K_HOME_SECTION_GAP;
        content_bottom = items_bottom;
    }

    result.total_item_count = global_index;
    result.content_height = (content_bottom - content_y).max(0.0);
    result
}
