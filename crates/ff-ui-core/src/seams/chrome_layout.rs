//! Responsive policy for the top navigation chrome (`ChromeLayout.h`).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChromeWidthClass {
    Narrow,
    #[default]
    Normal,
    Wide,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ChromeRect {
    pub left: f32,
    pub top: f32,
    pub size: f32,
    pub height: f32,
}

impl ChromeRect {
    #[must_use]
    pub const fn square(left: f32, top: f32, size: f32) -> Self {
        Self {
            left,
            top,
            size,
            height: 0.0,
        }
    }

    #[must_use]
    pub const fn rect(left: f32, top: f32, width: f32, height: f32) -> Self {
        Self {
            left,
            top,
            size: width,
            height,
        }
    }

    #[must_use]
    pub const fn right(&self) -> f32 {
        self.left + self.size
    }

    #[must_use]
    pub const fn bottom(&self) -> f32 {
        self.top + self.effective_height()
    }

    #[must_use]
    pub const fn width(&self) -> f32 {
        self.size
    }

    #[must_use]
    pub const fn effective_height(&self) -> f32 {
        if self.height > 0.0 {
            self.height
        } else {
            self.size
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ChromeTabsLayout {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub height: f32,
    pub gap: f32,
    pub min_width: f32,
    pub max_width: f32,
    pub width: f32,
    pub overflow: bool,
    pub overflow_button: ChromeRect,
    pub visible_first: usize,
    pub visible_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ChromeBand {
    pub top: f32,
    pub bottom: f32,
}

impl ChromeBand {
    #[must_use]
    pub const fn height(&self) -> f32 {
        self.bottom - self.top
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ChromeLayout {
    pub width_class: ChromeWidthClass,
    pub chrome_height: f32,
    pub tabs: ChromeTabsLayout,
    pub settings: ChromeRect,
    pub new_tab: ChromeRect,
    pub back: ChromeRect,
    pub forward: ChromeRect,
    pub up: ChromeRect,
    pub refresh: ChromeRect,
    pub view_columns: ChromeRect,
    pub view_details: ChromeRect,
    pub view_grid: ChromeRect,
    pub sort_menu: ChromeRect,
    pub new_folder: ChromeRect,
    pub dual_pane: ChromeRect,
    pub details_pane: ChromeRect,
    pub show_toolbar_actions: bool,
    pub address_left: f32,
    pub address_right: f32,
    pub search_collapsed: bool,
    pub search: ChromeRect,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ChromeLocationRow {
    pub field: ChromeRect,
    pub error: ChromeRect,
    pub has_error: bool,
}

#[must_use]
pub const fn classify_chrome_width(width_dip: f32) -> ChromeWidthClass {
    if width_dip < 760.0 {
        ChromeWidthClass::Narrow
    } else if width_dip < 1180.0 {
        ChromeWidthClass::Normal
    } else {
        ChromeWidthClass::Wide
    }
}

#[must_use]
pub const fn chrome_location_band(layout: &ChromeLayout) -> ChromeBand {
    let top = layout.search.top;
    ChromeBand {
        top,
        bottom: top + layout.search.effective_height(),
    }
}

#[must_use]
pub fn compute_chrome_location_row(
    layout: &ChromeLayout,
    error_width_dip: f32,
) -> ChromeLocationRow {
    let band = chrome_location_band(layout);
    let total = (layout.address_right - layout.address_left).max(0.0);
    let error_width = error_width_dip.clamp(0.0, total * 0.5);
    let has_error = error_width > 0.0;
    let field = ChromeRect::rect(
        layout.address_left,
        band.top,
        (total - error_width).max(0.0),
        band.height(),
    );
    let error = if has_error {
        ChromeRect::rect(
            layout.address_right - error_width,
            band.top,
            error_width,
            band.height(),
        )
    } else {
        ChromeRect::default()
    };
    ChromeLocationRow {
        field,
        error,
        has_error,
    }
}

#[must_use]
pub fn compute_chrome_layout(
    client_width_dip: f32,
    tab_count: usize,
    active_tab_index: usize,
) -> ChromeLayout {
    const CHROME_HEIGHT: f32 = 72.0;
    const ROW_TOP: f32 = 4.0;
    const ROW_HEIGHT: f32 = 32.0;
    const TOOLBAR_TOP: f32 = 40.0;
    const EDGE: f32 = 4.0;
    const COMMAND_SIZE: f32 = 32.0;
    const COMMAND_GAP: f32 = 4.0;
    const ADDRESS_GAP: f32 = 8.0;
    const TAB_MIN_WIDTH: f32 = 96.0;
    const TAB_MAX_WIDTH: f32 = 220.0;
    const TAB_GAP: f32 = 4.0;
    const OVERFLOW_WIDTH: f32 = 30.0;

    let mut layout = ChromeLayout {
        chrome_height: CHROME_HEIGHT,
        ..Default::default()
    };
    let width = client_width_dip.max(0.0);
    layout.width_class = classify_chrome_width(width);

    layout.new_tab = ChromeRect::square(width - EDGE - COMMAND_SIZE, ROW_TOP, COMMAND_SIZE);
    layout.settings = ChromeRect::square(
        layout.new_tab.left - COMMAND_GAP - COMMAND_SIZE,
        ROW_TOP,
        COMMAND_SIZE,
    );

    let tabs = &mut layout.tabs;
    tabs.left = EDGE;
    tabs.right = (layout.settings.left - ADDRESS_GAP).max(tabs.left);
    tabs.top = ROW_TOP;
    tabs.height = ROW_HEIGHT;
    tabs.gap = TAB_GAP;
    tabs.min_width = TAB_MIN_WIDTH;
    tabs.max_width = TAB_MAX_WIDTH;
    tabs.overflow_button = ChromeRect::square(0.0, ROW_TOP, 0.0);
    tabs.visible_count = tab_count;
    if tab_count > 0 {
        let strip_width = (tabs.right - tabs.left).max(0.0);
        let ideal = (strip_width - TAB_GAP * (tab_count - 1) as f32) / tab_count as f32;
        tabs.width = ideal.clamp(TAB_MIN_WIDTH, TAB_MAX_WIDTH);
        let total = tabs.width * tab_count as f32 + TAB_GAP * (tab_count - 1) as f32;
        if total > strip_width + 0.01 {
            let window_width = (strip_width - OVERFLOW_WIDTH - TAB_GAP).max(0.0);
            let capacity = (((window_width + TAB_GAP) / (TAB_MIN_WIDTH + TAB_GAP)) as usize).max(1);
            let visible = tab_count.min(capacity);
            let active = active_tab_index.min(tab_count - 1);
            let centered = active.saturating_sub(visible / 2);
            tabs.visible_first = centered.min(tab_count - visible);
            tabs.visible_count = visible;
            tabs.width = TAB_MIN_WIDTH;
            tabs.overflow = true;
            tabs.overflow_button = ChromeRect::rect(
                tabs.right - OVERFLOW_WIDTH,
                ROW_TOP,
                OVERFLOW_WIDTH,
                ROW_HEIGHT,
            );
        }
    }

    layout.back = ChromeRect::square(EDGE, TOOLBAR_TOP, COMMAND_SIZE);
    layout.forward =
        ChromeRect::square(layout.back.right() + COMMAND_GAP, TOOLBAR_TOP, COMMAND_SIZE);
    layout.up = ChromeRect::square(
        layout.forward.right() + COMMAND_GAP,
        TOOLBAR_TOP,
        COMMAND_SIZE,
    );
    let trailing = width - EDGE;
    let collapsed = layout.width_class == ChromeWidthClass::Narrow;
    layout.search_collapsed = collapsed;
    let search_width = if collapsed {
        COMMAND_SIZE
    } else if layout.width_class == ChromeWidthClass::Wide {
        240.0
    } else {
        200.0
    };
    layout.search = ChromeRect::rect(
        trailing - search_width,
        TOOLBAR_TOP,
        search_width,
        ROW_HEIGHT,
    );

    const TOOL_SIZE: f32 = 28.0;
    const TOOL_TOP: f32 = TOOLBAR_TOP + 2.0;
    const TOOL_GAP: f32 = 2.0;
    const GROUP_GAP: f32 = 6.0;
    let trailing_actions_width = 7.0 * TOOL_SIZE + 4.0 * TOOL_GAP + 2.0 * GROUP_GAP;
    let address_with_refresh_left = layout.up.right() + COMMAND_GAP + TOOL_SIZE + ADDRESS_GAP;
    let address_with_actions_right =
        layout.search.left - ADDRESS_GAP - trailing_actions_width - ADDRESS_GAP;
    if !collapsed && (address_with_actions_right - address_with_refresh_left) >= 200.0 {
        layout.show_toolbar_actions = true;
        layout.refresh = ChromeRect::square(layout.up.right() + COMMAND_GAP, TOOL_TOP, TOOL_SIZE);
        layout.address_left = layout.refresh.right() + ADDRESS_GAP;
        let mut x = layout.search.left - ADDRESS_GAP - trailing_actions_width;
        layout.view_columns = ChromeRect::square(x, TOOL_TOP, TOOL_SIZE);
        x += TOOL_SIZE + TOOL_GAP;
        layout.view_details = ChromeRect::square(x, TOOL_TOP, TOOL_SIZE);
        x += TOOL_SIZE + TOOL_GAP;
        layout.view_grid = ChromeRect::square(x, TOOL_TOP, TOOL_SIZE);
        x += TOOL_SIZE + GROUP_GAP;
        layout.sort_menu = ChromeRect::square(x, TOOL_TOP, TOOL_SIZE);
        x += TOOL_SIZE + TOOL_GAP;
        layout.new_folder = ChromeRect::square(x, TOOL_TOP, TOOL_SIZE);
        x += TOOL_SIZE + GROUP_GAP;
        layout.dual_pane = ChromeRect::square(x, TOOL_TOP, TOOL_SIZE);
        x += TOOL_SIZE + TOOL_GAP;
        layout.details_pane = ChromeRect::square(x, TOOL_TOP, TOOL_SIZE);
        layout.address_right = (layout.view_columns.left - ADDRESS_GAP).max(layout.address_left);
    } else {
        layout.show_toolbar_actions = false;
        layout.address_left = layout.up.right() + ADDRESS_GAP;
        layout.address_right = (layout.search.left - ADDRESS_GAP).max(layout.address_left);
    }
    layout
}
