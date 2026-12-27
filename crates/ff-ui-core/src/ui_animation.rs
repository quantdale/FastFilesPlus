//! Ease-out cubic scalar animation gated by system reduced-motion preference (`UiAnimation.h/.cpp`).

pub const K_UI_ANIMATION_DEFAULT_MS: f32 = 150.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FloatAnimation {
    value: f32,
    start_value: f32,
    target: f32,
    start_ms: u64,
    duration_ms: f32,
    animating: bool,
}

impl Default for FloatAnimation {
    fn default() -> Self {
        Self::new(0.0)
    }
}

impl FloatAnimation {
    #[must_use]
    pub const fn new(value: f32) -> Self {
        Self {
            value,
            start_value: value,
            target: value,
            start_ms: 0,
            duration_ms: 0.0,
            animating: false,
        }
    }

    pub fn animate_to(
        &mut self,
        target: f32,
        duration_ms: f32,
        now_ms: u64,
        system_animations_enabled: bool,
    ) {
        self.target = target;
        if !system_animations_enabled || duration_ms <= 0.0 {
            self.snap(target);
            return;
        }
        self.start_value = self.value;
        self.start_ms = now_ms;
        self.duration_ms = duration_ms;
        self.animating = true;
    }

    #[must_use]
    pub const fn value(&self) -> f32 {
        self.value
    }

    #[must_use]
    pub const fn target(&self) -> f32 {
        self.target
    }

    #[must_use]
    pub const fn is_animating(&self) -> bool {
        self.animating
    }

    /// Advances one frame; returns `true` while still animating.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        if !self.animating {
            return false;
        }
        let elapsed = now_ms.saturating_sub(self.start_ms);
        let t = (elapsed as f32 / self.duration_ms).clamp(0.0, 1.0);
        if t >= 1.0 {
            self.value = self.target;
            self.animating = false;
            return false;
        }
        let inv = 1.0 - t;
        let eased = 1.0 - inv * inv * inv;
        self.value = self.start_value + (self.target - self.start_value) * eased;
        true
    }

    pub fn snap(&mut self, value: f32) {
        self.value = value;
        self.start_value = value;
        self.target = value;
        self.animating = false;
    }
}
