//! Headless membership of Settings dialog controls per tab (`SettingsPages.h`).

use bitflags::bitflags;

#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsPage {
    #[default]
    General = 0,
    Search = 1,
    Navigation = 2,
    Indexing = 3,
    Storage = 4,
    Shortcuts = 5,
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct SettingsPageControls: u64 {
        const THEME_LABEL           = 1 << 0;
        const THEME_COMBO           = 1 << 1;
        const DENSITY_LABEL         = 1 << 2;
        const DENSITY_COMBO         = 1 << 3;
        const PREVIEW_CHECK         = 1 << 4;
        const PREVIEW_SIZE_LABEL    = 1 << 5;
        const PREVIEW_SIZE_EDIT     = 1 << 6;
        const SEARCH_SCOPE          = 1 << 7;
        const RETAIN_HISTORY        = 1 << 8;
        const STARTUP_LABEL         = 1 << 9;
        const STARTUP_PATH          = 1 << 10;
        const RESTORE_SESSION       = 1 << 11;
        const VOLUME_LIST           = 1 << 12;
        const RULE_LIST             = 1 << 13;
        const STATUS_DETAIL         = 1 << 14;
        const ADD_RULE              = 1 << 15;
        const EXCLUDE_RULE          = 1 << 16;
        const REMOVE_RULE           = 1 << 17;
        const MOVE_UP               = 1 << 18;
        const MOVE_DOWN             = 1 << 19;
        const PAUSE_ALL             = 1 << 20;
        const PAUSE_RESUME          = 1 << 21;
        const ADD_TO_INDEXING       = 1 << 22;
        const CATEGORY_LIST         = 1 << 23;
        const ADD_CATEGORY          = 1 << 24;
        const REMOVE_CATEGORY       = 1 << 25;
        const SHORTCUT_LIST         = 1 << 26;
        const RESET_SHORTCUTS       = 1 << 27;
        const APPEARANCE_HEADER     = 1 << 28;
        const APPEARANCE_HINT       = 1 << 29;
        const PREVIEW_HEADER        = 1 << 30;
        const PREVIEW_SIZE_HINT     = 1 << 31;
        const VIEW_MODE_LABEL       = 1 << 32;
        const VIEW_MODE_COMBO       = 1 << 33;
        const SEARCH_SCOPE_LABEL    = 1 << 34;
        const STARTUP_BROWSE        = 1 << 35;
        const SHOW_HIDDEN           = 1 << 36;
        const FOLDERS_FIRST         = 1 << 37;
        const NATURAL_SORT          = 1 << 38;
        const TERMINAL_LABEL        = 1 << 39;
        const TERMINAL_COMBO        = 1 << 40;
        const VACUUM_INTERVAL_LABEL = 1 << 41;
        const VACUUM_INTERVAL_EDIT  = 1 << 42;
        const VACUUM_GROWTH_LABEL   = 1 << 43;
        const VACUUM_GROWTH_EDIT    = 1 << 44;
    }
}

#[must_use]
pub const fn settings_page_visible_controls(page_index: usize) -> SettingsPageControls {
    match page_index {
        0 => SettingsPageControls::from_bits_truncate(
            SettingsPageControls::THEME_LABEL.bits()
                | SettingsPageControls::THEME_COMBO.bits()
                | SettingsPageControls::DENSITY_LABEL.bits()
                | SettingsPageControls::DENSITY_COMBO.bits()
                | SettingsPageControls::VIEW_MODE_LABEL.bits()
                | SettingsPageControls::VIEW_MODE_COMBO.bits()
                | SettingsPageControls::PREVIEW_CHECK.bits()
                | SettingsPageControls::PREVIEW_SIZE_LABEL.bits()
                | SettingsPageControls::PREVIEW_SIZE_EDIT.bits()
                | SettingsPageControls::APPEARANCE_HEADER.bits()
                | SettingsPageControls::APPEARANCE_HINT.bits()
                | SettingsPageControls::PREVIEW_HEADER.bits()
                | SettingsPageControls::PREVIEW_SIZE_HINT.bits(),
        ),
        1 => SettingsPageControls::from_bits_truncate(
            SettingsPageControls::SEARCH_SCOPE_LABEL.bits()
                | SettingsPageControls::SEARCH_SCOPE.bits()
                | SettingsPageControls::RETAIN_HISTORY.bits(),
        ),
        2 => SettingsPageControls::from_bits_truncate(
            SettingsPageControls::STARTUP_LABEL.bits()
                | SettingsPageControls::STARTUP_PATH.bits()
                | SettingsPageControls::STARTUP_BROWSE.bits()
                | SettingsPageControls::RESTORE_SESSION.bits()
                | SettingsPageControls::SHOW_HIDDEN.bits()
                | SettingsPageControls::FOLDERS_FIRST.bits()
                | SettingsPageControls::NATURAL_SORT.bits()
                | SettingsPageControls::TERMINAL_LABEL.bits()
                | SettingsPageControls::TERMINAL_COMBO.bits(),
        ),
        3 => SettingsPageControls::from_bits_truncate(
            SettingsPageControls::VOLUME_LIST.bits()
                | SettingsPageControls::RULE_LIST.bits()
                | SettingsPageControls::STATUS_DETAIL.bits()
                | SettingsPageControls::ADD_RULE.bits()
                | SettingsPageControls::EXCLUDE_RULE.bits()
                | SettingsPageControls::REMOVE_RULE.bits()
                | SettingsPageControls::MOVE_UP.bits()
                | SettingsPageControls::MOVE_DOWN.bits()
                | SettingsPageControls::PAUSE_ALL.bits()
                | SettingsPageControls::PAUSE_RESUME.bits()
                | SettingsPageControls::ADD_TO_INDEXING.bits()
                | SettingsPageControls::VACUUM_INTERVAL_LABEL.bits()
                | SettingsPageControls::VACUUM_INTERVAL_EDIT.bits()
                | SettingsPageControls::VACUUM_GROWTH_LABEL.bits()
                | SettingsPageControls::VACUUM_GROWTH_EDIT.bits(),
        ),
        4 => SettingsPageControls::from_bits_truncate(
            SettingsPageControls::CATEGORY_LIST.bits()
                | SettingsPageControls::ADD_CATEGORY.bits()
                | SettingsPageControls::REMOVE_CATEGORY.bits(),
        ),
        5 => SettingsPageControls::from_bits_truncate(
            SettingsPageControls::SHORTCUT_LIST.bits()
                | SettingsPageControls::RESET_SHORTCUTS.bits(),
        ),
        _ => SettingsPageControls::empty(),
    }
}

#[must_use]
pub const fn settings_control_on_page(control: SettingsPageControls, page_index: usize) -> bool {
    settings_page_visible_controls(page_index).intersects(control)
}
