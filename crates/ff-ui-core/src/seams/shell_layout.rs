//! Main shell layout geometry (`ShellLayout.h`).

use super::details_layout::{DetailsLayout, compute_details_layout};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ShellLayoutRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl ShellLayoutRect {
    #[must_use]
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    #[must_use]
    pub const fn width(&self) -> f32 {
        if self.right > self.left {
            self.right - self.left
        } else {
            0.0
        }
    }

    #[must_use]
    pub const fn height(&self) -> f32 {
        if self.bottom > self.top {
            self.bottom - self.top
        } else {
            0.0
        }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.width() <= 0.0 || self.height() <= 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MainShellLayout {
    pub dpi_scale: f32,
    pub client_rect: ShellLayoutRect,
    pub navigation_chrome_rect: ShellLayoutRect,
    pub navigation_sidebar_rect: ShellLayoutRect,
    pub content_rect: ShellLayoutRect,
    pub column_viewport_rect: ShellLayoutRect,
    pub details_rect: ShellLayoutRect,
    pub details: DetailsLayout,
}

#[must_use]
pub fn compute_main_shell_layout(
    client_width_pixels: f32,
    client_height_pixels: f32,
    navigation_sidebar_width_dip: f32,
    navigation_chrome_height_dip: f32,
    details_pane_visible: bool,
    dpi_scale: f32,
    dual_pane: bool,
) -> MainShellLayout {
    let scale = dpi_scale.max(0.01);
    let client_width_dip = (client_width_pixels / scale).max(0.0);
    let client_height_dip = (client_height_pixels / scale).max(0.0);
    let sidebar_width_dip = navigation_sidebar_width_dip.clamp(0.0, client_width_dip);
    let chrome_height_dip = navigation_chrome_height_dip.clamp(0.0, client_height_dip);

    let client_rect = ShellLayoutRect::new(0.0, 0.0, client_width_dip, client_height_dip);
    let navigation_chrome_rect =
        ShellLayoutRect::new(0.0, 0.0, client_width_dip, chrome_height_dip);
    let navigation_sidebar_rect =
        ShellLayoutRect::new(0.0, chrome_height_dip, sidebar_width_dip, client_height_dip);
    let content_rect = ShellLayoutRect::new(
        sidebar_width_dip,
        chrome_height_dip,
        client_width_dip,
        client_height_dip,
    );

    let details = compute_details_layout(
        content_rect.width() * scale,
        content_rect.height() * scale,
        details_pane_visible,
        scale,
        dual_pane,
    );

    let column_viewport_rect = ShellLayoutRect::new(
        content_rect.left + details.column_clip_rect.left,
        content_rect.top + details.column_clip_rect.top,
        content_rect.left + details.column_clip_rect.right,
        content_rect.top + details.column_clip_rect.bottom,
    );
    let details_rect = if details.details_rect.right > details.details_rect.left
        && details.details_rect.bottom > details.details_rect.top
    {
        ShellLayoutRect::new(
            content_rect.left + details.details_rect.left,
            content_rect.top + details.details_rect.top,
            content_rect.left + details.details_rect.right,
            content_rect.top + details.details_rect.bottom,
        )
    } else {
        ShellLayoutRect::default()
    };

    MainShellLayout {
        dpi_scale: scale,
        client_rect,
        navigation_chrome_rect,
        navigation_sidebar_rect,
        content_rect,
        column_viewport_rect,
        details_rect,
        details,
    }
}
