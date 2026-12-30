//! Typed navigation locations, recent folder history, Home data model,
//! and multi-tab / dual-pane workspace state (`NavigationLocation.h`,
//! `RecentFolders.h/.cpp`, `HomeData.h`, `NavigationWorkspace.h/.cpp`).

use std::collections::VecDeque;

use ff_protocol::windows_path::windows_path_equal;

use crate::seams::display_path::{
    display_path_leaf_with_resolver, normalize_display_path_with_resolver,
};

pub const K_MAX_RECENT_FOLDERS_PERSISTED: usize = 50;
pub const K_HOME_RECENT_FOLDERS_SHOWN: usize = 10;
/// Only guards against a damaged session file: every tab a person opens is kept.
const K_MAX_OPEN_TABS_PERSISTED: usize = 1024;
pub const K_MAX_RECENTLY_CLOSED_TABS: usize = 16;

// ---------------------------------------------------------------------------
// NavigationLocation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NavigationLocationKind {
    #[default]
    FileSystem,
    Home,
}

/// Typed navigation destination. `Home` ALWAYS holds an empty path so it can
/// never be passed to OS filesystem APIs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NavigationLocation {
    kind: NavigationLocationKind,
    path: String,
}

impl NavigationLocation {
    #[must_use]
    pub fn from_path(path: impl Into<String>) -> Self {
        Self {
            kind: NavigationLocationKind::FileSystem,
            path: path.into(),
        }
    }

    /// Produces the `Home` location with an ALWAYS-EMPTY path invariant.
    #[must_use]
    pub const fn home() -> Self {
        Self {
            kind: NavigationLocationKind::Home,
            path: String::new(),
        }
    }

    #[must_use]
    pub const fn kind(&self) -> NavigationLocationKind {
        self.kind
    }

    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[must_use]
    pub const fn is_home(&self) -> bool {
        matches!(self.kind, NavigationLocationKind::Home)
    }

    #[must_use]
    pub const fn is_file_system(&self) -> bool {
        matches!(self.kind, NavigationLocationKind::FileSystem)
    }
}

// ---------------------------------------------------------------------------
// RecentFolderHistory
// ---------------------------------------------------------------------------

pub struct RecentFolderHistory;

impl RecentFolderHistory {
    pub const MAX_PERSISTED: usize = K_MAX_RECENT_FOLDERS_PERSISTED;
    pub const HOME_SHOWN: usize = K_HOME_RECENT_FOLDERS_SHOWN;

    fn is_drive_root_without_slash(value: &str) -> bool {
        let b = value.as_bytes();
        b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    }

    fn normalize(raw: &str) -> String {
        let mut result = raw.to_owned();
        while result.ends_with('\\') {
            let without = &result[..result.len() - 1];
            if Self::is_drive_root_without_slash(without) {
                break;
            }
            result.pop();
        }
        result
    }

    fn trim(store: &mut VecDeque<String>) {
        while store.len() > Self::MAX_PERSISTED {
            store.pop_back();
        }
    }

    /// Deduplicates to front, preserving the first-seen spelling on duplicate.
    pub fn record(store: &mut VecDeque<String>, path: &str) {
        if let Some(pos) = store
            .iter()
            .position(|existing| Self::equivalent(existing, path))
        {
            if let Some(existing) = store.remove(pos) {
                store.push_front(existing);
            }
            Self::trim(store);
            return;
        }
        store.push_front(path.to_owned());
        Self::trim(store);
    }

    pub fn clear(store: &mut VecDeque<String>) {
        store.clear();
    }

    #[must_use]
    pub fn recent_for_home(store: &VecDeque<String>, max_count: usize) -> Vec<String> {
        store.iter().take(max_count).cloned().collect()
    }

    #[must_use]
    pub fn equivalent(a: &str, b: &str) -> bool {
        let na = Self::normalize(a);
        let nb = Self::normalize(b);
        windows_path_equal(&na, &nb)
    }
}

// ---------------------------------------------------------------------------
// HomeData
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Bookmark {
    pub path: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeData {
    pub pinned: Vec<Bookmark>,
    pub recent_folders: Vec<String>,
    pub recent_searches: Vec<String>,
    pub known_folders: Vec<Bookmark>,
    pub show_actions: bool,
}

impl Default for HomeData {
    fn default() -> Self {
        Self {
            pinned: Vec::new(),
            recent_folders: Vec::new(),
            recent_searches: Vec::new(),
            known_folders: Vec::new(),
            show_actions: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeActionKind {
    #[default]
    Folder,
    Search,
    QuickAction,
    ClearRecentFolders,
    ClearRecentSearches,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HomeActivation {
    pub kind: HomeActionKind,
    pub value: String,
    pub open_in_new_tab: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeFocusTarget {
    #[default]
    None,
    Item,
    ClearRecentFolders,
    ClearRecentSearches,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HomeFocusEntry {
    pub target: HomeFocusTarget,
    pub item_index: Option<usize>,
}

// ---------------------------------------------------------------------------
// NavigationWorkspace & WorkspaceState
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AddressBarMode {
    #[default]
    Breadcrumb,
    EditableText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathCommitResult {
    Navigated,
    Invalid,
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceLoadStatus {
    Ok,
    #[default]
    Missing,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NavigationContext {
    pub current_path: String,
    pub column_paths: Vec<String>,
    pub column_selections: Vec<i32>,
    pub column_scroll_offsets: Vec<f32>,
    pub history: Vec<NavigationLocation>,
    pub history_index: usize,
    pub address_bar_mode: AddressBarMode,
    pub address_bar_text: String,
    pub address_bar_error: String,
    pub is_home_location: bool,
}

#[must_use]
pub fn location_of(context: &NavigationContext) -> NavigationLocation {
    if context.is_home_location {
        NavigationLocation::home()
    } else {
        NavigationLocation::from_path(context.current_path.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BreadcrumbSegment {
    pub label: String,
    pub path: String,
    pub synthetic_root: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceState {
    pub bookmarks: Vec<Bookmark>,
    pub recently_closed_tabs: VecDeque<NavigationLocation>,
    pub recent_folders: VecDeque<String>,
    pub last_location: String,
    pub last_location_is_home: bool,
    pub sidebar_collapsed: bool,
    pub drives_collapsed: bool,
    pub known_folders_collapsed: bool,
    pub bookmarks_collapsed: bool,
    pub has_window_rect: bool,
    pub window_left: i32,
    pub window_top: i32,
    pub window_width: i32,
    pub window_height: i32,
    pub window_maximized: bool,
    pub open_tabs: Vec<NavigationLocation>,
    pub saved_active_tab: usize,
    pub saved_searches: Vec<String>,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            bookmarks: Vec::new(),
            recently_closed_tabs: VecDeque::new(),
            recent_folders: VecDeque::new(),
            last_location: String::new(),
            last_location_is_home: false,
            sidebar_collapsed: false,
            drives_collapsed: false,
            known_folders_collapsed: false,
            bookmarks_collapsed: false,
            has_window_rect: false,
            window_left: 0,
            window_top: 0,
            window_width: 1280,
            window_height: 800,
            window_maximized: false,
            open_tabs: Vec::new(),
            saved_active_tab: 0,
            saved_searches: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct Tab {
    panes: Vec<NavigationContext>,
    active_pane: usize,
}

#[derive(Debug, Clone)]
pub struct NavigationWorkspace {
    tabs: Vec<Tab>,
    active_tab: usize,
    state: WorkspaceState,
    state_dirty: bool,
    load_status: WorkspaceLoadStatus,
    user_state_mutated: bool,
    removed_bookmark_paths: Vec<String>,
    removed_tab_ids: Vec<String>,
    removed_saved_search_queries: Vec<String>,
    persisted_saved_searches: Vec<String>,
    persisted_document: String,
}

fn tab_tombstone_key(location: &NavigationLocation) -> String {
    if location.is_home() {
        "home".to_owned()
    } else if location.path().is_empty() {
        "thispc".to_owned()
    } else {
        location.path().to_owned()
    }
}

impl NavigationWorkspace {
    #[must_use]
    pub fn new(default_path: impl Into<String>) -> Self {
        let default_loc = NavigationLocation::from_path(default_path);
        Self {
            tabs: vec![Tab {
                panes: vec![Self::make_context(&default_loc)],
                active_pane: 0,
            }],
            active_tab: 0,
            state: WorkspaceState::default(),
            state_dirty: false,
            load_status: WorkspaceLoadStatus::Missing,
            user_state_mutated: false,
            removed_bookmark_paths: Vec::new(),
            removed_tab_ids: Vec::new(),
            removed_saved_search_queries: Vec::new(),
            persisted_saved_searches: Vec::new(),
            persisted_document: String::new(),
        }
    }

    #[must_use]
    pub fn with_loaded_state(
        default_path: impl Into<String>,
        loaded: Option<WorkspaceState>,
        load_status: WorkspaceLoadStatus,
        persisted_document: String,
    ) -> Self {
        let mut ws = Self::new(default_path);
        ws.load_status = load_status;
        if let Some(st) = loaded {
            ws.persisted_saved_searches = st.saved_searches.clone();
            ws.state = st;
            ws.persisted_document = persisted_document;
        }
        ws
    }

    fn make_context(location: &NavigationLocation) -> NavigationContext {
        NavigationContext {
            current_path: if location.is_file_system() {
                location.path().to_owned()
            } else {
                String::new()
            },
            is_home_location: location.is_home(),
            history: vec![location.clone()],
            ..Default::default()
        }
    }

    #[must_use]
    pub fn active_context(&self) -> &NavigationContext {
        let tab = &self.tabs[self.active_tab];
        &tab.panes[tab.active_pane]
    }

    pub fn active_context_mut(&mut self) -> &mut NavigationContext {
        let tab = &mut self.tabs[self.active_tab];
        &mut tab.panes[tab.active_pane]
    }

    #[must_use]
    pub fn pane_context(&self, pane_index: usize) -> Option<&NavigationContext> {
        self.tabs[self.active_tab].panes.get(pane_index)
    }

    pub fn pane_context_mut(&mut self, pane_index: usize) -> Option<&mut NavigationContext> {
        self.tabs[self.active_tab].panes.get_mut(pane_index)
    }

    #[must_use]
    pub fn active_pane_index(&self) -> usize {
        self.tabs[self.active_tab].active_pane
    }

    #[must_use]
    pub fn active_pane_count(&self) -> usize {
        self.tabs[self.active_tab].panes.len()
    }

    #[must_use]
    pub fn active_tab_index(&self) -> usize {
        self.active_tab
    }

    #[must_use]
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    #[must_use]
    pub fn tab_path(&self, index: usize) -> String {
        let Some(tab) = self.tabs.get(index) else {
            return String::new();
        };
        if tab.panes.is_empty() {
            return String::new();
        }
        let pane = tab.active_pane.min(tab.panes.len() - 1);
        tab.panes[pane].current_path.clone()
    }

    #[must_use]
    pub fn tab_location(&self, index: usize) -> NavigationLocation {
        let Some(tab) = self.tabs.get(index) else {
            return NavigationLocation::from_path("");
        };
        if tab.panes.is_empty() {
            return NavigationLocation::from_path("");
        }
        let pane = tab.active_pane.min(tab.panes.len() - 1);
        location_of(&tab.panes[pane])
    }

    #[must_use]
    pub fn recent_folders_for_home(&self, max_count: usize) -> Vec<String> {
        RecentFolderHistory::recent_for_home(&self.state.recent_folders, max_count)
    }

    pub fn clear_recent_folders(&mut self) {
        RecentFolderHistory::clear(&mut self.state.recent_folders);
        self.mark_state_dirty();
    }

    #[must_use]
    pub fn is_dual_pane(&self) -> bool {
        self.tabs[self.active_tab].panes.len() == 2
    }

    #[must_use]
    pub fn can_go_back(&self) -> bool {
        self.active_context().history_index > 0
    }

    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        let ctx = self.active_context();
        ctx.history_index + 1 < ctx.history.len()
    }

    /// Replaces every tab with one that opens at `location` and has nothing to go back to.
    pub fn start_at(&mut self, location: NavigationLocation) {
        self.record_recent(&location);
        self.tabs = vec![Tab {
            panes: vec![Self::make_context(&location)],
            active_pane: 0,
        }];
        self.active_tab = 0;
    }

    /// Only folders count as recent, not views such as "This PC" or the Disk Map.
    fn record_recent(&mut self, location: &NavigationLocation) {
        if location.is_file_system() && is_absolute_navigation_path(location.path()) {
            RecentFolderHistory::record(&mut self.state.recent_folders, location.path());
            self.state_dirty = true;
        }
    }

    pub fn navigate_path(&mut self, path: impl Into<String>) {
        self.navigate(NavigationLocation::from_path(path));
    }

    pub fn navigate(&mut self, location: NavigationLocation) {
        let same_location = {
            let ctx = self.active_context();
            if location.is_home() {
                ctx.is_home_location
            } else {
                !ctx.is_home_location && location.path() == ctx.current_path
            }
        };
        if same_location {
            return;
        }
        {
            let ctx = self.active_context_mut();
            if ctx.history.len() > ctx.history_index + 1 {
                ctx.history.truncate(ctx.history_index + 1);
            }
            ctx.history.push(location.clone());
            ctx.history_index = ctx.history.len() - 1;
            ctx.current_path = if location.is_file_system() {
                location.path().to_owned()
            } else {
                String::new()
            };
            ctx.is_home_location = location.is_home();
            ctx.address_bar_mode = AddressBarMode::Breadcrumb;
            ctx.address_bar_error.clear();
        }
        self.record_recent(&location);
    }

    pub fn go_back(&mut self) -> bool {
        if !self.can_go_back() {
            return false;
        }
        let ctx = self.active_context_mut();
        ctx.history_index -= 1;
        let location = ctx.history[ctx.history_index].clone();
        ctx.current_path = if location.is_file_system() {
            location.path().to_owned()
        } else {
            String::new()
        };
        ctx.is_home_location = location.is_home();
        ctx.address_bar_mode = AddressBarMode::Breadcrumb;
        ctx.address_bar_error.clear();
        true
    }

    pub fn go_forward(&mut self) -> bool {
        if !self.can_go_forward() {
            return false;
        }
        let ctx = self.active_context_mut();
        ctx.history_index += 1;
        let location = ctx.history[ctx.history_index].clone();
        ctx.current_path = if location.is_file_system() {
            location.path().to_owned()
        } else {
            String::new()
        };
        ctx.is_home_location = location.is_home();
        ctx.address_bar_mode = AddressBarMode::Breadcrumb;
        ctx.address_bar_error.clear();
        true
    }

    #[must_use]
    pub fn breadcrumbs(&self) -> Vec<BreadcrumbSegment> {
        self.breadcrumbs_with_resolver(|_| String::new())
    }

    #[must_use]
    pub fn breadcrumbs_with_resolver<F>(&self, resolver: F) -> Vec<BreadcrumbSegment>
    where
        F: FnMut(&str) -> String,
    {
        let ctx = self.active_context();
        if ctx.is_home_location {
            return vec![BreadcrumbSegment {
                label: "Home".to_owned(),
                path: String::new(),
                synthetic_root: false,
            }];
        }

        let path = &ctx.current_path;
        let mut result = vec![BreadcrumbSegment {
            label: "This PC".to_owned(),
            path: String::new(),
            synthetic_root: true,
        }];

        let apply_display_labels = |mut segments: Vec<BreadcrumbSegment>| {
            let display_path = normalize_display_path_with_resolver(path, resolver);
            if display_path.is_empty() || segments.len() <= 1 {
                return segments;
            }
            let mut labels = vec!["This PC".to_owned()];
            let db = display_path.as_bytes();
            if db.len() >= 3 && db[1] == b':' && db[2] == b'\\' {
                labels.push(display_path[..2].to_owned());
                for comp in display_path[3..].split('\\').filter(|s| !s.is_empty()) {
                    labels.push(comp.to_owned());
                }
            } else if let Some(rest) = display_path.strip_prefix("\\\\") {
                for (i, comp) in rest.split('\\').filter(|s| !s.is_empty()).enumerate() {
                    if i + 1 >= 2 {
                        labels.push(comp.to_owned());
                    }
                }
            }
            let count = segments.len().min(labels.len());
            for i in 1..count {
                segments[i].label = labels[i].clone();
            }
            segments
        };

        let pb = path.as_bytes();
        if path.starts_with("\\\\?\\")
            && pb.len() >= 7
            && pb[4].is_ascii_alphabetic()
            && pb[5] == b':'
            && pb[6] == b'\\'
        {
            let mut accumulated = path[..7].to_owned();
            result.push(BreadcrumbSegment {
                label: path[4..6].to_owned(),
                path: accumulated.clone(),
                synthetic_root: false,
            });
            for comp in path[7..].split('\\').filter(|s| !s.is_empty()) {
                if !accumulated.ends_with('\\') {
                    accumulated.push('\\');
                }
                accumulated.push_str(comp);
                result.push(BreadcrumbSegment {
                    label: comp.to_owned(),
                    path: accumulated.clone(),
                    synthetic_root: false,
                });
            }
            return apply_display_labels(result);
        }

        if let Some(rest) = path.strip_prefix("\\\\?\\UNC\\") {
            let mut accumulated = "\\\\?\\UNC\\".to_owned();
            let mut seen = 0usize;
            for comp in rest.split('\\').filter(|s| !s.is_empty()) {
                accumulated.push_str(comp);
                seen += 1;
                if seen >= 2 {
                    result.push(BreadcrumbSegment {
                        label: comp.to_owned(),
                        path: accumulated.clone(),
                        synthetic_root: false,
                    });
                }
                accumulated.push('\\');
            }
            return apply_display_labels(result);
        }

        if pb.len() >= 3 && pb[1] == b':' && pb[2] == b'\\' {
            let mut accumulated = path[..3].to_owned();
            result.push(BreadcrumbSegment {
                label: path[..2].to_owned(),
                path: accumulated.clone(),
                synthetic_root: false,
            });
            for comp in path[3..].split('\\').filter(|s| !s.is_empty()) {
                if !accumulated.ends_with('\\') {
                    accumulated.push('\\');
                }
                accumulated.push_str(comp);
                result.push(BreadcrumbSegment {
                    label: comp.to_owned(),
                    path: accumulated.clone(),
                    synthetic_root: false,
                });
            }
            return apply_display_labels(result);
        }

        if let Some(rest) = path.strip_prefix("\\\\") {
            let mut accumulated = "\\\\".to_owned();
            let mut seen = 0usize;
            for comp in rest.split('\\').filter(|s| !s.is_empty()) {
                accumulated.push_str(comp);
                seen += 1;
                if seen >= 2 {
                    result.push(BreadcrumbSegment {
                        label: comp.to_owned(),
                        path: accumulated.clone(),
                        synthetic_root: false,
                    });
                }
                accumulated.push('\\');
            }
        }

        apply_display_labels(result)
    }

    pub fn begin_address_bar_edit(&mut self) {
        let ctx = self.active_context_mut();
        ctx.address_bar_mode = AddressBarMode::EditableText;
        ctx.address_bar_text = if ctx.is_home_location {
            "Home".to_owned()
        } else if ctx.current_path.is_empty() {
            "This PC".to_owned()
        } else {
            ctx.current_path.clone()
        };
        ctx.address_bar_error.clear();
    }

    pub fn cancel_address_bar_edit(&mut self) {
        let ctx = self.active_context_mut();
        ctx.address_bar_mode = AddressBarMode::Breadcrumb;
        ctx.address_bar_text.clear();
        ctx.address_bar_error.clear();
    }

    pub fn navigate_breadcrumb(&mut self, segment_index: usize) -> bool {
        let segments = self.breadcrumbs();
        let Some(seg) = segments.get(segment_index) else {
            return false;
        };
        if !seg.synthetic_root && seg.path.is_empty() {
            return false;
        }
        self.navigate_path(seg.path.clone());
        true
    }

    pub fn open_home_tab(&mut self) {
        self.open_tab(NavigationLocation::home());
    }

    pub fn open_tab(&mut self, location: NavigationLocation) {
        let key = tab_tombstone_key(&location);
        self.removed_tab_ids
            .retain(|removed| !windows_path_equal(removed, &key));
        self.tabs.push(Tab {
            panes: vec![Self::make_context(&location)],
            active_pane: 0,
        });
        self.active_tab = self.tabs.len() - 1;
    }

    pub fn open_path_tab(&mut self, path: impl Into<String>) {
        self.open_tab(NavigationLocation::from_path(path));
    }

    pub fn close_active_tab(&mut self) -> bool {
        self.close_tab(self.active_tab)
    }

    fn record_closed_tab_location(&mut self, closed_loc: &NavigationLocation) {
        self.state
            .recently_closed_tabs
            .push_front(closed_loc.clone());
        if self.state.recently_closed_tabs.len() > K_MAX_RECENTLY_CLOSED_TABS {
            self.state.recently_closed_tabs.pop_back();
        }
    }

    fn same_location(a: &NavigationLocation, b: &NavigationLocation) -> bool {
        if a.kind() != b.kind() {
            return false;
        }
        a.is_home() || windows_path_equal(a.path(), b.path())
    }

    pub fn close_tab(&mut self, index: usize) -> bool {
        if self.tabs.len() <= 1 || index >= self.tabs.len() {
            return false;
        }
        let closed_loc = {
            let tab = &self.tabs[index];
            location_of(&tab.panes[tab.active_pane])
        };
        self.record_closed_tab_location(&closed_loc);
        self.tabs.remove(index);

        let still_open = self.tabs.iter().any(|tab| {
            let loc = location_of(&tab.panes[tab.active_pane]);
            Self::same_location(&loc, &closed_loc)
        });
        if !still_open {
            let key = tab_tombstone_key(&closed_loc);
            if !self
                .removed_tab_ids
                .iter()
                .any(|existing| windows_path_equal(existing, &key))
            {
                self.removed_tab_ids.push(key);
            }
        }
        if index < self.active_tab {
            self.active_tab -= 1;
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.state_dirty = true;
        self.user_state_mutated = true;
        true
    }

    pub fn duplicate_tab(&mut self, index: usize) -> bool {
        let Some(source) = self.tabs.get(index).cloned() else {
            return false;
        };
        let panes = source
            .panes
            .iter()
            .map(|p| Self::make_context(&location_of(p)))
            .collect();
        let insert_pos = index + 1;
        self.tabs.insert(
            insert_pos,
            Tab {
                panes,
                active_pane: source.active_pane,
            },
        );
        self.active_tab = insert_pos;
        self.state_dirty = true;
        self.user_state_mutated = true;
        true
    }

    pub fn close_other_tabs(&mut self, keep_index: usize) -> bool {
        if self.tabs.len() <= 1 || keep_index >= self.tabs.len() {
            return false;
        }
        let kept = self.tabs[keep_index].clone();
        let kept_loc = location_of(&kept.panes[kept.active_pane]);
        let closed_locs: Vec<NavigationLocation> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != keep_index)
            .map(|(_, t)| location_of(&t.panes[t.active_pane]))
            .collect();
        for closed_loc in closed_locs {
            self.record_closed_tab_location(&closed_loc);
            if !Self::same_location(&closed_loc, &kept_loc) {
                let key = tab_tombstone_key(&closed_loc);
                if !self
                    .removed_tab_ids
                    .iter()
                    .any(|existing| windows_path_equal(existing, &key))
                {
                    self.removed_tab_ids.push(key);
                }
            }
        }
        self.tabs.clear();
        self.tabs.push(kept);
        self.active_tab = 0;
        self.state_dirty = true;
        self.user_state_mutated = true;
        true
    }

    pub fn close_tabs_to_right(&mut self, index: usize) -> bool {
        if index + 1 >= self.tabs.len() {
            return false;
        }
        let right_count = self.tabs.len() - (index + 1);
        for _ in 0..right_count {
            let closed_loc = {
                let tab = self.tabs.last().expect("non-empty");
                location_of(&tab.panes[tab.active_pane])
            };
            self.tabs.pop();
            self.record_closed_tab_location(&closed_loc);
            let still_open_left = self.tabs[..=index].iter().any(|tab| {
                let loc = location_of(&tab.panes[tab.active_pane]);
                Self::same_location(&loc, &closed_loc)
            });
            if !still_open_left {
                let key = tab_tombstone_key(&closed_loc);
                if !self
                    .removed_tab_ids
                    .iter()
                    .any(|existing| windows_path_equal(existing, &key))
                {
                    self.removed_tab_ids.push(key);
                }
            }
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.state_dirty = true;
        self.user_state_mutated = true;
        true
    }

    pub fn switch_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        self.active_tab = index;
        true
    }

    pub fn reopen_closed_tab(&mut self) -> bool {
        let Some(location) = self.state.recently_closed_tabs.pop_front() else {
            return false;
        };
        self.open_tab(location);
        self.state_dirty = true;
        self.user_state_mutated = true;
        true
    }

    pub fn enable_dual_pane(&mut self) {
        if !self.is_dual_pane() {
            let loc = location_of(self.active_context());
            self.tabs[self.active_tab]
                .panes
                .push(Self::make_context(&loc));
        }
    }

    pub fn disable_dual_pane(&mut self) {
        let tab = &mut self.tabs[self.active_tab];
        if tab.panes.len() != 2 {
            return;
        }
        let kept = tab.panes[tab.active_pane].clone();
        tab.panes = vec![kept];
        tab.active_pane = 0;
    }

    pub fn activate_pane(&mut self, index: usize) {
        let tab = &mut self.tabs[self.active_tab];
        if index < tab.panes.len() {
            tab.active_pane = index;
        }
    }

    #[must_use]
    pub fn other_pane_path(&self) -> Option<&str> {
        let tab = &self.tabs[self.active_tab];
        if tab.panes.len() != 2 {
            return None;
        }
        Some(&tab.panes[1 - tab.active_pane].current_path)
    }

    pub fn add_bookmark(&mut self, path: &str, display_name: &str) {
        if path.is_empty() {
            return;
        }
        if self
            .state
            .bookmarks
            .iter()
            .any(|b| windows_path_equal(&b.path, path))
        {
            return;
        }
        let name = if display_name.is_empty() {
            display_path_leaf_with_resolver(path, |_| String::new())
        } else {
            display_name.to_owned()
        };
        self.state.bookmarks.push(Bookmark {
            path: path.to_owned(),
            display_name: name,
        });
        self.removed_bookmark_paths
            .retain(|removed| !windows_path_equal(removed, path));
        self.state_dirty = true;
        self.user_state_mutated = true;
    }

    pub fn rename_bookmark(&mut self, index: usize, name: &str) -> bool {
        if index >= self.state.bookmarks.len() || name.is_empty() {
            return false;
        }
        self.state.bookmarks[index].display_name = name.to_owned();
        self.state_dirty = true;
        self.user_state_mutated = true;
        true
    }

    pub fn reorder_bookmark(&mut self, from: usize, to: usize) -> bool {
        if from >= self.state.bookmarks.len() || to >= self.state.bookmarks.len() {
            return false;
        }
        let bookmark = self.state.bookmarks.remove(from);
        self.state.bookmarks.insert(to, bookmark);
        self.state_dirty = true;
        self.user_state_mutated = true;
        true
    }

    pub fn remove_bookmark(&mut self, index: usize) -> bool {
        if index >= self.state.bookmarks.len() {
            return false;
        }
        let removed = self.state.bookmarks.remove(index);
        self.removed_bookmark_paths.push(removed.path);
        self.state_dirty = true;
        self.user_state_mutated = true;
        true
    }

    #[must_use]
    pub const fn has_pending_state_save(&self) -> bool {
        self.state_dirty
    }

    pub fn mark_state_dirty(&mut self) {
        self.state_dirty = true;
        self.user_state_mutated = true;
    }

    #[must_use]
    pub const fn state(&self) -> &WorkspaceState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut WorkspaceState {
        &mut self.state
    }

    pub fn set_window_geometry(
        &mut self,
        left: i32,
        top: i32,
        width: i32,
        height: i32,
        maximized: bool,
    ) {
        self.state.has_window_rect = width > 0 && height > 0;
        self.state.window_left = left;
        self.state.window_top = top;
        self.state.window_width = width;
        self.state.window_height = height;
        self.state.window_maximized = maximized;
        self.state_dirty = true;
    }

    pub fn capture_open_tabs_for_persistence(&mut self) {
        let count = self.tabs.len();
        self.state.open_tabs.clear();
        for i in 0..count {
            self.state.open_tabs.push(self.tab_location(i));
        }
        self.state.saved_active_tab = self.active_tab;
        self.state_dirty = true;
    }

    pub fn restore_open_tabs_from_state(&mut self) -> bool {
        if self.state.open_tabs.is_empty() {
            return false;
        }
        self.tabs = self
            .state
            .open_tabs
            .iter()
            .map(|loc| Tab {
                panes: vec![Self::make_context(loc)],
                active_pane: 0,
            })
            .collect();
        self.active_tab = self.state.saved_active_tab.min(self.tabs.len() - 1);
        true
    }

    /// Prepares the merged `WorkspaceState` for persistence without performing file I/O.
    #[must_use]
    pub fn prepare_flush_state(
        &mut self,
        on_disk: Option<(&WorkspaceState, &str)>,
    ) -> Option<WorkspaceState> {
        let current_path = self.active_context().current_path.clone();
        let is_home = self.active_context().is_home_location;
        if self.state.last_location != current_path || self.state.last_location_is_home != is_home {
            self.state.last_location = current_path;
            self.state.last_location_is_home = is_home;
            if self.load_status != WorkspaceLoadStatus::Failed || self.user_state_mutated {
                self.state_dirty = true;
            }
        }
        if !self.state_dirty {
            return None;
        }
        if self.load_status == WorkspaceLoadStatus::Failed && !self.user_state_mutated {
            return None;
        }

        for prev_query in &self.persisted_saved_searches {
            if !self.state.saved_searches.contains(prev_query)
                && !self.removed_saved_search_queries.contains(prev_query)
            {
                self.removed_saved_search_queries.push(prev_query.clone());
            }
        }
        let current_searches = &self.state.saved_searches;
        self.removed_saved_search_queries
            .retain(|q| !current_searches.contains(q));

        let effective = match on_disk {
            Some((disk_state, disk_doc)) if disk_doc != self.persisted_document => {
                merge_workspace_state_for_write(
                    disk_state,
                    &self.state,
                    &self.removed_bookmark_paths,
                    &self.removed_tab_ids,
                    &self.removed_saved_search_queries,
                )
            }
            _ => self.state.clone(),
        };
        Some(effective)
    }

    pub fn mark_flushed(&mut self, written_state: &WorkspaceState, written_document: String) {
        self.state_dirty = false;
        self.persisted_document = written_document;
        self.persisted_saved_searches = written_state.saved_searches.clone();
    }
}

// ---------------------------------------------------------------------------
// Workspace JSON serialization, deserialization & merge policy
// ---------------------------------------------------------------------------

#[must_use]
pub fn serialize_state(state: &WorkspaceState) -> String {
    use serde_json::{Map, Value, json};

    let mut root = Map::new();
    root.insert("version".to_owned(), json!(1));
    root.insert("lastLocation".to_owned(), json!(state.last_location));
    root.insert(
        "lastLocationIsHome".to_owned(),
        json!(state.last_location_is_home),
    );
    root.insert(
        "sidebarCollapsed".to_owned(),
        json!(state.sidebar_collapsed),
    );
    root.insert("drivesCollapsed".to_owned(), json!(state.drives_collapsed));
    root.insert(
        "knownFoldersCollapsed".to_owned(),
        json!(state.known_folders_collapsed),
    );
    root.insert(
        "bookmarksCollapsed".to_owned(),
        json!(state.bookmarks_collapsed),
    );

    let bookmarks: Vec<Value> = state
        .bookmarks
        .iter()
        .map(|b| json!({"path": b.path, "displayName": b.display_name}))
        .collect();
    root.insert("bookmarks".to_owned(), Value::Array(bookmarks));

    let loc_to_json = |loc: &NavigationLocation| -> Value {
        if loc.is_home() {
            json!({"kind": "home"})
        } else {
            Value::String(loc.path().to_owned())
        }
    };

    let closed_tabs: Vec<Value> = state.recently_closed_tabs.iter().map(loc_to_json).collect();
    root.insert("recentlyClosedTabs".to_owned(), Value::Array(closed_tabs));

    let recent_folders: Vec<Value> = state
        .recent_folders
        .iter()
        .map(|f| Value::String(f.clone()))
        .collect();
    root.insert("recentFolders".to_owned(), Value::Array(recent_folders));

    if state.has_window_rect {
        root.insert("windowLeft".to_owned(), json!(state.window_left));
        root.insert("windowTop".to_owned(), json!(state.window_top));
        root.insert("windowWidth".to_owned(), json!(state.window_width));
        root.insert("windowHeight".to_owned(), json!(state.window_height));
        root.insert("windowMaximized".to_owned(), json!(state.window_maximized));
    }

    if !state.open_tabs.is_empty() {
        root.insert("savedActiveTab".to_owned(), json!(state.saved_active_tab));
        let open_tabs: Vec<Value> = state.open_tabs.iter().map(loc_to_json).collect();
        root.insert("openTabs".to_owned(), Value::Array(open_tabs));
    }

    if !state.saved_searches.is_empty() {
        let searches: Vec<Value> = state
            .saved_searches
            .iter()
            .map(|s| Value::String(s.clone()))
            .collect();
        root.insert("savedSearches".to_owned(), Value::Array(searches));
    }

    serde_json::to_string_pretty(&Value::Object(root)).unwrap_or_default()
}

#[must_use]
pub fn deserialize_state(json: &str) -> Option<WorkspaceState> {
    let val: serde_json::Value = serde_json::from_str(json).ok()?;
    let obj = val.as_object()?;
    if obj.get("version").and_then(|v| v.as_u64()) != Some(1) {
        return None;
    }

    let mut out = WorkspaceState {
        sidebar_collapsed: obj
            .get("sidebarCollapsed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        drives_collapsed: obj
            .get("drivesCollapsed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        known_folders_collapsed: obj
            .get("knownFoldersCollapsed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        bookmarks_collapsed: obj
            .get("bookmarksCollapsed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        last_location: obj
            .get("lastLocation")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        last_location_is_home: obj
            .get("lastLocationIsHome")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        window_maximized: obj
            .get("windowMaximized")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        ..Default::default()
    };

    if let (Some(w), Some(h)) = (
        obj.get("windowWidth").and_then(|v| v.as_i64()),
        obj.get("windowHeight").and_then(|v| v.as_i64()),
    ) && w >= 480
        && h >= 360
    {
        out.has_window_rect = true;
        out.window_width = w as i32;
        out.window_height = h as i32;
        out.window_left = obj.get("windowLeft").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        out.window_top = obj.get("windowTop").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    }

    if let Some(saved_tab) = obj.get("savedActiveTab").and_then(|v| v.as_u64()) {
        out.saved_active_tab = saved_tab as usize;
    }

    if let Some(bookmarks) = obj.get("bookmarks").and_then(|v| v.as_array()) {
        for item in bookmarks {
            if let (Some(path), Some(display_name)) = (
                item.get("path").and_then(|v| v.as_str()),
                item.get("displayName").and_then(|v| v.as_str()),
            ) {
                out.bookmarks.push(Bookmark {
                    path: path.to_owned(),
                    display_name: display_name.to_owned(),
                });
            }
        }
    }

    let parse_loc = |item: &serde_json::Value| -> Option<NavigationLocation> {
        if let Some(s) = item.as_str() {
            return Some(NavigationLocation::from_path(s));
        }
        let m = item.as_object()?;
        let kind = m.get("kind").and_then(|v| v.as_str())?;
        if kind == "home" {
            Some(NavigationLocation::home())
        } else {
            let p = m.get("path").and_then(|v| v.as_str()).unwrap_or_default();
            Some(NavigationLocation::from_path(p))
        }
    };

    if let Some(closed) = obj.get("recentlyClosedTabs").and_then(|v| v.as_array()) {
        for item in closed.iter().take(K_MAX_RECENTLY_CLOSED_TABS) {
            if let Some(loc) = parse_loc(item) {
                out.recently_closed_tabs.push_back(loc);
            }
        }
    }

    if let Some(open) = obj.get("openTabs").and_then(|v| v.as_array()) {
        for item in open.iter().take(K_MAX_OPEN_TABS_PERSISTED) {
            if let Some(loc) = parse_loc(item) {
                out.open_tabs.push(loc);
            }
        }
    }

    if let Some(recents) = obj.get("recentFolders").and_then(|v| v.as_array()) {
        for item in recents.iter().take(K_MAX_RECENT_FOLDERS_PERSISTED) {
            if let Some(s) = item.as_str() {
                out.recent_folders.push_back(s.to_owned());
            }
        }
    }

    if let Some(searches) = obj.get("savedSearches").and_then(|v| v.as_array()) {
        for item in searches.iter().take(32) {
            if let Some(s) = item.as_str() {
                out.saved_searches.push(s.to_owned());
            }
        }
    }

    Some(out)
}

#[must_use]
pub fn merge_workspace_state_for_write(
    on_disk: &WorkspaceState,
    writer: &WorkspaceState,
    removed_bookmark_paths: &[String],
    removed_tab_ids: &[String],
    removed_saved_search_queries: &[String],
) -> WorkspaceState {
    let mut merged = writer.clone();

    let is_bookmark_tombstoned = |path: &str| {
        removed_bookmark_paths
            .iter()
            .any(|removed| windows_path_equal(removed, path))
    };
    for bm in &on_disk.bookmarks {
        if is_bookmark_tombstoned(&bm.path) {
            continue;
        }
        if !merged
            .bookmarks
            .iter()
            .any(|existing| windows_path_equal(&existing.path, &bm.path))
        {
            merged.bookmarks.push(bm.clone());
        }
    }

    for folder in &on_disk.recent_folders {
        if merged.recent_folders.len() >= K_MAX_RECENT_FOLDERS_PERSISTED {
            break;
        }
        if !merged
            .recent_folders
            .iter()
            .any(|existing| RecentFolderHistory::equivalent(existing, folder))
        {
            merged.recent_folders.push_back(folder.clone());
        }
    }

    for tab in &on_disk.recently_closed_tabs {
        if merged.recently_closed_tabs.len() >= K_MAX_RECENTLY_CLOSED_TABS {
            break;
        }
        if !merged.recently_closed_tabs.contains(tab) {
            merged.recently_closed_tabs.push_back(tab.clone());
        }
    }

    let is_tab_tombstoned = |loc: &NavigationLocation| {
        let key = tab_tombstone_key(loc);
        removed_tab_ids.iter().any(|removed| {
            if windows_path_equal(removed, &key) {
                return true;
            }
            if loc.is_file_system() && !loc.path().is_empty() {
                if windows_path_equal(removed, &format!("fs:{}", loc.path())) {
                    return true;
                }
                return windows_path_equal(removed, loc.path());
            }
            false
        })
    };

    for tab in &on_disk.open_tabs {
        if merged.open_tabs.len() >= K_MAX_OPEN_TABS_PERSISTED {
            break;
        }
        if is_tab_tombstoned(tab) {
            continue;
        }
        if !merged
            .open_tabs
            .iter()
            .any(|existing| NavigationWorkspace::same_location(existing, tab))
        {
            merged.open_tabs.push(tab.clone());
        }
    }

    for query in &on_disk.saved_searches {
        if merged.saved_searches.len() >= 32 {
            break;
        }
        if removed_saved_search_queries.contains(query) {
            continue;
        }
        if !merged.saved_searches.contains(query) {
            merged.saved_searches.push(query.clone());
        }
    }

    merged
}

// ---------------------------------------------------------------------------
// Pure navigation path parsing & parent calculation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedPath {
    pub path: String,
    pub error: String,
}

#[must_use]
pub fn is_absolute_navigation_path(path: &str) -> bool {
    if path.starts_with("\\\\.\\") {
        return false;
    }
    let b = path.as_bytes();
    if path.starts_with("\\\\?\\") {
        let extended_drive =
            b.len() >= 7 && b[4].is_ascii_alphabetic() && b[5] == b':' && b[6] == b'\\';
        let extended_unc = path.starts_with("\\\\?\\UNC\\");
        return extended_drive || extended_unc;
    }
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
        || (b.len() >= 3 && b[0] == b'\\' && b[1] == b'\\' && b[2] != b'\\')
}

/// Resolves `.`, `..` and repeated separators in an absolute path. The folder is opened with a
/// `\\?\` prefix, and Windows takes such a path literally.
fn resolve_path_segments(path: &str) -> String {
    let unc = path.starts_with("\\\\");
    let mut segments = path.split('\\').filter(|segment| !segment.is_empty());
    let root_len = if unc { 2 } else { 1 };
    let root: Vec<&str> = segments.by_ref().take(root_len).collect();
    let mut below: Vec<&str> = Vec::new();
    for segment in segments {
        match segment {
            "." => {}
            ".." => {
                below.pop();
            }
            name => below.push(name),
        }
    }
    let mut out = String::with_capacity(path.len());
    if unc {
        out.push_str("\\\\");
    }
    out.push_str(&root.join("\\"));
    if !unc || !below.is_empty() {
        out.push('\\');
    }
    out.push_str(&below.join("\\"));
    out
}

#[must_use]
pub fn parse_navigation_path_with<E>(input: &str, mut expand_env: E) -> ParsedPath
where
    E: FnMut(&str) -> String,
{
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return ParsedPath {
            path: String::new(),
            error: "Enter an absolute path.".to_owned(),
        };
    }
    let mut value = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    };
    if value.eq_ignore_ascii_case("This PC") {
        return ParsedPath::default();
    }
    value = expand_env(&value).replace('/', "\\");
    if let [letter, b':'] = value.as_bytes()
        && letter.is_ascii_alphabetic()
    {
        value.push('\\');
    }
    let extended_path = value.starts_with("\\\\?\\");
    if value.starts_with("\\\\.\\") {
        return ParsedPath {
            path: String::new(),
            error: "Device paths are not valid navigation targets.".to_owned(),
        };
    }
    if !is_absolute_navigation_path(&value) {
        return ParsedPath {
            path: String::new(),
            error: "Paths must begin with a drive or UNC root.".to_owned(),
        };
    }
    let reserved_start = if extended_path { 4 } else { 0 };
    if value[reserved_start..].contains(['<', '>', '|', '?', '*']) {
        return ParsedPath {
            path: String::new(),
            error: "The path contains reserved characters.".to_owned(),
        };
    }
    if !extended_path {
        value = resolve_path_segments(&value);
    }
    ParsedPath {
        path: value,
        error: String::new(),
    }
}

#[must_use]
pub fn parse_navigation_path(input: &str) -> ParsedPath {
    parse_navigation_path_with(input, |s| s.to_owned())
}

#[must_use]
pub fn resolve_initial_navigation_location<F>(
    restore_previous_session: bool,
    state: &WorkspaceState,
    startup_location: &str,
    mut path_accessible: F,
) -> NavigationLocation
where
    F: FnMut(&str) -> bool,
{
    if restore_previous_session && state.last_location_is_home {
        return NavigationLocation::home();
    }
    if restore_previous_session && !state.last_location.is_empty() {
        let parsed = parse_navigation_path(&state.last_location);
        if parsed.error.is_empty() && !parsed.path.is_empty() && path_accessible(&parsed.path) {
            return NavigationLocation::from_path(parsed.path);
        }
    }
    if !startup_location.is_empty() {
        let parsed = parse_navigation_path(startup_location);
        if parsed.error.is_empty() {
            return NavigationLocation::from_path(parsed.path);
        }
    }
    NavigationLocation::from_path("")
}

#[must_use]
pub fn parent_navigation_path(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let mut normalized = path.to_owned();
    let nb = normalized.as_bytes();
    let extended_drive = normalized.starts_with("\\\\?\\")
        && nb.len() >= 7
        && nb[4].is_ascii_alphabetic()
        && nb[5] == b':'
        && nb[6] == b'\\';
    if extended_drive {
        while normalized.len() > 7 && normalized.ends_with('\\') {
            normalized.pop();
        }
        if normalized.len() == 7 {
            return Some(String::new());
        }
        let slash = normalized.rfind('\\')?;
        if slash < 6 {
            return Some(String::new());
        }
        return Some(normalized[..if slash == 6 { 7 } else { slash }].to_owned());
    }

    while normalized.len() > 3 && (normalized.ends_with('\\') || normalized.ends_with('/')) {
        normalized.pop();
    }

    if let Some(rest) = normalized.strip_prefix("\\\\?\\UNC\\") {
        let Some(server_rel) = rest.find('\\') else {
            return Some(String::new());
        };
        let server_end = 8 + server_rel;
        let Some(share_rel) = normalized[server_end + 1..].find('\\') else {
            return Some(String::new());
        };
        let share_end = server_end + 1 + share_rel;
        if normalized.len() == share_end {
            return Some(String::new());
        }
        let slash = normalized.rfind('\\')?;
        if slash < share_end {
            return Some(String::new());
        }
        return Some(normalized[..slash].to_owned());
    }

    let nb = normalized.as_bytes();
    if nb.len() == 3 && nb[0].is_ascii_alphabetic() && nb[1] == b':' && nb[2] == b'\\' {
        return Some(String::new());
    }

    if let Some(rest) = normalized.strip_prefix("\\\\") {
        let Some(server_rel) = rest.find('\\') else {
            return Some(String::new());
        };
        let server_end = 2 + server_rel;
        let Some(share_rel) = normalized[server_end + 1..].find('\\') else {
            return Some(String::new());
        };
        let share_end = server_end + 1 + share_rel;
        if normalized.len() == share_end {
            return Some(String::new());
        }
        let slash = normalized.rfind('\\')?;
        if slash < share_end {
            return Some(String::new());
        }
        return Some(normalized[..slash].to_owned());
    }

    let slash = normalized.rfind(['\\', '/'])?;
    if slash == 2 && normalized.as_bytes().get(1) == Some(&b':') {
        return Some(normalized[..=slash].to_owned());
    }
    if slash == 0 {
        return None;
    }
    Some(normalized[..slash].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_invariant_recents_and_workspace_roundtrip() {
        let home = NavigationLocation::home();
        assert!(home.is_home());
        assert_eq!(home.path(), "");

        let mut recents = VecDeque::new();
        RecentFolderHistory::record(&mut recents, r"C:\Work\Alpha");
        RecentFolderHistory::record(&mut recents, r"C:\Work\Beta");
        RecentFolderHistory::record(&mut recents, r"c:\work\alpha\");
        assert_eq!(recents.len(), 2);
        assert_eq!(recents[0], r"C:\Work\Alpha"); // first-seen spelling preserved

        let mut ws = NavigationWorkspace::new(r"C:\Start");
        ws.open_home_tab();
        assert!(ws.active_context().is_home_location);
        assert_eq!(ws.breadcrumbs()[0].label, "Home");
        assert!(ws.close_active_tab());
        assert!(ws.reopen_closed_tab());
        assert!(ws.active_context().is_home_location);

        ws.capture_open_tabs_for_persistence();
        let json = serialize_state(ws.state());
        let decoded = deserialize_state(&json).unwrap();
        assert_eq!(decoded.open_tabs.len(), 2);
        assert!(decoded.open_tabs[1].is_home());

        assert_eq!(parent_navigation_path(r"\\server"), Some(String::new()));
        assert_eq!(
            parent_navigation_path(r"\\?\UNC\server"),
            Some(String::new())
        );
        assert_eq!(
            parent_navigation_path(r"\\?\UNC\server\share\"),
            Some(String::new())
        );
    }
}
