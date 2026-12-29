//! Reusable Win32/Direct2D/DirectComposition/UIA infrastructure for FastFiles UI.

pub mod d2d_renderer;
pub mod dark_dialog;
pub mod drive_info;
pub mod extended_path;
pub mod guards;
pub mod native_chrome;
pub mod owned_message_drain;
pub mod raii {
    pub use crate::guards::*;
}
pub mod shared_snapshot_view;
pub mod treemap_simd;
pub mod ui_style;
pub mod uia_bridge;
pub mod util;
