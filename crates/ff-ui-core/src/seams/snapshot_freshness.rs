//! Deterministic snapshot freshness state machine (`SnapshotFreshness.h`).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SnapshotViewState {
    #[default]
    Loading,
    Current,
    StaleWithError,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SnapshotFailureReason {
    #[default]
    None,
    AccessDenied,
    NoLongerAvailable,
    EnumerationFailed,
    PublishFailed,
    SnapshotLoadFailed,
    PathMissing,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SnapshotFreshness {
    pub state: SnapshotViewState,
    pub failure: SnapshotFailureReason,
    pub requested_generation: u64,
    pub last_successful_generation: u64,
}

impl SnapshotFreshness {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: SnapshotViewState::Loading,
            failure: SnapshotFailureReason::None,
            requested_generation: 0,
            last_successful_generation: 0,
        }
    }

    #[must_use]
    pub const fn has_last_known_good(&self) -> bool {
        self.last_successful_generation != 0
    }

    pub fn begin_request(&mut self) {
        self.state = SnapshotViewState::Loading;
        self.failure = SnapshotFailureReason::None;
    }

    pub fn announce_generation(&mut self, generation: u64) {
        if generation == 0 || generation < self.requested_generation {
            return;
        }
        self.requested_generation = generation;
        if generation > self.last_successful_generation {
            self.state = SnapshotViewState::Loading;
            self.failure = SnapshotFailureReason::None;
        }
    }

    pub fn accept_generation(&mut self, generation: u64) -> bool {
        if generation == 0
            || generation < self.last_successful_generation
            || generation < self.requested_generation
        {
            return false;
        }
        self.requested_generation = generation;
        self.last_successful_generation = generation;
        self.state = SnapshotViewState::Current;
        self.failure = SnapshotFailureReason::None;
        true
    }

    pub fn fail(&mut self, reason: SnapshotFailureReason, generation: u64) -> bool {
        if generation != 0 && generation < self.requested_generation {
            return false;
        }
        if generation != 0 {
            self.requested_generation = generation;
        }
        self.failure = reason;
        self.state = if self.has_last_known_good() {
            SnapshotViewState::StaleWithError
        } else {
            SnapshotViewState::Unavailable
        };
        true
    }

    pub fn force_unavailable(&mut self, reason: SnapshotFailureReason, generation: u64) -> bool {
        if generation != 0 && generation < self.requested_generation {
            return false;
        }
        if generation != 0 {
            self.requested_generation = generation;
        }
        self.failure = reason;
        self.state = SnapshotViewState::Unavailable;
        true
    }

    pub fn reset_for_new_source(&mut self) {
        self.state = SnapshotViewState::Loading;
        self.failure = SnapshotFailureReason::None;
        self.requested_generation = 0;
        self.last_successful_generation = 0;
    }
}
