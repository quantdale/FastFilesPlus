//! Headless seam for address-bar close focus restoration (`AddressBarFocus.h`).

use super::window_probe::{WindowId, WindowProbe};

#[must_use]
pub fn address_edit_closed_focus_target<P: WindowProbe>(
    probe: &P,
    owner: WindowId,
    chrome: WindowId,
) -> WindowId {
    if !owner.is_null() && probe.is_valid(owner) {
        owner
    } else {
        chrome
    }
}
