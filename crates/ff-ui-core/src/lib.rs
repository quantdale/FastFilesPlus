#![forbid(unsafe_code)]

//! Pure-Rust, headless UI models, layout seams, themes, storage treemap math,
//! file operation policies, command registry, and preview sniffers.

pub mod commands;
pub mod explorer_types;
pub mod file_ops;
pub mod navigation;
pub mod preview_model;
pub mod seams;
pub mod selection_model;
pub mod storage;
pub mod ui_animation;
pub mod ui_state_palette;
pub mod ui_theme;

pub mod home_data {
    pub use crate::navigation::{
        HomeActionKind, HomeActivation, HomeData, HomeFocusEntry, HomeFocusTarget,
    };
}

pub mod navigation_location {
    pub use crate::navigation::{NavigationLocation, NavigationLocationKind};
}

pub mod navigation_workspace {
    pub use crate::navigation::{
        AddressBarMode, Bookmark, BreadcrumbSegment, K_MAX_RECENTLY_CLOSED_TABS, NavigationContext,
        NavigationWorkspace, ParsedPath, PathCommitResult, WorkspaceLoadStatus, WorkspaceState,
        deserialize_state, is_absolute_navigation_path, location_of,
        merge_workspace_state_for_write, parent_navigation_path, parse_navigation_path,
        parse_navigation_path_with, resolve_initial_navigation_location, serialize_state,
    };
}

pub mod recent_folders {
    pub use crate::navigation::{
        K_HOME_RECENT_FOLDERS_SHOWN, K_MAX_RECENT_FOLDERS_PERSISTED, RecentFolderHistory,
    };
}

pub mod preview {
    pub use crate::preview_model::*;
}

pub mod uia {
    pub use crate::seams::uia_events::*;
    pub use crate::seams::uia_identity::*;
    pub use crate::seams::uia_lifetime::*;
    pub use crate::seams::uia_surface::*;
}
