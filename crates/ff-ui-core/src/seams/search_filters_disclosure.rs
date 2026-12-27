//! Search Filters disclosure identity & expand/collapse state (`SearchFiltersDisclosure.h`).

pub const K_SEARCH_FILTERS_AUTOMATION_ID: &str = "Search.Filters";
pub const K_SEARCH_FILTERS_CONTROL_ID: i32 = 7110;

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchFiltersDisclosureState {
    #[default]
    Collapsed = 0,
    Expanded = 1,
}

#[must_use]
pub const fn to_search_filters_disclosure_state(expanded: bool) -> SearchFiltersDisclosureState {
    if expanded {
        SearchFiltersDisclosureState::Expanded
    } else {
        SearchFiltersDisclosureState::Collapsed
    }
}

#[must_use]
pub const fn search_button_automation_id(control_id: i32) -> Option<&'static str> {
    if control_id == K_SEARCH_FILTERS_CONTROL_ID {
        Some(K_SEARCH_FILTERS_AUTOMATION_ID)
    } else {
        None
    }
}
