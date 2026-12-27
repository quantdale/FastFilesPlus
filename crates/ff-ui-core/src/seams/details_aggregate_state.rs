//! Details-pane folder aggregate request state (`DetailsAggregateState.h`).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FolderAggregateKey {
    pub volume_row_id: i64,
    pub file_id_low: u64,
    pub file_id_high: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FolderAggregateRequestState {
    pub key: FolderAggregateKey,
    pub request_id: u64,
    pub valid: bool,
}

impl FolderAggregateRequestState {
    #[must_use]
    pub const fn needs_request(&self, candidate: &FolderAggregateKey) -> bool {
        !self.valid
            || self.key.volume_row_id != candidate.volume_row_id
            || self.key.file_id_low != candidate.file_id_low
            || self.key.file_id_high != candidate.file_id_high
    }

    pub fn begin(&mut self, candidate: FolderAggregateKey) {
        self.key = candidate;
        self.request_id = 0;
        self.valid = true;
    }

    pub fn set_request_id(&mut self, id: u64) {
        self.request_id = id;
    }

    pub fn invalidate(&mut self) {
        self.key = FolderAggregateKey::default();
        self.request_id = 0;
        self.valid = false;
    }

    #[must_use]
    pub const fn accepts(&self, response_id: u64) -> bool {
        self.valid && self.request_id != 0 && response_id == self.request_id
    }
}
