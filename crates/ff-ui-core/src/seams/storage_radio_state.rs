//! Pure state seam for Storage Analysis mode radios (`StorageRadioState.h`).

pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_GROUP: u32 = 0x0002_0000;
pub const WS_TABSTOP: u32 = 0x0001_0000;
pub const BS_PUSHBUTTON: u32 = 0x0000_0000;
pub const BS_AUTORADIOBUTTON: u32 = 0x0000_0009;

pub const K_STORAGE_MODE_COUNT: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageRadioVisualState {
    Rest,
    Pressed,
    Checked,
    CheckedPressed,
    Focused,
    CheckedFocused,
    Disabled,
    DisabledChecked,
}

#[must_use]
pub const fn storage_push_button_style() -> u32 {
    WS_CHILD | WS_TABSTOP | BS_PUSHBUTTON
}

#[must_use]
pub const fn storage_mode_radio_style(index: usize) -> u32 {
    WS_CHILD | BS_AUTORADIOBUTTON | if index == 0 { WS_TABSTOP | WS_GROUP } else { 0 }
}

#[must_use]
pub const fn storage_mode_has_tab_stop(index: usize) -> bool {
    index == 0
}

#[must_use]
pub const fn resolve_storage_radio_visual_state(
    checked: bool,
    pressed: bool,
    focused: bool,
    disabled: bool,
) -> StorageRadioVisualState {
    if disabled {
        return if checked {
            StorageRadioVisualState::DisabledChecked
        } else {
            StorageRadioVisualState::Disabled
        };
    }
    if checked {
        if pressed {
            return StorageRadioVisualState::CheckedPressed;
        }
        if focused {
            return StorageRadioVisualState::CheckedFocused;
        }
        return StorageRadioVisualState::Checked;
    }
    if pressed {
        return StorageRadioVisualState::Pressed;
    }
    if focused {
        return StorageRadioVisualState::Focused;
    }
    StorageRadioVisualState::Rest
}
