//! Every private window and thread message of the UI, in one place.
//!
//! Workers post results with these. Add a new message here with an unused offset; a
//! repeated or out-of-range offset does not compile.

use windows::Win32::UI::WindowsAndMessaging::WM_APP;

macro_rules! app_messages {
    ($($(#[$doc:meta])* $name:ident = $offset:literal;)+) => {
        $($(#[$doc])* pub const $name: u32 = WM_APP + $offset;)+
        const OFFSETS: &[u32] = &[$($offset),+];
    };
}

app_messages! {
    K_WM_APP_FILE_OPERATION_EVENT = 2;
    K_WM_APP_FILE_OPERATION_CONFLICT = 8;
    K_WM_APP_FILE_OPERATION_AVAILABILITY = 14;
    /// Posted to the owner `HWND` when the background worker finishes resolving an icon.
    WM_APP_ICON_READY = 27;
    K_WM_APP_FILE_OPERATION_REQUEST = 41;
    K_WM_APP_ENGINE_SNAPSHOT_CHANGED = 50;
    K_WM_APP_ENGINE_STATUS_CHANGED = 51;
    K_WM_APP_ENGINE_SEARCH_READY = 52;
    K_WM_APP_ENGINE_FOLDER_AGGREGATE = 53;
    K_WM_APP_LOCAL_SEARCH_READY = 54;
    K_WM_APP_ENGINE_DIRECTORY_ERROR = 55;
    K_WM_APP_FOLDER_WORKER_READY = 56;
    /// Posted to owner `HWND` when a background Windows Shell thumbnail finishes loading.
    WM_APP_THUMBNAIL_READY = 58;
    K_WM_APP_PREVIEW_READY = 60;
    K_MSG_PREVIEW_READY = 61;
    /// Posted to the host window when `GalleryView`'s background scan finishes.
    WM_APP_GALLERY_ITEMS_READY = 72;
    K_WM_APP_UIA_MUTATION = 75;
    K_WM_APP_SHELL_ACTION = 76;
    K_WM_APP_STORAGE_SCAN_EVENT = 77;
    K_WM_APP_ARCHIVE_DONE = 78;
    K_WM_APP_CHROME_EDIT_ACTION = 79;
    K_WM_APP_RENAME_EDIT_ACTION = 80;
    K_WM_APP_QUERY_DROP_TARGET = 81;
    K_WM_APP_UPDATE_DROP_FEEDBACK = 82;
    K_WM_APP_SETTINGS_CHANGED = 83;
    /// Another window saved pinned folders; `wParam` 1 means it also cleared the recent ones.
    K_WM_APP_SESSION_CHANGED = 84;
    K_WM_VOLUME_STATUS_READY = 91;
    K_WM_FINISH_CATEGORY_EDIT = 101;
    K_WM_FINISH_SHORTCUT_EDIT = 102;
}

const _: () = {
    let mut i = 0;
    while i < OFFSETS.len() {
        // `WM_APP` messages end at 0xBFFF.
        assert!(OFFSETS[i] <= 0xBFFF - WM_APP, "message offset out of range");
        let mut j = i + 1;
        while j < OFFSETS.len() {
            assert!(OFFSETS[i] != OFFSETS[j], "message offset already in use");
            j += 1;
        }
        i += 1;
    }
};
