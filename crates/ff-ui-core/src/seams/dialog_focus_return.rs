//! Headless seam for dialog/modal focus return (`DialogFocusReturn.h`).

use super::window_probe::{WindowId, WindowProbe};

#[must_use]
pub fn dialog_closed_focus_target<P: WindowProbe>(
    probe: &P,
    owner: WindowId,
    _dialog: WindowId,
) -> Option<WindowId> {
    if !owner.is_null() && probe.is_valid(owner) {
        Some(owner)
    } else {
        None
    }
}
