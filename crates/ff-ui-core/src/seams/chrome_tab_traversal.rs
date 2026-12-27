//! Headless seam for navigation-chrome Tab traversal (`ChromeTabTraversal.h`).

use super::window_probe::{WindowId, WindowProbe};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChromeTabTarget {
    pub target: WindowId,
    pub consume: bool,
}

#[must_use]
pub const fn is_chrome_tab_traversal_eligible(
    chrome_window_valid: bool,
    owner_valid: bool,
    editing: bool,
    focused_is_shell_surface: bool,
    focused_is_chrome_control: bool,
    focused_is_address_edit: bool,
) -> bool {
    if !chrome_window_valid || !owner_valid || editing {
        return false;
    }
    if !focused_is_shell_surface && !focused_is_chrome_control {
        return false;
    }
    !focused_is_address_edit
}

pub fn append_chrome_tab_stop<P: WindowProbe>(
    probe: &P,
    focusable: &mut Vec<WindowId>,
    control: WindowId,
) {
    if !control.is_null() && probe.is_visible(control) && probe.is_enabled(control) {
        focusable.push(control);
    }
}

#[must_use]
pub fn next_chrome_tab_target<P: WindowProbe>(
    probe: &P,
    focusable: &[WindowId],
    focused: WindowId,
    owner: WindowId,
    reverse: bool,
) -> ChromeTabTarget {
    let Some(&first) = focusable.first() else {
        return ChromeTabTarget::default();
    };
    let Some(index) = focusable.iter().position(|&id| id == focused) else {
        let target = if reverse {
            *focusable.last().unwrap_or(&first)
        } else {
            first
        };
        return ChromeTabTarget {
            target,
            consume: !target.is_null(),
        };
    };
    let at_boundary = if reverse {
        index == 0
    } else {
        index + 1 == focusable.len()
    };
    if at_boundary {
        let target = if !owner.is_null() && probe.is_valid(owner) {
            owner
        } else {
            WindowId::NULL
        };
        return ChromeTabTarget {
            target,
            consume: !target.is_null(),
        };
    }
    let target = if reverse {
        focusable[index - 1]
    } else {
        focusable[index + 1]
    };
    ChromeTabTarget {
        target,
        consume: !target.is_null(),
    }
}
