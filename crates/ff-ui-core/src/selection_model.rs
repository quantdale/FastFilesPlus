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
        if anchor.is_none() {
            *anchor = Some(item_index);
        }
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
        _ => {
            if delta_rows >= 0 {
                0
            } else {
                last
            }
        }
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
