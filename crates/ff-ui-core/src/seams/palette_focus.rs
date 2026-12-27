//! Command-palette focus readiness seam (`PaletteFocus.h`).

use super::window_probe::{WindowId, WindowProbe};

#[must_use]
pub const fn palette_edit_owns_focus(edit: WindowId, focused: WindowId) -> bool {
    !edit.is_null() && edit.0 == focused.0
}

#[must_use]
pub const fn palette_focus_ready(
    edit_present: bool,
    edit_enabled: bool,
    edit_visible: bool,
    edit_owns_focus: bool,
) -> bool {
    edit_present && edit_enabled && edit_visible && edit_owns_focus
}

#[must_use]
pub fn probe_palette_focus_ready<P: WindowProbe>(
    probe: &P,
    edit: WindowId,
    focused: WindowId,
) -> bool {
    let present = !edit.is_null() && probe.is_valid(edit);
    let enabled = present && probe.is_enabled(edit);
    let visible = present && probe.is_visible(edit);
    palette_focus_ready(
        present,
        enabled,
        visible,
        palette_edit_owns_focus(edit, focused),
    )
}
