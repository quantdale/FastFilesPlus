//! Shared UIA owner/fragment lifetime token (`UiaLifetime.h`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub struct UiaOwnerState {
    pub alive: AtomicBool,
}

impl Default for UiaOwnerState {
    fn default() -> Self {
        Self::new()
    }
}

impl UiaOwnerState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            alive: AtomicBool::new(true),
        }
    }

    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn retire(&self) {
        self.alive.store(false, Ordering::Release);
    }
}

pub type UiaOwnerStatePtr = Arc<UiaOwnerState>;
