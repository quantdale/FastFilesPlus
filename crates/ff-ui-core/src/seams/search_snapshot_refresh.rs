//! Snapshot generation refresh rate-limiting decision (`SearchSnapshotRefresh.h`).

pub const K_SEARCH_SNAPSHOT_REFRESH_INTERVAL_MS: u32 = 2000;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchSnapshotRefreshAction {
    #[default]
    None = 0,
    DispatchNow = 1,
    Defer = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SearchSnapshotRefreshDecision {
    pub action: SearchSnapshotRefreshAction,
    pub defer_ms: u32,
}

#[must_use]
pub const fn decide_search_snapshot_refresh(
    panel_visible: bool,
    has_query_text: bool,
    ms_since_last_dispatch: u64,
) -> SearchSnapshotRefreshDecision {
    if !panel_visible || !has_query_text {
        return SearchSnapshotRefreshDecision {
            action: SearchSnapshotRefreshAction::None,
            defer_ms: 0,
        };
    }
    if ms_since_last_dispatch >= K_SEARCH_SNAPSHOT_REFRESH_INTERVAL_MS as u64 {
        return SearchSnapshotRefreshDecision {
            action: SearchSnapshotRefreshAction::DispatchNow,
            defer_ms: 0,
        };
    }
    let remaining = (K_SEARCH_SNAPSHOT_REFRESH_INTERVAL_MS as u64 - ms_since_last_dispatch) as u32;
    SearchSnapshotRefreshDecision {
        action: SearchSnapshotRefreshAction::Defer,
        defer_ms: if remaining > 0 { remaining } else { 1 },
    }
}
