//! Startup `SW_HIDE` normalization seam (`GuiShowCommand.h`).

use super::window_probe::{WindowId, WindowProbe};

pub const SW_HIDE: i32 = 0;
pub const SW_SHOWNORMAL: i32 = 1;

#[must_use]
pub const fn normalize_gui_show_command(show_command: i32) -> i32 {
    if show_command == SW_HIDE {
        SW_SHOWNORMAL
    } else {
        show_command
    }
}

#[must_use]
pub fn resolve_gui_show_command<P: WindowProbe>(
    probe: &P,
    window: WindowId,
    requested_show_command: i32,
) -> i32 {
    if !window.is_null() && probe.is_valid(window) && !probe.is_visible(window) {
        normalize_gui_show_command(requested_show_command)
    } else if requested_show_command == SW_HIDE && (window.is_null() || !probe.is_valid(window)) {
        SW_SHOWNORMAL
    } else {
        requested_show_command
    }
}
