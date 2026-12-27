//! Search panel keyboard focus order (`SearchTabOrder.h`).

use super::window_probe::{WindowId, WindowProbe};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchFocusTarget {
    #[default]
    None = 0,
    QueryEdit,
    FiltersToggle,
    ScopeCombo,
    SortCombo,
    SortDirection,
    ClearHistory,
    ResultList,
}

#[must_use]
pub const fn next_search_focus_target(
    current: SearchFocusTarget,
    filters_expanded: bool,
) -> SearchFocusTarget {
    if matches!(current, SearchFocusTarget::None) {
        return SearchFocusTarget::QueryEdit;
    }
    if !filters_expanded {
        return match current {
            SearchFocusTarget::QueryEdit => SearchFocusTarget::FiltersToggle,
            SearchFocusTarget::FiltersToggle => SearchFocusTarget::ResultList,
            _ => SearchFocusTarget::QueryEdit,
        };
    }
    match current {
        SearchFocusTarget::None | SearchFocusTarget::QueryEdit => SearchFocusTarget::FiltersToggle,
        SearchFocusTarget::FiltersToggle => SearchFocusTarget::ScopeCombo,
        SearchFocusTarget::ScopeCombo => SearchFocusTarget::SortCombo,
        SearchFocusTarget::SortCombo => SearchFocusTarget::SortDirection,
        SearchFocusTarget::SortDirection => SearchFocusTarget::ClearHistory,
        SearchFocusTarget::ClearHistory => SearchFocusTarget::ResultList,
        SearchFocusTarget::ResultList => SearchFocusTarget::QueryEdit,
    }
}

#[must_use]
pub const fn previous_search_focus_target(
    current: SearchFocusTarget,
    filters_expanded: bool,
) -> SearchFocusTarget {
    if !filters_expanded {
        return match current {
            SearchFocusTarget::QueryEdit => SearchFocusTarget::ResultList,
            SearchFocusTarget::FiltersToggle => SearchFocusTarget::QueryEdit,
            _ => SearchFocusTarget::FiltersToggle,
        };
    }
    match current {
        SearchFocusTarget::None | SearchFocusTarget::QueryEdit => SearchFocusTarget::ResultList,
        SearchFocusTarget::FiltersToggle => SearchFocusTarget::QueryEdit,
        SearchFocusTarget::ScopeCombo => SearchFocusTarget::FiltersToggle,
        SearchFocusTarget::SortCombo => SearchFocusTarget::ScopeCombo,
        SearchFocusTarget::SortDirection => SearchFocusTarget::SortCombo,
        SearchFocusTarget::ClearHistory => SearchFocusTarget::SortDirection,
        SearchFocusTarget::ResultList => SearchFocusTarget::ClearHistory,
    }
}

/// Resolves a `SearchFocusTarget` into a live, visible, enabled `WindowId`.
#[must_use]
pub fn resolve_search_focus_window<P, F>(
    probe: &P,
    target: SearchFocusTarget,
    mut window_for_target: F,
) -> Option<WindowId>
where
    P: WindowProbe,
    F: FnMut(SearchFocusTarget) -> WindowId,
{
    let id = window_for_target(target);
    if !id.is_null() && probe.is_valid(id) && probe.is_visible(id) && probe.is_enabled(id) {
        Some(id)
    } else {
        None
    }
}
