//! Semantic Storage Analysis visibility & status text policies (`StorageVisibility.h`).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageViewMode {
    #[default]
    Overview,
    DrillDown,
    LargestFolders,
    LargestFiles,
    ByCategory,
    Treemap,
}

#[must_use]
pub const fn storage_rows_are_files(mode: StorageViewMode) -> bool {
    matches!(
        mode,
        StorageViewMode::DrillDown
            | StorageViewMode::LargestFolders
            | StorageViewMode::LargestFiles
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageControl {
    Back,
    Up,
    OverviewButton,
    DrillDownButton,
    LargestFoldersButton,
    LargestFilesButton,
    ByCategoryButton,
    TreemapButton,
    List,
    OverviewList,
    CategoryFilter,
    Status,
    TreemapSurface,
}

#[must_use]
pub const fn storage_control_visible(mode: StorageViewMode, control: StorageControl) -> bool {
    match control {
        StorageControl::Back
        | StorageControl::Up
        | StorageControl::OverviewButton
        | StorageControl::DrillDownButton
        | StorageControl::LargestFoldersButton
        | StorageControl::LargestFilesButton
        | StorageControl::ByCategoryButton
        | StorageControl::TreemapButton
        | StorageControl::Status => true,
        StorageControl::List | StorageControl::CategoryFilter => matches!(
            mode,
            StorageViewMode::DrillDown
                | StorageViewMode::LargestFolders
                | StorageViewMode::LargestFiles
                | StorageViewMode::ByCategory
        ),
        StorageControl::OverviewList => matches!(mode, StorageViewMode::Overview),
        StorageControl::TreemapSurface => matches!(mode, StorageViewMode::Treemap),
    }
}

#[must_use]
pub fn storage_overview_status_text(volume_count: usize, engine_active: bool) -> String {
    if engine_active {
        format!("{volume_count} fixed volumes")
    } else {
        format!(
            "{volume_count} fixed volumes (degraded mode \u{2014} capacity from OS only, coverage partial)"
        )
    }
}

#[must_use]
pub fn storage_items_status_text(item_count: usize, engine_active: bool) -> String {
    if engine_active {
        format!("{item_count} items in this folder")
    } else {
        format!("{item_count} items in this folder (degraded mode \u{2014} partial coverage)")
    }
}

#[must_use]
pub const fn storage_treemap_status_text() -> &'static str {
    "Known data only \u{2014} coverage may be partial; logical sizes shown."
}

#[must_use]
pub const fn storage_coverage_text(root_available: bool) -> &'static str {
    if root_available {
        "Root available \u{2014} completeness unverified"
    } else {
        "Coverage unverified"
    }
}

#[must_use]
pub const fn storage_waiting_status_text(engine_active: bool) -> &'static str {
    if engine_active {
        "Waiting for index data\u{2026}"
    } else {
        "Degraded mode \u{2014} browsing via FindFirstFileEx"
    }
}

#[must_use]
pub const fn storage_not_indexed_status_text(engine_active: bool) -> &'static str {
    if engine_active {
        "Folder not yet indexed."
    } else {
        "Degraded mode \u{2014} folder not yet browsed"
    }
}

#[must_use]
pub const fn storage_unavailable_status_text(engine_active: bool) -> &'static str {
    if engine_active {
        "This folder is not accessible."
    } else {
        "Degraded mode \u{2014} folder not accessible"
    }
}

#[must_use]
pub const fn storage_unavailable_volume_status_text() -> &'static str {
    "Volume unavailable \u{2014} capacity figures are stale; drill-down disabled until it reconnects."
}
