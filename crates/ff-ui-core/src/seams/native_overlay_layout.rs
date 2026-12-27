//! Z-order layout flags for native workspace & palette overlays (`NativeOverlayLayout.h`).

use super::window_probe::{WindowId, WindowProbe};

pub const SWP_NOZORDER: u32 = 0x0004;
pub const SWP_NOACTIVATE: u32 = 0x0010;
pub const SWP_SHOWWINDOW: u32 = 0x0040;

pub const K_NATIVE_WORKSPACE_LAYOUT_FLAGS: u32 = SWP_NOACTIVATE | SWP_NOZORDER;
pub const K_PALETTE_OVERLAY_LAYOUT_FLAGS: u32 = SWP_SHOWWINDOW | SWP_NOACTIVATE;

#[must_use]
pub fn should_preserve_overlay_z_order<P: WindowProbe>(probe: &P, overlay: WindowId) -> bool {
    !overlay.is_null() && probe.is_valid(overlay) && probe.is_visible(overlay)
}
