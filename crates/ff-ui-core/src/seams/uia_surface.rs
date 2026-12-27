//! Pure UIA projection seam between providers and rendered surfaces (`UiaSurface.h`).

use super::uia_identity::{uia_hash_str, uia_item_identity_hash, uia_search_identity_hash};
use super::uia_lifetime::UiaOwnerStatePtr;
use super::window_probe::WindowId;

pub const K_UIA_HOME_SECTION_PINNED: i32 = 0;
pub const K_UIA_HOME_SECTION_RECENT_FOLDERS: i32 = 1;
pub const K_UIA_HOME_SECTION_RECENT_SEARCHES: i32 = 2;
pub const K_UIA_HOME_SECTION_COMMON_LOCATIONS: i32 = 3;
pub const K_UIA_HOME_SECTION_QUICK_ACTIONS: i32 = 4;

pub const K_UIA_HOME_FOCUS_NONE: i32 = 0;
pub const K_UIA_HOME_FOCUS_ITEM: i32 = 1;
pub const K_UIA_HOME_FOCUS_CLEAR_RECENT_FOLDERS: i32 = 2;
pub const K_UIA_HOME_FOCUS_CLEAR_RECENT_SEARCHES: i32 = 3;

pub const K_UIA_HOME_CLEAR_RECENT_FOLDERS: i32 = 0;
pub const K_UIA_HOME_CLEAR_RECENT_SEARCHES: i32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiaColumnStatus {
    #[default]
    Current,
    Loading,
    Unavailable,
    Empty,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct UiaViewGeometry {
    pub origin_x_dip: f32,
    pub origin_y_dip: f32,
    pub width_dip: f32,
    pub height_dip: f32,
    pub dpi_scale: f32,
    pub h_scroll0_dip: f32,
    pub h_scroll1_dip: f32,
    pub window: WindowId,
    pub keyboard_focus: bool,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiaColumnInfo {
    pub path: String,
    pub display_path: String,
    pub item_count: usize,
    pub status: UiaColumnStatus,
    pub status_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiaItemInfo {
    pub name: String,
    pub is_directory: bool,
    pub size_bytes: u64,
    pub attributes: u32,
    pub volume_row_id: i64,
    pub file_id_low: u64,
    pub file_id_high: u64,
    pub full_path: String,
    pub display_full_path: String,
    pub selected: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiaBrowseActionKind {
    #[default]
    Select,
    AddSelection,
    RemoveSelection,
    FocusItem,
    Invoke,
    ScrollItem,
    FocusRoot,
    FocusColumn,
    FocusPane,
}

#[derive(Debug, Clone, Default)]
pub struct UiaBrowseActionRequest {
    pub kind: UiaBrowseActionKind,
    pub pane: i32,
    pub column: i32,
    pub row: i32,
    pub path_hash: u64,
    pub item_hash: u64,
    pub owner_lifetime: Option<UiaOwnerStatePtr>,
    pub fragment_lifetime: Option<UiaOwnerStatePtr>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UiaHomeItemInfo {
    pub section_kind: i32,
    pub index_in_section: i32,
    pub global_index: i32,
    pub primary: String,
    pub secondary: String,
    pub value: String,
    pub enabled: bool,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct UiaHomeSectionInfo {
    pub section_kind: i32,
    pub item_count: usize,
    pub first_global_index: usize,
    pub header_x: f32,
    pub header_y: f32,
    pub header_width: f32,
    pub header_height: f32,
    pub clear_affordance: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiaHomeActionKind {
    #[default]
    InvokeItem,
    ClearSection,
}

#[derive(Debug, Clone, Default)]
pub struct UiaHomeActionRequest {
    pub kind: UiaHomeActionKind,
    pub pane: i32,
    pub global_index: i32,
    pub section_kind: i32,
    pub index_in_section: i32,
    pub value_hash: u64,
    pub clear_kind: i32,
    pub owner_lifetime: Option<UiaOwnerStatePtr>,
    pub fragment_lifetime: Option<UiaOwnerStatePtr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct UiaHomeScrollInfo {
    pub column_count: usize,
    pub content_height_dip: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UiaSearchResultInfo {
    pub name: String,
    pub folder: String,
    pub display_folder: String,
    pub size_bytes: u64,
    pub modified_time: u64,
    pub is_directory: bool,
    pub volume_id: i64,
    pub id: u64,
    pub full_path: String,
    pub selected: bool,
    pub focused: bool,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub identity_hash: u64,
    pub description: String,
}

#[must_use]
pub fn semantic_list_item_identity(info: &UiaSearchResultInfo) -> u64 {
    if info.identity_hash != 0 {
        info.identity_hash
    } else {
        uia_search_identity_hash(info.volume_id, info.id, &info.folder, &info.name)
    }
}

pub trait UiaSurface {
    fn uia_geometry(&self) -> UiaViewGeometry {
        UiaViewGeometry::default()
    }
    fn uia_browse_content_active(&self) -> bool {
        true
    }
    fn uia_details_status(&self) -> String {
        String::new()
    }
    fn uia_pane_count(&self) -> usize {
        0
    }
    fn uia_active_pane(&self) -> usize {
        0
    }
    fn uia_pane_is_home(&self, _pane: usize) -> bool {
        false
    }
    fn uia_column_count(&self, _pane: usize) -> usize {
        0
    }
    fn uia_column_info_of(&self, _pane: usize, _col: usize) -> UiaColumnInfo {
        UiaColumnInfo::default()
    }
    fn uia_item_info_of(&self, _pane: usize, _col: usize, _row: usize) -> UiaItemInfo {
        UiaItemInfo::default()
    }
    fn uia_focused_column(&self, _pane: usize) -> usize {
        0
    }
    fn uia_focused_row(&self, _pane: usize, _column: usize) -> Option<usize> {
        None
    }
    fn uia_vertical_scroll(&self, _pane: usize) -> f32 {
        0.0
    }

    // Home surface
    fn uia_home_item_count(&self, _pane: usize) -> usize {
        0
    }
    fn uia_home_item_info_of(&self, _pane: usize, _global_index: usize) -> UiaHomeItemInfo {
        UiaHomeItemInfo::default()
    }
    fn uia_home_section_count(&self, _pane: usize) -> usize {
        0
    }
    fn uia_home_section_info_of(&self, _pane: usize, _section: usize) -> UiaHomeSectionInfo {
        UiaHomeSectionInfo::default()
    }
    fn uia_home_scroll_info_of(&self, _pane: usize) -> UiaHomeScrollInfo {
        UiaHomeScrollInfo::default()
    }
    fn uia_home_focus_target(&self, _pane: usize) -> i32 {
        K_UIA_HOME_FOCUS_NONE
    }
    fn uia_home_focus_index(&self, _pane: usize) -> Option<usize> {
        None
    }

    // Navigation actions
    fn uia_activate_pane(&mut self, _pane: usize) {}
    fn uia_select_item(&mut self, _pane: usize, _col: usize, _row: usize) {}
    fn uia_toggle_item(&mut self, _pane: usize, _col: usize, _row: usize) {}
    fn uia_range_select_item(&mut self, _pane: usize, _col: usize, _row: usize) {}
    fn uia_activate_item(&mut self, _pane: usize, _col: usize, _row: usize) {}
    fn uia_set_item_focus(&mut self, _pane: usize, _col: usize, _row: usize) {}
    fn uia_set_column_focus(&mut self, _pane: usize, _col: usize) {}
    fn uia_scroll_pane(&mut self, _pane: usize, _delta_x: f32, _delta_y: f32) {}
    fn uia_set_horizontal_scroll(&mut self, _pane: usize, _offset_dip: f32) {}
    fn uia_scroll_item_into_view(&mut self, _pane: usize, _col: usize, _row: usize) {}

    fn uia_dispatch_browse_action(&mut self, request: &UiaBrowseActionRequest) -> bool {
        let Some(owner) = &request.owner_lifetime else {
            return false;
        };
        if !owner.is_alive() {
            return false;
        }
        if request.kind == UiaBrowseActionKind::FocusRoot {
            return match &request.fragment_lifetime {
                None => true,
                Some(frag) => frag.is_alive() && self.uia_browse_content_active(),
            };
        }
        let Some(frag) = &request.fragment_lifetime else {
            return false;
        };
        if !frag.is_alive() || !self.uia_browse_content_active() {
            return false;
        }
        if request.pane < 0 {
            return false;
        }
        let pane = request.pane as usize;
        if pane >= self.uia_pane_count() {
            return false;
        }
        if request.kind == UiaBrowseActionKind::FocusPane {
            self.uia_activate_pane(pane);
            return true;
        }
        if self.uia_pane_is_home(pane) || request.column < 0 {
            return false;
        }
        let col = request.column as usize;
        if col >= self.uia_column_count(pane) {
            return false;
        }
        let column = self.uia_column_info_of(pane, col);
        if uia_hash_str(&column.path) != request.path_hash {
            return false;
        }
        if request.kind == UiaBrowseActionKind::FocusColumn {
            self.uia_set_column_focus(pane, col);
            return true;
        }
        if request.row < 0 {
            return false;
        }
        let row = request.row as usize;
        if row >= column.item_count {
            return false;
        }
        let item = self.uia_item_info_of(pane, col, row);
        if uia_item_identity_hash(
            item.volume_row_id,
            item.file_id_low,
            item.file_id_high,
            &item.full_path,
        ) != request.item_hash
        {
            return false;
        }
        match request.kind {
            UiaBrowseActionKind::Select => self.uia_select_item(pane, col, row),
            UiaBrowseActionKind::AddSelection => {
                if !item.selected {
                    self.uia_toggle_item(pane, col, row);
                }
            }
            UiaBrowseActionKind::RemoveSelection => {
                if item.selected {
                    self.uia_toggle_item(pane, col, row);
                }
            }
            UiaBrowseActionKind::FocusItem => self.uia_set_item_focus(pane, col, row),
            UiaBrowseActionKind::Invoke => self.uia_activate_item(pane, col, row),
            UiaBrowseActionKind::ScrollItem => self.uia_scroll_item_into_view(pane, col, row),
            UiaBrowseActionKind::FocusRoot
            | UiaBrowseActionKind::FocusColumn
            | UiaBrowseActionKind::FocusPane => return false,
        }
        true
    }

    // Home actions
    fn uia_activate_home_item(
        &mut self,
        _pane: usize,
        _global_index: usize,
        _open_in_new_tab: bool,
    ) {
    }
    fn uia_activate_home_clear(&mut self, _pane: usize, _clear_kind: i32) {}

    fn uia_dispatch_home_action(&mut self, request: &UiaHomeActionRequest) -> bool {
        let (Some(owner), Some(frag)) = (&request.owner_lifetime, &request.fragment_lifetime)
        else {
            return false;
        };
        if !owner.is_alive() || !frag.is_alive() || !self.uia_browse_content_active() {
            return false;
        }
        if request.pane < 0 {
            return false;
        }
        let pane = request.pane as usize;
        if pane >= self.uia_pane_count() || !self.uia_pane_is_home(pane) {
            return false;
        }
        if request.kind == UiaHomeActionKind::InvokeItem {
            if request.global_index < 0 {
                return false;
            }
            let global_index = request.global_index as usize;
            if global_index >= self.uia_home_item_count(pane) {
                return false;
            }
            let item = self.uia_home_item_info_of(pane, global_index);
            if !item.enabled
                || item.section_kind != request.section_kind
                || item.index_in_section != request.index_in_section
                || uia_hash_str(&item.value) != request.value_hash
            {
                return false;
            }
            self.uia_activate_home_item(pane, global_index, false);
            return true;
        }
        if request.clear_kind != K_UIA_HOME_CLEAR_RECENT_FOLDERS
            && request.clear_kind != K_UIA_HOME_CLEAR_RECENT_SEARCHES
        {
            return false;
        }
        let wanted_section = if request.clear_kind == K_UIA_HOME_CLEAR_RECENT_FOLDERS {
            K_UIA_HOME_SECTION_RECENT_FOLDERS
        } else {
            K_UIA_HOME_SECTION_RECENT_SEARCHES
        };
        if request.section_kind != wanted_section {
            return false;
        }
        for i in 0..self.uia_home_section_count(pane) {
            let section = self.uia_home_section_info_of(pane, i);
            if section.section_kind == wanted_section
                && section.clear_affordance
                && section.item_count > 0
            {
                self.uia_activate_home_clear(pane, request.clear_kind);
                return true;
            }
        }
        false
    }

    fn uia_set_home_focus_item(&mut self, _pane: usize, _global_index: usize) {}
    fn uia_set_home_focus_clear(&mut self, _pane: usize, _clear_kind: i32) {}
    fn uia_scroll_home_item_into_view(&mut self, _pane: usize, _global_index: usize) {}

    // Search surface
    fn uia_search_result_count(&self) -> usize {
        0
    }
    fn uia_search_result_info_of(&self, _index: usize) -> UiaSearchResultInfo {
        UiaSearchResultInfo::default()
    }
    fn uia_search_result_rect(&self, _index: usize) -> Option<ScreenRect> {
        None
    }
    fn uia_search_result_offscreen(&self, _index: usize) -> bool {
        true
    }
    fn uia_search_visible(&self) -> bool {
        false
    }
    fn uia_search_has_keyboard_focus(&self) -> bool {
        false
    }
    fn uia_search_window(&self) -> WindowId {
        WindowId::NULL
    }
    fn uia_list_set_focus(&mut self) {}
    fn uia_search_select_item(&mut self, _index: usize) {}
    fn uia_search_add_to_selection(&mut self, _index: usize) {}
    fn uia_search_remove_from_selection(&mut self, _index: usize) {}
    fn uia_search_set_focus_item(&mut self, _index: usize) {}
    fn uia_search_activate_item(&mut self, _index: usize) {}
    fn uia_search_scroll_into_view(&mut self, _index: usize) {}

    fn uia_list_dispatch_action(
        &mut self,
        index: usize,
        expected_identity: u64,
        action: u32,
    ) -> bool {
        if index >= self.uia_search_result_count()
            || semantic_list_item_identity(&self.uia_search_result_info_of(index))
                != expected_identity
        {
            return false;
        }
        match action {
            0 => self.uia_search_select_item(index),
            1 => self.uia_search_remove_from_selection(index),
            2 => self.uia_search_set_focus_item(index),
            3 => self.uia_search_scroll_into_view(index),
            4 => self.uia_search_activate_item(index),
            _ => return false,
        }
        true
    }

    fn uia_list_result_rect(&self, index: usize, identity: u64) -> Option<ScreenRect> {
        if index < self.uia_search_result_count()
            && semantic_list_item_identity(&self.uia_search_result_info_of(index)) == identity
        {
            self.uia_search_result_rect(index)
        } else {
            None
        }
    }

    fn uia_list_result_offscreen(&self, index: usize, identity: u64) -> bool {
        index >= self.uia_search_result_count()
            || semantic_list_item_identity(&self.uia_search_result_info_of(index)) != identity
            || self.uia_search_result_offscreen(index)
    }

    fn uia_list_header_count(&self) -> usize {
        0
    }
    fn uia_list_header_name(&self, _index: usize) -> String {
        String::new()
    }
    fn uia_list_header_rect(&self, _index: usize) -> Option<ScreenRect> {
        None
    }
    fn uia_list_invoke_header(&mut self, _index: usize) {}
    fn uia_list_header_identity(&self, index: usize) -> u64 {
        (index as u64) + 1
    }
    fn uia_list_dispatch_header(&mut self, index: usize, identity: u64) -> bool {
        if index >= self.uia_list_header_count() || self.uia_list_header_identity(index) != identity
        {
            return false;
        }
        self.uia_list_invoke_header(index);
        true
    }
}
