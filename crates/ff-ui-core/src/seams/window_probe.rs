//! Opaque window handle & probe trait so HWND-dependent seams run 100% headlessly.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct WindowId(pub usize);

impl WindowId {
    pub const NULL: Self = Self(0);

    #[must_use]
    pub const fn is_null(self) -> bool {
        self.0 == 0
    }
}

/// Abstract probe over window validity, visibility, and enabled state.
pub trait WindowProbe {
    fn is_valid(&self, id: WindowId) -> bool;
    fn is_visible(&self, id: WindowId) -> bool;
    fn is_enabled(&self, id: WindowId) -> bool;
}
