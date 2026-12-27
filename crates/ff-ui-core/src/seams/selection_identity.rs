//! Refresh-safe selection identity with anti-downgrade guard (`SelectionIdentity.h`).

use std::collections::BTreeSet;

use ff_protocol::windows_path::windows_path_equal;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelectionIdentity {
    pub path: String,
    pub volume_row_id: i64,
    pub file_id_low: u64,
    pub file_id_high: u64,
    pub has_stable_file_id: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelectionIndexState {
    pub selected_indices: BTreeSet<usize>,
    pub selection_anchor: Option<usize>,
    pub focus_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelectionIdentityState {
    pub selected: Vec<SelectionIdentity>,
    pub anchor: Option<SelectionIdentity>,
    pub focus: Option<SelectionIdentity>,
}

#[must_use]
pub fn normalize_selection_path(path: &str) -> String {
    let mut normalized = path.replace('/', "\\");
    loop {
        let bytes = normalized.as_bytes();
        let is_drive_root = bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\';
        if normalized.len() > 1 && normalized.ends_with('\\') && !is_drive_root {
            normalized.pop();
        } else {
            break;
        }
    }
    normalized
}

#[must_use]
pub fn same_selection_path(left: &str, right: &str) -> bool {
    let nl = normalize_selection_path(left);
    let nr = normalize_selection_path(right);
    nl.len() == nr.len() && windows_path_equal(&nl, &nr)
}

#[must_use]
pub fn same_selection_identity(left: &SelectionIdentity, right: &SelectionIdentity) -> bool {
    if left.has_stable_file_id && right.has_stable_file_id {
        return left.volume_row_id == right.volume_row_id
            && left.file_id_low == right.file_id_low
            && left.file_id_high == right.file_id_high;
    }
    // Anti-downgrade guard: never match across indexed <-> degraded transitions.
    if left.has_stable_file_id || right.has_stable_file_id {
        return false;
    }
    same_selection_path(&left.path, &right.path)
}

#[must_use]
pub fn make_selection_identity(
    parent_path: &str,
    name: &str,
    volume_row_id: i64,
    file_id_low: u64,
    file_id_high: u64,
) -> SelectionIdentity {
    let mut path = parent_path.to_owned();
    if !path.is_empty() && !path.ends_with('\\') && !path.ends_with('/') {
        path.push('\\');
    }
    path.push_str(name);
    SelectionIdentity {
        path: normalize_selection_path(&path),
        volume_row_id,
        file_id_low,
        file_id_high,
        has_stable_file_id: volume_row_id != 0 && (file_id_low != 0 || file_id_high != 0),
    }
}

#[must_use]
pub fn capture_selection_identity_state(
    items: &[SelectionIdentity],
    state: &SelectionIndexState,
) -> SelectionIdentityState {
    let mut result = SelectionIdentityState {
        selected: Vec::with_capacity(state.selected_indices.len()),
        anchor: None,
        focus: None,
    };
    for &index in &state.selected_indices {
        if let Some(item) = items.get(index) {
            result.selected.push(item.clone());
        }
    }
    if let Some(anchor) = state.selection_anchor
        && let Some(item) = items.get(anchor)
    {
        result.anchor = Some(item.clone());
    }
    if let Some(focus) = state.focus_index
        && let Some(item) = items.get(focus)
    {
        result.focus = Some(item.clone());
    }
    result
}

#[must_use]
pub fn find_selection_identity(
    items: &[SelectionIdentity],
    target: &SelectionIdentity,
) -> Option<usize> {
    items
        .iter()
        .position(|item| same_selection_identity(item, target))
}

#[must_use]
pub fn restore_selection_index_state(
    items: &[SelectionIdentity],
    state: &SelectionIdentityState,
) -> SelectionIndexState {
    let mut result = SelectionIndexState::default();
    for selected in &state.selected {
        if let Some(index) = find_selection_identity(items, selected) {
            result.selected_indices.insert(index);
        }
    }
    if let Some(anchor) = &state.anchor {
        result.selection_anchor = find_selection_identity(items, anchor);
    }
    if let Some(focus) = &state.focus {
        result.focus_index = find_selection_identity(items, focus);
    }
    result
}
