//! Selection click, range, select-all, and keyboard focus-move model (`SelectionModel.h`).

use std::collections::BTreeSet;

pub fn apply_selection_click(
    selected: &mut BTreeSet<usize>,
    anchor: &mut Option<usize>,
    focus: &mut Option<usize>,
    item_index: usize,
    control: bool,
    shift: bool,
) {
    if shift && let Some(a) = *anchor {
        if !control {
            selected.clear();
        }
        let first = a.min(item_index);
        let last = a.max(item_index);
        for idx in first..=last {
            selected.insert(idx);
        }
        *focus = Some(item_index);
        return;
    }
    if control {
        if !selected.remove(&item_index) {
            selected.insert(item_index);
        }
        // A later Shift+click extends from the row last clicked, as in Explorer.
        *anchor = Some(item_index);
        *focus = Some(item_index);
        return;
    }
    selected.clear();
    selected.insert(item_index);
    *anchor = Some(item_index);
    *focus = Some(item_index);
}

pub fn select_all_items(
    selected: &mut BTreeSet<usize>,
    anchor: &mut Option<usize>,
    focus: &mut Option<usize>,
    item_count: usize,
) {
    selected.clear();
    for idx in 0..item_count {
        selected.insert(idx);
    }
    if item_count > 0 {
        *anchor = Some(0);
        *focus = Some(0);
    } else {
        *anchor = None;
        *focus = None;
    }
}

/// The row that a move of `delta_rows` leads to. Without a focused row, the first step goes to
/// the first or the last row. A move by the whole list (Home and End) always reaches its end.
#[must_use]
pub fn list_focus_target(
    current_focus: Option<usize>,
    item_count: usize,
    delta_rows: isize,
) -> Option<usize> {
    if item_count == 0 {
        return None;
    }
    let last = (item_count - 1) as isize;
    let base = match current_focus {
        Some(f) if f < item_count => f as isize,
        _ if delta_rows.unsigned_abs() >= item_count => 0,
        _ if delta_rows >= 0 => return Some(0),
        _ => return Some(item_count - 1),
    };
    let target = base.saturating_add(delta_rows).clamp(0, last);
    Some(target as usize)
}

pub fn apply_keyboard_focus_move(
    selected: &mut BTreeSet<usize>,
    anchor: &mut Option<usize>,
    focus: &mut Option<usize>,
    target: Option<usize>,
    control: bool,
    shift: bool,
) {
    let Some(t) = target else {
        return;
    };
    if control {
        *focus = Some(t);
        return;
    }
    apply_selection_click(selected, anchor, focus, t, false, shift);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_click_extends_from_the_row_last_control_clicked() {
        let (mut selected, mut anchor, mut focus) = (BTreeSet::new(), None, None);
        for (row, control, shift) in [(1, false, false), (10, true, false), (12, false, true)] {
            apply_selection_click(&mut selected, &mut anchor, &mut focus, row, control, shift);
        }
        assert_eq!(selected, BTreeSet::from([10, 11, 12]));
    }

    #[test]
    fn the_first_step_without_a_focused_row_reaches_the_edge_row() {
        assert_eq!(list_focus_target(None, 20, 1), Some(0));
        assert_eq!(list_focus_target(None, 20, 5), Some(0));
        assert_eq!(list_focus_target(None, 20, -1), Some(19));
        assert_eq!(list_focus_target(Some(99), 20, 1), Some(0));
        assert_eq!(list_focus_target(None, 20, 20), Some(19), "End");
        assert_eq!(list_focus_target(None, 20, -20), Some(0), "Home");
        assert_eq!(list_focus_target(Some(0), 20, 1), Some(1));
        assert_eq!(list_focus_target(None, 0, 1), None);
    }
}
