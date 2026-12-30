//! 6-tab Fluent 2 Settings dialog (`SettingsDialog.*`), implementing
//! [`SettingsDialogHost`] backed by `ff_protocol::settings::Settings`,
//! `ff_ui_core::commands::ShortcutMap`, `ff_ui_core::seams::settings_pages`,
//! and `Arc<dyn EngineControlBridge>`.

use crate::app_messages::{
    K_WM_FINISH_CATEGORY_EDIT, K_WM_FINISH_SHORTCUT_EDIT, K_WM_VOLUME_STATUS_READY,
};
use crate::features::command_palette::load_shortcuts_from_disk;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ff_protocol::index_health::{VolumeIndexConditions, derive_index_health, index_health_name};
use ff_protocol::settings::{
    BrowseViewMode, DensityPreference, DirectoryRule, Settings, SettingsPatch, SettingsSaveError,
    ThemePreference, VolumeSetting, commit_settings_patch_to_path, default_settings, load_settings,
    load_settings_from_path, settings_path, shortcut_settings_path,
};
use ff_protocol::windows_path::windows_path_equal;
use ff_ui_core::commands::{
    CommandRegistry, KeyChord, KeyModifiers, RebindResult, ShortcutMap, format_key_chord,
    noop_handler, register_baseline_commands,
};
use ff_ui_core::seams::settings_pages::{SettingsPageControls, settings_control_on_page};
use ff_ui_core::storage::CategoryEngine;
use ff_ui_core::storage::ranking::unmatchable_rule_extensions;
use ff_ui_core::ui_theme::get_ui_theme;
use ff_ui_win32::dark_dialog::{DarkStrip, erase_dialog_background};
use ff_ui_win32::drive_info::{DRIVE_FIXED_TYPE, DRIVE_REMOVABLE_TYPE, query_all_drive_metadata};
use ff_ui_win32::guards::{OwnedHbrush, OwnedHfont, SubclassGuard};
use ff_ui_win32::native_chrome::{
    NativeExplorerTheme, apply_immersive_dark_title_bar, apply_native_explorer_theme,
};
use ff_ui_win32::owned_message_drain::drain_owned_messages_on_destroy;
use ff_ui_win32::ui_style::{system_high_contrast, to_colorref};
use ff_ui_win32::util::{dpi_scale_for_window, from_wide, to_wide_null};
use parking_lot::Mutex;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, FW_NORMAL, GetSysColor, HBRUSH, HDC, InvalidateRect, OUT_DEFAULT_PRECIS,
    SetBkColor, SetTextColor,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    LIST_VIEW_ITEM_STATE_FLAGS, LVCF_FMT, LVCF_TEXT, LVCF_WIDTH, LVCFMT_LEFT, LVCOLUMNW,
    LVIF_STATE, LVIF_TEXT, LVIS_FOCUSED, LVIS_SELECTED, LVITEMW, LVM_DELETEALLITEMS,
    LVM_GETNEXTITEM, LVM_INSERTCOLUMNW, LVM_INSERTITEMW, LVM_SETBKCOLOR, LVM_SETCOLUMNWIDTH,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMSTATE, LVM_SETITEMTEXTW, LVM_SETTEXTBKCOLOR,
    LVM_SETTEXTCOLOR, LVNI_SELECTED, LVS_EX_CHECKBOXES, LVS_EX_FULLROWSELECT, LVS_REPORT,
    LVS_SHOWSELALWAYS, LVS_SINGLESEL, NMHDR, NMITEMACTIVATE, NMLISTVIEW, NMLVKEYDOWN, TCIF_TEXT,
    TCITEMW, TCM_GETCURSEL, TCM_INSERTITEMW, TCM_SETCURSEL, TCN_SELCHANGE, WC_LISTVIEWW,
    WC_TABCONTROLW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_F2, VK_MENU, VK_RETURN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON,
    BeginDeferWindowPos, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBS_DROPDOWNLIST, CREATESTRUCTW,
    CreateWindowExW, DefWindowProcW, DeferWindowPos, DestroyWindow, ES_AUTOHSCROLL, ES_NUMBER,
    EndDeferWindowPos, GWLP_USERDATA, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, HMENU, IDC_ARROW, IDCANCEL, IDOK, IDYES, IsWindow, IsWindowVisible,
    LoadCursorW, MB_ICONWARNING, MB_OK, MB_YESNO, MessageBoxW, PostMessageW, RegisterClassExW,
    SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX,
    WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS,
    WM_NCCREATE, WM_NOTIFY, WM_SETFONT, WM_SETTINGCHANGE, WM_SYSKEYDOWN, WM_THEMECHANGED,
    WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_EX_CLIENTEDGE, WS_POPUP,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows_core::PCWSTR;

const K_NM_DBLCLK: u32 = (-3i32) as u32;
const K_LVN_ITEMCHANGED: u32 = (-101i32) as u32;
const K_LVN_KEYDOWN: u32 = (-155i32) as u32;
const K_LVM_GETSUBITEMRECT: u32 = 0x1038;
const K_WM_GETDLGCODE: u32 = 0x0087;
const K_DLGC_WANTALLKEYS: isize = 0x0004;

/// Per-destination persistence outcome returned when committing staged settings and shortcuts (E1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationSaveStatus {
    Unchanged,
    Saved,
    SerializationFailed,
    WriteFailed,
    ReadFailed,
    MissingPath,
}

impl DestinationSaveStatus {
    #[must_use]
    pub const fn is_failure(self) -> bool {
        matches!(
            self,
            Self::SerializationFailed | Self::WriteFailed | Self::ReadFailed | Self::MissingPath
        )
    }
}

/// Complete report of a confirmed Settings dialog commit attempt (E1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsCommitReport {
    pub settings_status: DestinationSaveStatus,
    pub shortcuts_status: DestinationSaveStatus,
    pub indexing_reloaded: bool,
    pub notified_consumers: bool,
    pub should_close: bool,
    pub status_message: String,
}

/// Staged settings & shortcut draft controller shared by [`SettingsDialog`] and headless tests (E1).
pub struct SettingsDraftSession {
    pub settings_base: Settings,
    pub settings_draft: Settings,
    pub shortcut_base_json: Option<String>,
    pub shortcut_draft: ShortcutMap,
    registry: CommandRegistry,
}

impl SettingsDraftSession {
    #[must_use]
    pub fn load_from_paths(settings_file: Option<&str>, shortcuts_file: Option<&str>) -> Self {
        let mut registry = CommandRegistry::new();
        let _ = register_baseline_commands(&mut registry, &|_| noop_handler());
        let settings_base = settings_file
            .map(|p| load_settings_from_path(p, false, None))
            .unwrap_or_else(default_settings);
        let settings_draft = settings_base.clone();
        let mut shortcut_draft = ShortcutMap::new();
        shortcut_draft.reset_defaults(&registry);
        if let Some(path) = shortcuts_file
            && let Ok(json) = std::fs::read_to_string(path)
        {
            let _ = shortcut_draft.load_json_str(&json, &registry, |_| {});
        }
        let shortcut_base_json = shortcut_draft.save_json_str();
        Self {
            settings_base,
            settings_draft,
            shortcut_base_json,
            shortcut_draft,
            registry,
        }
    }

    #[must_use]
    pub fn registry(&self) -> &CommandRegistry {
        &self.registry
    }

    /// Stages adding `volume_path` to indexing without writing to disk or reloading indexing.
    pub fn stage_add_volume(&mut self, volume_path: &str) -> bool {
        if self
            .settings_draft
            .indexing
            .iter()
            .any(|v| windows_path_equal(&v.key, volume_path))
        {
            return false;
        }
        self.settings_draft.indexing.push(VolumeSetting {
            key: volume_path.to_owned(),
            enabled: true,
            rules: Vec::new(),
        });
        true
    }

    /// Discards all unconfirmed draft edits back to the last committed base.
    pub fn cancel(&mut self) {
        self.settings_draft = self.settings_base.clone();
        self.shortcut_draft.reset_defaults(&self.registry);
        if let Some(ref json) = self.shortcut_base_json {
            let _ = self
                .shortcut_draft
                .load_json_str(json, &self.registry, |_| {});
        }
    }

    /// Commits only changed settings fields (merged atomically against current disk state)
    /// and changed shortcuts, preserving any failed destination draft for retry.
    pub fn commit_to_paths(
        &mut self,
        settings_file: Option<&str>,
        shortcuts_file: Option<&str>,
        force_shortcut_serialize_failure: bool,
        on_reload_indexing: &mut dyn FnMut(),
        on_changed: &mut dyn FnMut(),
    ) -> SettingsCommitReport {
        commit_staged_drafts(
            &mut self.settings_base,
            &mut self.settings_draft,
            &mut self.shortcut_base_json,
            &self.shortcut_draft,
            &self.registry,
            settings_file,
            shortcuts_file,
            force_shortcut_serialize_failure,
            on_reload_indexing,
            on_changed,
        )
    }
}

fn describe_save_status(label: &str, status: DestinationSaveStatus) -> Option<String> {
    match status {
        DestinationSaveStatus::Unchanged => None,
        DestinationSaveStatus::Saved => Some(format!("{label}: saved")),
        DestinationSaveStatus::SerializationFailed => {
            Some(format!("{label}: failed to serialize (unsaved)"))
        }
        DestinationSaveStatus::WriteFailed => Some(format!("{label}: failed to write (unsaved)")),
        DestinationSaveStatus::ReadFailed => Some(format!(
            "{label}: the existing file cannot be read, so it was not replaced (unsaved)"
        )),
        DestinationSaveStatus::MissingPath => {
            Some(format!("{label}: destination path unavailable (unsaved)"))
        }
    }
}

/// Writes the shortcuts that `draft` changed since `base`, or all of them (`json`) to a new file.
fn save_shortcuts(
    draft: &ShortcutMap,
    base: &str,
    json: &str,
    registry: &CommandRegistry,
    path: &str,
) -> DestinationSaveStatus {
    let path = std::path::Path::new(path);
    let text = match std::fs::read(path) {
        // Other bytes than UTF-8 are damage like any other.
        Ok(on_disk) => match std::str::from_utf8(&on_disk)
            .ok()
            .and_then(|on_disk| draft.merge_into_json_str(base, on_disk, registry))
        {
            Some(merged) => merged,
            // Damaged. As for the settings, its text is kept next to the valid file.
            None => {
                let mut backup = path.as_os_str().to_owned();
                backup.push(".bak");
                if std::fs::copy(path, backup).is_err() {
                    return DestinationSaveStatus::ReadFailed;
                }
                json.to_owned()
            }
        },
        // Anything but a file is left for the write to report.
        Err(_) if !path.is_file() => json.to_owned(),
        Err(_) => return DestinationSaveStatus::ReadFailed,
    };
    if write_bytes_atomically(path, text.as_bytes()) {
        DestinationSaveStatus::Saved
    } else {
        DestinationSaveStatus::WriteFailed
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_staged_drafts(
    settings_base: &mut Settings,
    settings_draft: &mut Settings,
    shortcut_base_json: &mut Option<String>,
    shortcut_draft: &ShortcutMap,
    registry: &CommandRegistry,
    settings_file: Option<&str>,
    shortcuts_file: Option<&str>,
    force_shortcut_serialize_failure: bool,
    on_reload_indexing: &mut dyn FnMut(),
    on_changed: &mut dyn FnMut(),
) -> SettingsCommitReport {
    let settings_patch = SettingsPatch::diff(settings_base, settings_draft);
    let indexing_changed = settings_patch.indexing_changed();

    let settings_status = if settings_patch.is_empty() {
        DestinationSaveStatus::Unchanged
    } else if let Some(path) = settings_file {
        match commit_settings_patch_to_path(&settings_patch, path) {
            Ok(committed) => {
                *settings_base = committed.clone();
                *settings_draft = committed;
                DestinationSaveStatus::Saved
            }
            Err(SettingsSaveError::SerializationFailed) => {
                DestinationSaveStatus::SerializationFailed
            }
            Err(SettingsSaveError::WriteFailed) => DestinationSaveStatus::WriteFailed,
            Err(SettingsSaveError::ReadFailed) => DestinationSaveStatus::ReadFailed,
            Err(SettingsSaveError::MissingPath) => DestinationSaveStatus::MissingPath,
        }
    } else {
        DestinationSaveStatus::MissingPath
    };

    let serialized_shortcuts = if force_shortcut_serialize_failure {
        None
    } else {
        shortcut_draft.save_json_str()
    };

    let shortcuts_status = match serialized_shortcuts {
        None => DestinationSaveStatus::SerializationFailed,
        Some(json) => {
            if shortcut_base_json.as_deref() == Some(json.as_str()) {
                DestinationSaveStatus::Unchanged
            } else if let Some(path) = shortcuts_file {
                let base = shortcut_base_json.as_deref().unwrap_or_default();
                let status = save_shortcuts(shortcut_draft, base, &json, registry, path);
                if status == DestinationSaveStatus::Saved {
                    *shortcut_base_json = Some(json);
                }
                status
            } else {
                DestinationSaveStatus::MissingPath
            }
        }
    };

    let indexing_reloaded = settings_status == DestinationSaveStatus::Saved && indexing_changed;
    if indexing_reloaded {
        on_reload_indexing();
    }

    let notified_consumers = settings_status == DestinationSaveStatus::Saved
        || shortcuts_status == DestinationSaveStatus::Saved;
    if notified_consumers {
        on_changed();
    }

    let any_failed = settings_status.is_failure() || shortcuts_status.is_failure();
    let status_message = if any_failed {
        let mut parts = Vec::new();
        if let Some(s) = describe_save_status("Settings", settings_status) {
            parts.push(s);
        }
        if let Some(s) = describe_save_status("Shortcuts", shortcuts_status) {
            parts.push(s);
        }
        format!(
            "Could not save all changes ({}). Unsaved edits remain open so you can retry.",
            parts.join("; ")
        )
    } else {
        String::new()
    };

    SettingsCommitReport {
        settings_status,
        shortcuts_status,
        indexing_reloaded,
        notified_consumers,
        should_close: !any_failed,
        status_message,
    }
}

static GLOBAL_SETTINGS_COMMIT_NOTIFIER: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> =
    Mutex::new(None);

/// Registers a process-wide observer invoked whenever [`SettingsDialog`] commits
/// actual settings or shortcut changes so other open shell windows refresh immediately.
pub fn set_settings_committed_notifier(cb: Arc<dyn Fn() + Send + Sync>) {
    *GLOBAL_SETTINGS_COMMIT_NOTIFIER.lock() = Some(cb);
}

fn notify_global_settings_committed() {
    let cb = GLOBAL_SETTINGS_COMMIT_NOTIFIER.lock().clone();
    if let Some(f) = cb {
        f();
    }
}

fn write_bytes_atomically(path: &std::path::Path, bytes: &[u8]) -> bool {
    use std::io::Write;
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tmp = path.with_extension("json.tmp");
    let Ok(mut file) = std::fs::File::create(&tmp) else {
        return false;
    };
    if file.write_all(bytes).is_err() || file.sync_all().is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    drop(file);
    let src_w = to_wide_null(&tmp.to_string_lossy());
    let dst_w = to_wide_null(&path.to_string_lossy());
    // SAFETY: `src_w` and `dst_w` are NUL-terminated UTF-16 paths.
    let ok = unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .is_ok()
    };
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
    ok
}

use crate::shell_bridge::{
    BridgeHwnd, BridgeVolumeStatusRecord, EngineControlBridge, SettingsDialogHost,
};

const K_TAB_CONTROL_ID: usize = 3001;
const K_RESET_ALL_ID: usize = 3002;
const K_VOLUME_LIST_ID: usize = 3010;
const K_RULE_LIST_ID: usize = 3011;
const K_ADD_RULE_ID: usize = 3012;
const K_REMOVE_RULE_ID: usize = 3013;
const K_MOVE_UP_ID: usize = 3014;
const K_MOVE_DOWN_ID: usize = 3015;
const K_EXCLUDE_RULE_ID: usize = 3016;
const K_PAUSE_ALL_ID: usize = 3017;
const K_PAUSE_RESUME_ID: usize = 3018;
const K_ADD_TO_INDEXING_ID: usize = 3019;
const K_CATEGORY_LIST_ID: usize = 3020;
const K_ADD_CATEGORY_ID: usize = 3021;
const K_REMOVE_CATEGORY_ID: usize = 3022;
const K_SHORTCUT_LIST_ID: usize = 3030;
const K_RESET_SHORTCUTS_ID: usize = 3031;
const K_STARTUP_BROWSE_ID: usize = 3040;

const K_SHORTCUT_EDIT_SUBCLASS_ID: usize = 0x4653_4531;
const K_CATEGORY_EDIT_SUBCLASS_ID: usize = 0x4643_4531;
const BST_CHECKED_VAL: usize = 1;
const BST_UNCHECKED_VAL: usize = 0;

#[derive(Debug, Clone)]
struct VolumeToggle {
    path: String,
    display_name: String,
    indexed: bool,
    in_selection: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct SettingsLayout {
    client_w: i32,
    client_h: i32,
    tab_control: RECT,
    reset_all: RECT,
    ok_btn: RECT,
    cancel_btn: RECT,
    appearance_hdr: RECT,
    theme_lbl: RECT,
    theme_combo: RECT,
    density_lbl: RECT,
    density_combo: RECT,
    view_mode_lbl: RECT,
    view_mode_combo: RECT,
    appearance_hint: RECT,
    preview_hdr: RECT,
    preview_check: RECT,
    preview_size_lbl: RECT,
    preview_size_edit: RECT,
    preview_size_hint: RECT,
    search_scope_lbl: RECT,
    search_scope_combo: RECT,
    startup_lbl: RECT,
    startup_path_edit: RECT,
    startup_browse_btn: RECT,
    restore_session_check: RECT,
    show_hidden_check: RECT,
    folders_first_check: RECT,
    natural_sort_check: RECT,
    terminal_lbl: RECT,
    terminal_combo: RECT,
    volume_list: RECT,
    volume_col_w: i32,
    status_col_w: i32,
    status_detail: RECT,
    pause_all_check: RECT,
    rule_list: RECT,
    rule_col_w: i32,
    path_col_w: i32,
    add_rule_btn: RECT,
    remove_rule_btn: RECT,
    move_up_btn: RECT,
    move_down_btn: RECT,
    pause_resume_btn: RECT,
    add_to_indexing_btn: RECT,
    exclude_rule_check: RECT,
    vacuum_interval_lbl: RECT,
    vacuum_interval_edit: RECT,
    vacuum_growth_lbl: RECT,
    vacuum_growth_edit: RECT,
    category_list: RECT,
    category_col_w: i32,
    extensions_col_w: i32,
    add_category_btn: RECT,
    remove_category_btn: RECT,
    shortcut_list: RECT,
    command_col_w: i32,
    shortcut_col_w: i32,
    reset_shortcuts_btn: RECT,
}

fn compute_settings_layout(dpi_scale: f32) -> SettingsLayout {
    let scale = if dpi_scale > 0.0 { dpi_scale } else { 1.0 };
    let sc = |dip: i32| -> i32 { (dip as f32 * scale + 0.5) as i32 };
    let rc = |x: i32, y: i32, w: i32, h: i32| -> RECT {
        RECT {
            left: sc(x),
            top: sc(y),
            right: sc(x + w),
            bottom: sc(y + h),
        }
    };

    const W: i32 = 620;
    const H: i32 = 520;
    const PAD: i32 = 12;
    const TAB_H: i32 = 32;
    const CTRL_H: i32 = 32;

    SettingsLayout {
        client_w: sc(W),
        client_h: sc(H),
        tab_control: rc(PAD, PAD, W - 2 * PAD, TAB_H),
        reset_all: rc(PAD, H - (CTRL_H + PAD), 124, CTRL_H),
        ok_btn: rc(W - 180, H - (CTRL_H + PAD), 80, CTRL_H),
        cancel_btn: rc(W - 90, H - (CTRL_H + PAD), 80, CTRL_H),
        appearance_hdr: rc(PAD, 48, 200, 18),
        theme_lbl: rc(PAD, 74, 90, 20),
        theme_combo: rc(PAD + 100, 70, 200, 200),
        density_lbl: rc(PAD, 108, 90, 20),
        density_combo: rc(PAD + 100, 104, 200, 200),
        view_mode_lbl: rc(PAD, 142, 90, 20),
        view_mode_combo: rc(PAD + 100, 138, 200, 200),
        appearance_hint: rc(PAD, 174, 460, 18),
        preview_hdr: rc(PAD, 204, 200, 18),
        preview_check: rc(PAD + 100, 228, 220, 22),
        preview_size_lbl: rc(PAD, 258, 240, 20),
        preview_size_edit: rc(PAD + 100, 282, 200, CTRL_H),
        preview_size_hint: rc(PAD, 320, 460, 18),
        search_scope_lbl: rc(PAD, 54, 96, 20),
        search_scope_combo: rc(PAD + 104, 50, 220, 200),
        startup_lbl: rc(PAD, 54, 104, 20),
        startup_path_edit: rc(PAD + 108, 50, 320, CTRL_H),
        startup_browse_btn: rc(PAD + 436, 50, 84, CTRL_H),
        restore_session_check: rc(PAD + 108, 92, 380, 22),
        show_hidden_check: rc(PAD + 108, 122, 380, 22),
        folders_first_check: rc(PAD + 108, 152, 380, 22),
        natural_sort_check: rc(PAD + 108, 182, 380, 22),
        terminal_lbl: rc(PAD, 220, 104, 20),
        terminal_combo: rc(PAD + 108, 216, 220, 200),
        volume_list: rc(PAD, 50, 472, 174),
        volume_col_w: sc(340),
        status_col_w: sc(124),
        status_detail: rc(PAD, 228, 472, 44),
        pause_all_check: rc(PAD, 276, 220, 22),
        rule_list: rc(PAD, 304, 472, 124),
        rule_col_w: sc(70),
        path_col_w: sc(394),
        add_rule_btn: rc(496, 50, 112, CTRL_H),
        remove_rule_btn: rc(496, 86, 112, CTRL_H),
        move_up_btn: rc(496, 122, 112, CTRL_H),
        move_down_btn: rc(496, 158, 112, CTRL_H),
        pause_resume_btn: rc(496, 194, 112, CTRL_H),
        add_to_indexing_btn: rc(496, 230, 112, CTRL_H),
        exclude_rule_check: rc(496, 276, 112, 22),
        vacuum_interval_lbl: rc(PAD, 439, 134, 20),
        vacuum_interval_edit: rc(150, 434, 72, CTRL_H),
        vacuum_growth_lbl: rc(236, 439, 166, 20),
        vacuum_growth_edit: rc(406, 434, 72, CTRL_H),
        category_list: rc(PAD, 50, 476, 200),
        category_col_w: sc(145),
        extensions_col_w: sc(321),
        add_category_btn: rc(500, 50, 108, CTRL_H),
        remove_category_btn: rc(500, 88, 108, CTRL_H),
        shortcut_list: rc(PAD, 50, 476, 200),
        command_col_w: sc(248),
        shortcut_col_w: sc(216),
        reset_shortcuts_btn: rc(500, 50, 108, CTRL_H),
    }
}

/// Delivery counters for [`VolumeStatusDeliverySlot`] (H6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VolumeStatusDeliveryMetrics {
    pub published: u64,
    pub delivered: u64,
    pub dropped_stale: u64,
    pub dropped_on_close: u64,
    pub wake_posts: u64,
    pub wake_post_failures: u64,
    pub has_pending: bool,
}

type VolumeStatusWakeHook = Arc<dyn Fn(u64) + Send + Sync>;

struct VolumeStatusSlotInner {
    hwnd: isize,
    generation: u64,
    closed: bool,
    wake_posted: bool,
    pending: Option<Vec<BridgeVolumeStatusRecord>>,
    post_wake_hook: Option<VolumeStatusWakeHook>,
}

/// Receiver-owned single-slot mailbox for Settings volume status responses paired with
/// wake-only `K_WM_VOLUME_STATUS_READY` messages (`LPARAM(0)`), eliminating boxed-vector
/// leaks when the dialog destroys before message dispatch (H6).
pub struct VolumeStatusDeliverySlot {
    inner: Mutex<VolumeStatusSlotInner>,
    published: AtomicU64,
    delivered: AtomicU64,
    dropped_stale: AtomicU64,
    dropped_on_close: AtomicU64,
    wake_posts: AtomicU64,
    wake_post_failures: AtomicU64,
}

impl Default for VolumeStatusDeliverySlot {
    fn default() -> Self {
        Self::new_closed()
    }
}

impl VolumeStatusDeliverySlot {
    #[must_use]
    pub fn new_closed() -> Self {
        Self {
            inner: Mutex::new(VolumeStatusSlotInner {
                hwnd: 0,
                generation: 0,
                closed: true,
                wake_posted: false,
                pending: None,
                post_wake_hook: None,
            }),
            published: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
            dropped_stale: AtomicU64::new(0),
            dropped_on_close: AtomicU64::new(0),
            wake_posts: AtomicU64::new(0),
            wake_post_failures: AtomicU64::new(0),
        }
    }

    pub fn bind(&self, hwnd: HWND) -> u64 {
        let mut inner = self.inner.lock();
        if inner.pending.take().is_some() {
            self.dropped_on_close.fetch_add(1, Ordering::Relaxed);
        }
        inner.generation = inner.generation.wrapping_add(1).max(1);
        inner.hwnd = hwnd.0 as isize;
        inner.closed = hwnd.0.is_null();
        inner.wake_posted = false;
        inner.generation
    }

    pub fn close(&self) {
        let mut inner = self.inner.lock();
        inner.closed = true;
        inner.hwnd = 0;
        inner.wake_posted = false;
        if inner.pending.take().is_some() {
            self.dropped_on_close.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn set_post_wake_hook(&self, hook: Option<VolumeStatusWakeHook>) {
        self.inner.lock().post_wake_hook = hook;
    }

    pub fn publish(&self, expected_gen: u64, records: Vec<BridgeVolumeStatusRecord>) -> bool {
        let (should_post, raw_hwnd, post_hook) = {
            let mut inner = self.inner.lock();
            if inner.closed || inner.generation != expected_gen || inner.hwnd == 0 {
                self.dropped_stale.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            if inner.pending.replace(records).is_some() {
                self.dropped_stale.fetch_add(1, Ordering::Relaxed);
            }
            self.published.fetch_add(1, Ordering::Relaxed);
            let should_post = !inner.wake_posted;
            if should_post {
                inner.wake_posted = true;
            }
            (should_post, inner.hwnd, inner.post_wake_hook.clone())
        };

        if should_post {
            let dlg = HWND(raw_hwnd as *mut c_void);
            // SAFETY: Wake-only notification (`LPARAM(0)`); payload remains owned by slot.
            let posted = unsafe {
                PostMessageW(
                    Some(dlg),
                    K_WM_VOLUME_STATUS_READY,
                    WPARAM(expected_gen as usize),
                    LPARAM(0),
                )
                .is_ok()
            };
            if !posted {
                self.wake_post_failures.fetch_add(1, Ordering::Relaxed);
                let mut inner = self.inner.lock();
                if inner.generation == expected_gen {
                    inner.wake_posted = false;
                    if inner.pending.take().is_some() {
                        self.dropped_on_close.fetch_add(1, Ordering::Relaxed);
                    }
                }
                return false;
            }
            self.wake_posts.fetch_add(1, Ordering::Relaxed);
            if let Some(hook) = post_hook {
                hook(expected_gen);
            }
        }
        true
    }

    #[must_use]
    pub fn take_ready(&self, expected_gen: u64) -> Option<Vec<BridgeVolumeStatusRecord>> {
        let mut inner = self.inner.lock();
        inner.wake_posted = false;
        let records = inner.pending.take()?;
        if inner.closed || inner.generation != expected_gen {
            self.dropped_stale.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.delivered.fetch_add(1, Ordering::Relaxed);
        Some(records)
    }

    #[must_use]
    pub fn metrics(&self) -> VolumeStatusDeliveryMetrics {
        let has_pending = self.inner.lock().pending.is_some();
        VolumeStatusDeliveryMetrics {
            published: self.published.load(Ordering::Relaxed),
            delivered: self.delivered.load(Ordering::Relaxed),
            dropped_stale: self.dropped_stale.load(Ordering::Relaxed),
            dropped_on_close: self.dropped_on_close.load(Ordering::Relaxed),
            wake_posts: self.wake_posts.load(Ordering::Relaxed),
            wake_post_failures: self.wake_post_failures.load(Ordering::Relaxed),
            has_pending,
        }
    }
}

struct InlineEditAction {
    accept: bool,
    captured_chord: Option<KeyChord>,
}

struct SettingsInner {
    owner: HWND,
    dialog: HWND,
    tab_control: HWND,
    dark_strips: Vec<DarkStrip>,
    reset_all_btn: HWND,
    ok_btn: HWND,
    cancel_btn: HWND,

    settings_base: Settings,
    settings_draft: Settings,
    registry: CommandRegistry,
    shortcut_base_json: Option<String>,
    shortcut_draft: ShortcutMap,
    engine_bridge: Option<Arc<dyn EngineControlBridge>>,
    on_changed: Option<Box<dyn Fn() + Send + Sync>>,
    current_page: usize,
    visible: bool,
    engine_active: bool,
    dark_theme: bool,
    theme_brush: Option<OwnedHbrush>,
    edit_brush: Option<OwnedHbrush>,
    body_font: Option<OwnedHfont>,

    // General page
    appearance_header: HWND,
    theme_label: HWND,
    theme_combo: HWND,
    density_label: HWND,
    density_combo: HWND,
    view_mode_label: HWND,
    view_mode_combo: HWND,
    appearance_hint: HWND,
    preview_header: HWND,
    preview_check: HWND,
    preview_size_label: HWND,
    preview_size_edit: HWND,
    preview_size_hint: HWND,

    // Search page
    search_scope_label: HWND,
    search_scope_combo: HWND,

    // Navigation page
    startup_label: HWND,
    startup_path_edit: HWND,
    startup_browse_btn: HWND,
    restore_session_check: HWND,
    show_hidden_check: HWND,
    folders_first_check: HWND,
    natural_sort_check: HWND,
    terminal_label: HWND,
    terminal_combo: HWND,

    // Indexing page
    volume_list: HWND,
    rule_list: HWND,
    status_detail: HWND,
    add_rule_btn: HWND,
    exclude_rule_check: HWND,
    remove_rule_btn: HWND,
    move_up_btn: HWND,
    move_down_btn: HWND,
    pause_all_check: HWND,
    pause_resume_btn: HWND,
    add_to_indexing_btn: HWND,
    vacuum_interval_label: HWND,
    vacuum_interval_edit: HWND,
    vacuum_growth_label: HWND,
    vacuum_growth_edit: HWND,
    volumes: Vec<VolumeToggle>,
    volume_status_flags: BTreeMap<u8, u8>,
    volume_status_received: bool,
    volume_status_delivery: Arc<VolumeStatusDeliverySlot>,
    volume_status_gen: u64,
    updating_volume_list: bool,

    // Storage page
    category_list: HWND,
    add_category_btn: HWND,
    remove_category_btn: HWND,
    category_edit: HWND,
    category_edit_row: Option<usize>,
    category_edit_col: usize,
    category_subclass: Option<SubclassGuard<InlineEditSubState>>,
    category_pending: Arc<Mutex<Option<InlineEditAction>>>,

    // Shortcuts page
    shortcut_list: HWND,
    reset_shortcuts_btn: HWND,
    shortcut_edit: HWND,
    shortcut_edit_row: Option<usize>,
    shortcut_row_command_ids: Vec<String>,
    shortcut_subclass: Option<SubclassGuard<InlineEditSubState>>,
    shortcut_pending: Arc<Mutex<Option<InlineEditAction>>>,

    alive: Arc<AtomicBool>,
}

struct InlineEditSubState {
    dialog: HWND,
    finish_msg: u32,
    pending: Arc<Mutex<Option<InlineEditAction>>>,
}

/// 6-tab Fluent 2 Settings dialog implementing [`SettingsDialogHost`].
pub struct SettingsDialog {
    inner: Box<SettingsInner>,
}

impl SettingsDialog {
    #[must_use]
    pub fn new(owner_hwnd: BridgeHwnd) -> Self {
        let mut registry = CommandRegistry::new();
        let _ = register_baseline_commands(&mut registry, &|_| noop_handler());
        let mut shortcut_draft = ShortcutMap::new();
        shortcut_draft.reset_defaults(&registry);

        let loaded_settings = load_settings(false);
        let shortcut_base_json = shortcut_draft.save_json_str();

        Self {
            inner: Box::new(SettingsInner {
                owner: HWND(owner_hwnd.0 as *mut c_void),
                dialog: HWND::default(),
                tab_control: HWND::default(),
                dark_strips: Vec::new(),
                reset_all_btn: HWND::default(),
                ok_btn: HWND::default(),
                cancel_btn: HWND::default(),
                settings_base: loaded_settings.clone(),
                settings_draft: loaded_settings,
                registry,
                shortcut_base_json,
                shortcut_draft,
                engine_bridge: None,
                on_changed: None,
                current_page: 0,
                visible: false,
                engine_active: false,
                dark_theme: true,
                theme_brush: None,
                edit_brush: None,
                body_font: None,
                appearance_header: HWND::default(),
                theme_label: HWND::default(),
                theme_combo: HWND::default(),
                density_label: HWND::default(),
                density_combo: HWND::default(),
                view_mode_label: HWND::default(),
                view_mode_combo: HWND::default(),
                appearance_hint: HWND::default(),
                preview_header: HWND::default(),
                preview_check: HWND::default(),
                preview_size_label: HWND::default(),
                preview_size_edit: HWND::default(),
                preview_size_hint: HWND::default(),
                search_scope_label: HWND::default(),
                search_scope_combo: HWND::default(),
                startup_label: HWND::default(),
                startup_path_edit: HWND::default(),
                startup_browse_btn: HWND::default(),
                restore_session_check: HWND::default(),
                show_hidden_check: HWND::default(),
                folders_first_check: HWND::default(),
                natural_sort_check: HWND::default(),
                terminal_label: HWND::default(),
                terminal_combo: HWND::default(),
                volume_list: HWND::default(),
                rule_list: HWND::default(),
                status_detail: HWND::default(),
                add_rule_btn: HWND::default(),
                exclude_rule_check: HWND::default(),
                remove_rule_btn: HWND::default(),
                move_up_btn: HWND::default(),
                move_down_btn: HWND::default(),
                pause_all_check: HWND::default(),
                pause_resume_btn: HWND::default(),
                add_to_indexing_btn: HWND::default(),
                vacuum_interval_label: HWND::default(),
                vacuum_interval_edit: HWND::default(),
                vacuum_growth_label: HWND::default(),
                vacuum_growth_edit: HWND::default(),
                volumes: Vec::new(),
                volume_status_flags: BTreeMap::new(),
                volume_status_received: false,
                volume_status_delivery: Arc::new(VolumeStatusDeliverySlot::new_closed()),
                volume_status_gen: 0,
                updating_volume_list: false,
                category_list: HWND::default(),
                add_category_btn: HWND::default(),
                remove_category_btn: HWND::default(),
                category_edit: HWND::default(),
                category_edit_row: None,
                category_edit_col: 0,
                category_subclass: None,
                category_pending: Arc::new(Mutex::new(None)),
                shortcut_list: HWND::default(),
                reset_shortcuts_btn: HWND::default(),
                shortcut_edit: HWND::default(),
                shortcut_edit_row: None,
                shortcut_row_command_ids: Vec::new(),
                shortcut_subclass: None,
                shortcut_pending: Arc::new(Mutex::new(None)),
                alive: Arc::new(AtomicBool::new(true)),
            }),
        }
    }

    pub fn set_on_changed(&mut self, cb: Box<dyn Fn() + Send + Sync>) {
        self.inner.on_changed = Some(cb);
    }

    #[must_use]
    pub fn volume_status_delivery_slot(&self) -> Arc<VolumeStatusDeliverySlot> {
        Arc::clone(&self.inner.volume_status_delivery)
    }
}

impl Drop for SettingsDialog {
    fn drop(&mut self) {
        self.inner.alive.store(false, Ordering::Release);
        self.inner.volume_status_delivery.close();
        self.inner.category_subclass = None;
        self.inner.shortcut_subclass = None;
        if !self.inner.dialog.0.is_null() {
            let dlg = self.inner.dialog;
            // SAFETY: Destroying owned settings dialog HWND on drop.
            unsafe {
                if IsWindow(Some(dlg)).as_bool() {
                    let _ = DestroyWindow(dlg);
                }
            }
            self.inner.dialog = HWND::default();
        }
    }
}

fn create_dlg_child(
    parent: HWND,
    class: &str,
    text: &str,
    ex_style: u32,
    style: u32,
    id: usize,
) -> HWND {
    let cls_w = to_wide_null(class);
    let txt_w = to_wide_null(text);
    // SAFETY: Creating a child control inside the settings dialog.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(ex_style),
            PCWSTR(cls_w.as_ptr()),
            PCWSTR(txt_w.as_ptr()),
            WINDOW_STYLE(style),
            0,
            0,
            10,
            10,
            Some(parent),
            Some(HMENU(id as *mut c_void)),
            None,
            None,
        )
        .unwrap_or_default()
    }
}

fn read_ctrl_text(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    // SAFETY: Reading child control text into bounded UTF-16 buffer.
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        from_wide(&buf[..copied as usize])
    }
}

fn set_ctrl_text(hwnd: HWND, text: &str) {
    if hwnd.0.is_null() {
        return;
    }
    let w = to_wide_null(text);
    // SAFETY: Updating child control text.
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }
}

fn lv_selected_index(lv: HWND) -> Option<usize> {
    if lv.0.is_null() {
        return None;
    }
    // SAFETY: Querying selected row index via `LVM_GETNEXTITEM`.
    let idx = unsafe {
        SendMessageW(
            lv,
            LVM_GETNEXTITEM,
            Some(WPARAM(usize::MAX)),
            Some(LPARAM(LVNI_SELECTED as isize)),
        )
        .0 as isize
    };
    if idx >= 0 { Some(idx as usize) } else { None }
}

fn lv_insert_row(lv: HWND, row: usize, cols: &[&str]) {
    let mut c0 = to_wide_null(cols.first().copied().unwrap_or(""));
    let mut item = LVITEMW {
        mask: LVIF_TEXT,
        iItem: row as i32,
        iSubItem: 0,
        pszText: windows_core::PWSTR(c0.as_mut_ptr()),
        ..Default::default()
    };
    // SAFETY: Inserting list view row and setting subitems.
    unsafe {
        let inserted = SendMessageW(
            lv,
            LVM_INSERTITEMW,
            Some(WPARAM(0)),
            Some(LPARAM((&raw mut item) as isize)),
        )
        .0 as i32;
        if inserted >= 0 {
            for (col_idx, &val) in cols.iter().enumerate().skip(1) {
                let mut cw = to_wide_null(val);
                let mut sub = LVITEMW {
                    iSubItem: col_idx as i32,
                    pszText: windows_core::PWSTR(cw.as_mut_ptr()),
                    ..Default::default()
                };
                let _ = SendMessageW(
                    lv,
                    LVM_SETITEMTEXTW,
                    Some(WPARAM(inserted as usize)),
                    Some(LPARAM((&raw mut sub) as isize)),
                );
            }
        }
    }
}

fn lv_subitem_rect(lv: HWND, row: usize, col: usize) -> Option<RECT> {
    const K_LVIR_BOUNDS: i32 = 0;
    const K_LVIR_LABEL: i32 = 2;
    let mut rc = RECT {
        left: if col == 0 {
            K_LVIR_LABEL
        } else {
            K_LVIR_BOUNDS
        },
        top: col as i32,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `LVM_GETSUBITEMRECT` populates `rc` with cell bounds inside `SysListView32`.
    let ok = unsafe {
        SendMessageW(
            lv,
            K_LVM_GETSUBITEMRECT,
            Some(WPARAM(row)),
            Some(LPARAM((&raw mut rc) as isize)),
        )
        .0 != 0
    };
    (ok && rc.right > rc.left && rc.bottom > rc.top).then_some(rc)
}

fn lv_set_check(lv: HWND, row: usize, checked: bool) {
    let state_val = if checked { 2u32 << 12 } else { 1u32 << 12 };
    let mut item = LVITEMW {
        stateMask: LIST_VIEW_ITEM_STATE_FLAGS(0xF000), // LVIS_STATEIMAGEMASK
        state: LIST_VIEW_ITEM_STATE_FLAGS(state_val),
        ..Default::default()
    };
    // SAFETY: Updating checkbox state image mask on `SysListView32` row.
    unsafe {
        let _ = SendMessageW(
            lv,
            LVM_SETITEMSTATE,
            Some(WPARAM(row)),
            Some(LPARAM((&raw mut item) as isize)),
        );
    }
}

/// Makes `row` the only selected row.
fn lv_select_row(lv: HWND, row: usize) {
    if lv.0.is_null() {
        return;
    }
    let state = LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0);
    // `WPARAM(-1)` addresses every row.
    for (target, state) in [(usize::MAX, LIST_VIEW_ITEM_STATE_FLAGS(0)), (row, state)] {
        let mut item = LVITEMW {
            stateMask: LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0),
            state,
            ..Default::default()
        };
        // SAFETY: `item` is a live `LVITEMW` for the duration of the synchronous message.
        unsafe {
            let _ = SendMessageW(
                lv,
                LVM_SETITEMSTATE,
                Some(WPARAM(target)),
                Some(LPARAM((&raw mut item) as isize)),
            );
        }
    }
}

fn lv_get_check(lv: HWND, row: usize) -> bool {
    const LVM_GETITEMSTATE_MSG: u32 = 0x102C;
    // SAFETY: Reading `LVIS_STATEIMAGEMASK` bits from `SysListView32` row.
    let state = unsafe {
        SendMessageW(
            lv,
            LVM_GETITEMSTATE_MSG,
            Some(WPARAM(row)),
            Some(LPARAM(0xF000)),
        )
        .0 as u32
    };
    (state >> 12) == 2
}

fn category_edit_subclass_proc(
    _hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
    state: &mut InlineEditSubState,
) -> Option<LRESULT> {
    if msg == K_WM_GETDLGCODE {
        return Some(LRESULT(K_DLGC_WANTALLKEYS));
    }
    if msg == WM_KEYDOWN {
        let vk = wparam.0 as u16;
        if vk == VK_RETURN.0 || vk == VK_ESCAPE.0 {
            *state.pending.lock() = Some(InlineEditAction {
                accept: vk == VK_RETURN.0,
                captured_chord: None,
            });
            if !state.dialog.0.is_null() {
                // SAFETY: Posting finish wake message to parent Settings dialog.
                unsafe {
                    let _ =
                        PostMessageW(Some(state.dialog), state.finish_msg, WPARAM(0), LPARAM(0));
                }
            }
            return Some(LRESULT(0));
        }
    } else if msg == WM_CHAR && (wparam.0 == 0x0D || wparam.0 == 0x1B) {
        return Some(LRESULT(0));
    } else if msg == WM_KILLFOCUS {
        *state.pending.lock() = Some(InlineEditAction {
            accept: true,
            captured_chord: None,
        });
        if !state.dialog.0.is_null() {
            // SAFETY: Posting finish wake message on focus loss.
            unsafe {
                let _ = PostMessageW(Some(state.dialog), state.finish_msg, WPARAM(0), LPARAM(0));
            }
        }
    }
    None
}

fn shortcut_edit_subclass_proc(
    _hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
    state: &mut InlineEditSubState,
) -> Option<LRESULT> {
    if msg == K_WM_GETDLGCODE {
        return Some(LRESULT(K_DLGC_WANTALLKEYS));
    }
    if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
        let vk = wparam.0 as u16;
        if vk == VK_ESCAPE.0 {
            *state.pending.lock() = Some(InlineEditAction {
                accept: false,
                captured_chord: None,
            });
            if !state.dialog.0.is_null() {
                // SAFETY: Posting finish wake message to parent Settings dialog.
                unsafe {
                    let _ =
                        PostMessageW(Some(state.dialog), state.finish_msg, WPARAM(0), LPARAM(0));
                }
            }
            return Some(LRESULT(0));
        }
        if matches!(vk, 0x10..=0x12 | 0x5B | 0x5C) {
            return Some(LRESULT(0));
        }
        // SAFETY: Querying live modifier key states.
        let (ctrl, shift, alt) = unsafe {
            (
                (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0,
                (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0,
                (GetKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0,
            )
        };
        let mut mods = KeyModifiers::NONE;
        if ctrl {
            mods |= KeyModifiers::CONTROL;
        }
        if shift {
            mods |= KeyModifiers::SHIFT;
        }
        if alt {
            mods |= KeyModifiers::ALT;
        }
        *state.pending.lock() = Some(InlineEditAction {
            accept: true,
            captured_chord: Some(KeyChord::new(vk, mods)),
        });
        if !state.dialog.0.is_null() {
            // SAFETY: Posting finish wake message after shortcut capture.
            unsafe {
                let _ = PostMessageW(Some(state.dialog), state.finish_msg, WPARAM(0), LPARAM(0));
            }
        }
        return Some(LRESULT(0));
    }
    if msg == WM_CHAR {
        return Some(LRESULT(0));
    }
    if msg == WM_KILLFOCUS {
        *state.pending.lock() = Some(InlineEditAction {
            accept: false,
            captured_chord: None,
        });
        if !state.dialog.0.is_null() {
            // SAFETY: Posting finish wake message on focus loss.
            unsafe {
                let _ = PostMessageW(Some(state.dialog), state.finish_msg, WPARAM(0), LPARAM(0));
            }
        }
    }
    None
}

impl SettingsInner {
    fn ensure_dialog(&mut self) {
        if !self.dialog.0.is_null() {
            return;
        }
        let class_name = to_wide_null("FastFilesSettingsDialog");
        // SAFETY: Registering settings dialog class once per process.
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
        // SAFETY: Loading standard arrow cursor from system resources.
        let arrow_cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(settings_wnd_proc),
            hInstance: instance,
            hCursor: arrow_cursor,
            hbrBackground: HBRUSH(
                ((windows::Win32::Graphics::Gdi::COLOR_WINDOW.0 + 1) as isize) as *mut c_void,
            ),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `class_name` and `settings_wnd_proc` live for the process lifetime.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let scale = dpi_scale_for_window(self.owner);
        let lay = compute_settings_layout(scale);
        let mut owner_rc = RECT::default();
        if !self.owner.0.is_null() {
            // SAFETY: Querying owner bounds for dialog centering.
            unsafe {
                let _ = GetWindowRect(self.owner, &raw mut owner_rc);
            }
        }
        let x = owner_rc.left + ((owner_rc.right - owner_rc.left) - lay.client_w) / 2;
        let y = owner_rc.top + ((owner_rc.bottom - owner_rc.top) - lay.client_h) / 2;

        let self_ptr: *mut SettingsInner = self;
        let title = to_wide_null("FastFiles+ Settings");
        // SAFETY: `self` is heap-pinned inside `SettingsDialog` (`Box<SettingsInner>`) until `Drop`.
        let dlg = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
                x,
                y,
                lay.client_w + 16,
                lay.client_h + 39,
                Some(self.owner),
                None,
                Some(instance),
                Some(self_ptr.cast::<c_void>()),
            )
            .unwrap_or_default()
        };
        self.dialog = dlg;
    }

    fn update_theme_resources(&mut self) {
        let hc = system_high_contrast();
        let theme = get_ui_theme(self.dark_theme);
        // SAFETY: Creating themed GDI brushes for dialog and edits.
        let (bg, ed, txt) = unsafe {
            if hc {
                (
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW)),
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW)),
                    COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT)),
                )
            } else {
                (
                    to_colorref(theme.background),
                    to_colorref(theme.surface_elevated),
                    to_colorref(theme.text),
                )
            }
        };
        // SAFETY: Allocating solid GDI brushes wrapped in `OwnedHbrush`.
        unsafe {
            self.theme_brush = OwnedHbrush::from_raw(CreateSolidBrush(bg));
            self.edit_brush = OwnedHbrush::from_raw(CreateSolidBrush(ed));
        }
        if !self.dialog.0.is_null() {
            apply_immersive_dark_title_bar(self.dialog, self.dark_theme && !hc);
            let use_dark = self.dark_theme && !hc;
            for strip in &mut self.dark_strips {
                strip.set_dark(use_dark);
            }
            for ctl in [
                self.theme_combo,
                self.density_combo,
                self.view_mode_combo,
                self.search_scope_combo,
                self.terminal_combo,
                self.preview_size_edit,
                self.startup_path_edit,
                self.vacuum_interval_edit,
                self.vacuum_growth_edit,
            ] {
                apply_native_explorer_theme(ctl, use_dark, NativeExplorerTheme::Combo);
            }
            for ctl in [
                self.preview_check,
                self.restore_session_check,
                self.show_hidden_check,
                self.folders_first_check,
                self.natural_sort_check,
                self.pause_all_check,
                self.exclude_rule_check,
                self.volume_list,
                self.rule_list,
                self.category_list,
                self.shortcut_list,
                self.ok_btn,
                self.cancel_btn,
                self.reset_all_btn,
                self.startup_browse_btn,
                self.add_rule_btn,
                self.remove_rule_btn,
                self.move_up_btn,
                self.move_down_btn,
                self.pause_resume_btn,
                self.add_to_indexing_btn,
                self.add_category_btn,
                self.remove_category_btn,
                self.reset_shortcuts_btn,
            ] {
                apply_native_explorer_theme(ctl, use_dark, NativeExplorerTheme::Explorer);
            }
            for lv in [
                self.volume_list,
                self.rule_list,
                self.category_list,
                self.shortcut_list,
            ] {
                if !lv.0.is_null() {
                    // SAFETY: Applying themed list view colors.
                    unsafe {
                        let _ = SendMessageW(
                            lv,
                            LVM_SETBKCOLOR,
                            Some(WPARAM(0)),
                            Some(LPARAM(ed.0 as isize)),
                        );
                        let _ = SendMessageW(
                            lv,
                            LVM_SETTEXTBKCOLOR,
                            Some(WPARAM(0)),
                            Some(LPARAM(ed.0 as isize)),
                        );
                        let _ = SendMessageW(
                            lv,
                            LVM_SETTEXTCOLOR,
                            Some(WPARAM(0)),
                            Some(LPARAM(txt.0 as isize)),
                        );
                    }
                }
            }
            // SAFETY: Repainting dialog after theme update.
            unsafe {
                let _ = InvalidateRect(Some(self.dialog), None, true);
            }
        }
    }

    fn layout_controls(&mut self) {
        if self.dialog.0.is_null() {
            return;
        }
        let scale = dpi_scale_for_window(self.dialog);
        let lay = compute_settings_layout(scale);
        let segoe = to_wide_null("Segoe UI");
        let font_h = -(14.0 * scale + 0.5) as i32;
        // SAFETY: Creating DPI-scaled GDI font.
        self.body_font = OwnedHfont::from_raw(unsafe {
            CreateFontW(
                font_h,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                u32::from(DEFAULT_PITCH.0),
                PCWSTR(segoe.as_ptr()),
            )
        });
        let fw = self.body_font.as_ref().map_or(0, |f| f.as_raw().0 as usize);

        // SAFETY: Positioning all 6-tab settings controls via `DeferWindowPos`.
        unsafe {
            let mut hdwp = BeginDeferWindowPos(48).unwrap_or_default();
            let mut place = |ctl: HWND, r: RECT| {
                if ctl.0.is_null() {
                    return;
                }
                if fw != 0 {
                    let _ = SendMessageW(ctl, WM_SETFONT, Some(WPARAM(fw)), Some(LPARAM(0)));
                }
                let w = r.right - r.left;
                let h = r.bottom - r.top;
                if !hdwp.0.is_null()
                    && let Ok(next) = DeferWindowPos(
                        hdwp,
                        ctl,
                        None,
                        r.left,
                        r.top,
                        w,
                        h,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                {
                    hdwp = next;
                } else {
                    let _ = SetWindowPos(
                        ctl,
                        None,
                        r.left,
                        r.top,
                        w,
                        h,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            };

            place(self.tab_control, lay.tab_control);
            place(self.reset_all_btn, lay.reset_all);
            place(self.ok_btn, lay.ok_btn);
            place(self.cancel_btn, lay.cancel_btn);

            place(self.appearance_header, lay.appearance_hdr);
            place(self.theme_label, lay.theme_lbl);
            place(self.theme_combo, lay.theme_combo);
            place(self.density_label, lay.density_lbl);
            place(self.density_combo, lay.density_combo);
            place(self.view_mode_label, lay.view_mode_lbl);
            place(self.view_mode_combo, lay.view_mode_combo);
            place(self.appearance_hint, lay.appearance_hint);
            place(self.preview_header, lay.preview_hdr);
            place(self.preview_check, lay.preview_check);
            place(self.preview_size_label, lay.preview_size_lbl);
            place(self.preview_size_edit, lay.preview_size_edit);
            place(self.preview_size_hint, lay.preview_size_hint);

            place(self.search_scope_label, lay.search_scope_lbl);
            place(self.search_scope_combo, lay.search_scope_combo);

            place(self.startup_label, lay.startup_lbl);
            place(self.startup_path_edit, lay.startup_path_edit);
            place(self.startup_browse_btn, lay.startup_browse_btn);
            place(self.restore_session_check, lay.restore_session_check);
            place(self.show_hidden_check, lay.show_hidden_check);
            place(self.folders_first_check, lay.folders_first_check);
            place(self.natural_sort_check, lay.natural_sort_check);
            place(self.terminal_label, lay.terminal_lbl);
            place(self.terminal_combo, lay.terminal_combo);

            place(self.volume_list, lay.volume_list);
            place(self.status_detail, lay.status_detail);
            place(self.pause_all_check, lay.pause_all_check);
            place(self.rule_list, lay.rule_list);
            place(self.add_rule_btn, lay.add_rule_btn);
            place(self.remove_rule_btn, lay.remove_rule_btn);
            place(self.move_up_btn, lay.move_up_btn);
            place(self.move_down_btn, lay.move_down_btn);
            place(self.pause_resume_btn, lay.pause_resume_btn);
            place(self.add_to_indexing_btn, lay.add_to_indexing_btn);
            place(self.exclude_rule_check, lay.exclude_rule_check);
            place(self.vacuum_interval_label, lay.vacuum_interval_lbl);
            place(self.vacuum_interval_edit, lay.vacuum_interval_edit);
            place(self.vacuum_growth_label, lay.vacuum_growth_lbl);
            place(self.vacuum_growth_edit, lay.vacuum_growth_edit);

            place(self.category_list, lay.category_list);
            place(self.add_category_btn, lay.add_category_btn);
            place(self.remove_category_btn, lay.remove_category_btn);

            place(self.shortcut_list, lay.shortcut_list);
            place(self.reset_shortcuts_btn, lay.reset_shortcuts_btn);

            if !hdwp.0.is_null() {
                let _ = EndDeferWindowPos(hdwp);
            }

            let _ = SendMessageW(
                self.volume_list,
                LVM_SETCOLUMNWIDTH,
                Some(WPARAM(0)),
                Some(LPARAM(lay.volume_col_w as isize)),
            );
            let _ = SendMessageW(
                self.volume_list,
                LVM_SETCOLUMNWIDTH,
                Some(WPARAM(1)),
                Some(LPARAM(lay.status_col_w as isize)),
            );
            let _ = SendMessageW(
                self.rule_list,
                LVM_SETCOLUMNWIDTH,
                Some(WPARAM(0)),
                Some(LPARAM(lay.rule_col_w as isize)),
            );
            let _ = SendMessageW(
                self.rule_list,
                LVM_SETCOLUMNWIDTH,
                Some(WPARAM(1)),
                Some(LPARAM(lay.path_col_w as isize)),
            );
            let _ = SendMessageW(
                self.category_list,
                LVM_SETCOLUMNWIDTH,
                Some(WPARAM(0)),
                Some(LPARAM(lay.category_col_w as isize)),
            );
            let _ = SendMessageW(
                self.category_list,
                LVM_SETCOLUMNWIDTH,
                Some(WPARAM(1)),
                Some(LPARAM(lay.extensions_col_w as isize)),
            );
            let _ = SendMessageW(
                self.shortcut_list,
                LVM_SETCOLUMNWIDTH,
                Some(WPARAM(0)),
                Some(LPARAM(lay.command_col_w as isize)),
            );
            let _ = SendMessageW(
                self.shortcut_list,
                LVM_SETCOLUMNWIDTH,
                Some(WPARAM(1)),
                Some(LPARAM(lay.shortcut_col_w as isize)),
            );
        }
    }

    fn switch_page(&mut self, page_index: usize) {
        self.current_page = page_index.min(5);
        let mapping: &[(HWND, SettingsPageControls)] = &[
            (
                self.appearance_header,
                SettingsPageControls::APPEARANCE_HEADER,
            ),
            (self.theme_label, SettingsPageControls::THEME_LABEL),
            (self.theme_combo, SettingsPageControls::THEME_COMBO),
            (self.density_label, SettingsPageControls::DENSITY_LABEL),
            (self.density_combo, SettingsPageControls::DENSITY_COMBO),
            (self.view_mode_label, SettingsPageControls::VIEW_MODE_LABEL),
            (self.view_mode_combo, SettingsPageControls::VIEW_MODE_COMBO),
            (self.appearance_hint, SettingsPageControls::APPEARANCE_HINT),
            (self.preview_header, SettingsPageControls::PREVIEW_HEADER),
            (self.preview_check, SettingsPageControls::PREVIEW_CHECK),
            (
                self.preview_size_label,
                SettingsPageControls::PREVIEW_SIZE_LABEL,
            ),
            (
                self.preview_size_edit,
                SettingsPageControls::PREVIEW_SIZE_EDIT,
            ),
            (
                self.preview_size_hint,
                SettingsPageControls::PREVIEW_SIZE_HINT,
            ),
            (
                self.search_scope_label,
                SettingsPageControls::SEARCH_SCOPE_LABEL,
            ),
            (self.search_scope_combo, SettingsPageControls::SEARCH_SCOPE),
            (self.startup_label, SettingsPageControls::STARTUP_LABEL),
            (self.startup_path_edit, SettingsPageControls::STARTUP_PATH),
            (
                self.startup_browse_btn,
                SettingsPageControls::STARTUP_BROWSE,
            ),
            (
                self.restore_session_check,
                SettingsPageControls::RESTORE_SESSION,
            ),
            (self.show_hidden_check, SettingsPageControls::SHOW_HIDDEN),
            (
                self.folders_first_check,
                SettingsPageControls::FOLDERS_FIRST,
            ),
            (self.natural_sort_check, SettingsPageControls::NATURAL_SORT),
            (self.terminal_label, SettingsPageControls::TERMINAL_LABEL),
            (self.terminal_combo, SettingsPageControls::TERMINAL_COMBO),
            (self.volume_list, SettingsPageControls::VOLUME_LIST),
            (self.rule_list, SettingsPageControls::RULE_LIST),
            (self.status_detail, SettingsPageControls::STATUS_DETAIL),
            (self.add_rule_btn, SettingsPageControls::ADD_RULE),
            (self.exclude_rule_check, SettingsPageControls::EXCLUDE_RULE),
            (self.remove_rule_btn, SettingsPageControls::REMOVE_RULE),
            (self.move_up_btn, SettingsPageControls::MOVE_UP),
            (self.move_down_btn, SettingsPageControls::MOVE_DOWN),
            (self.pause_all_check, SettingsPageControls::PAUSE_ALL),
            (self.pause_resume_btn, SettingsPageControls::PAUSE_RESUME),
            (
                self.add_to_indexing_btn,
                SettingsPageControls::ADD_TO_INDEXING,
            ),
            (
                self.vacuum_interval_label,
                SettingsPageControls::VACUUM_INTERVAL_LABEL,
            ),
            (
                self.vacuum_interval_edit,
                SettingsPageControls::VACUUM_INTERVAL_EDIT,
            ),
            (
                self.vacuum_growth_label,
                SettingsPageControls::VACUUM_GROWTH_LABEL,
            ),
            (
                self.vacuum_growth_edit,
                SettingsPageControls::VACUUM_GROWTH_EDIT,
            ),
            (self.category_list, SettingsPageControls::CATEGORY_LIST),
            (self.add_category_btn, SettingsPageControls::ADD_CATEGORY),
            (
                self.remove_category_btn,
                SettingsPageControls::REMOVE_CATEGORY,
            ),
            (self.shortcut_list, SettingsPageControls::SHORTCUT_LIST),
            (
                self.reset_shortcuts_btn,
                SettingsPageControls::RESET_SHORTCUTS,
            ),
        ];

        for &(hwnd, ctrl) in mapping {
            if !hwnd.0.is_null() {
                let show = settings_control_on_page(ctrl, self.current_page);
                // SAFETY: Showing/hiding tab page controls based on `SettingsPages`.
                unsafe {
                    let _ = ShowWindow(hwnd, if show { SW_SHOW } else { SW_HIDE });
                }
            }
        }
    }

    fn populate_all_pages(&mut self) {
        // Tab 0: General
        // SAFETY: Populating Win32 combo boxes & checkboxes for General, Search, Navigation.
        unsafe {
            let _ = SendMessageW(
                self.theme_combo,
                CB_SETCURSEL,
                Some(WPARAM(match self.settings_draft.theme {
                    ThemePreference::Light => 0,
                    ThemePreference::Dark => 1,
                    ThemePreference::FollowSystem => 2,
                })),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                self.density_combo,
                CB_SETCURSEL,
                Some(WPARAM(match self.settings_draft.density {
                    DensityPreference::Compact => 0,
                    DensityPreference::Comfortable => 1,
                })),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                self.view_mode_combo,
                CB_SETCURSEL,
                Some(WPARAM(match self.settings_draft.default_view_mode {
                    BrowseViewMode::Columns | BrowseViewMode::Details => 0,
                    BrowseViewMode::Grid => 1,
                })),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                self.preview_check,
                BM_SETCHECK,
                Some(WPARAM(if self.settings_draft.preview_enabled {
                    BST_CHECKED_VAL
                } else {
                    BST_UNCHECKED_VAL
                })),
                Some(LPARAM(0)),
            );
        }
        let mb = (self.settings_draft.max_auto_preview_bytes / (1024 * 1024)).clamp(1, 512);
        set_ctrl_text(self.preview_size_edit, &mb.to_string());

        // Tab 1: Search
        let scope_idx = match self.settings_draft.default_search_scope.as_str() {
            "Current Folder" => 0,
            "Current Folder + Subfolders" => 1,
            "Current Drive" => 2,
            "All Indexed Locations" => 3,
            _ => 4,
        };
        // SAFETY: Setting Search page controls.
        unsafe {
            let _ = SendMessageW(
                self.search_scope_combo,
                CB_SETCURSEL,
                Some(WPARAM(scope_idx)),
                Some(LPARAM(0)),
            );
        }

        // Tab 2: Navigation
        set_ctrl_text(
            self.startup_path_edit,
            &self.settings_draft.startup_location,
        );
        let term_idx = match self.settings_draft.preferred_terminal.as_str() {
            "Windows Terminal" => 1,
            "PowerShell" => 2,
            "Command Prompt" => 3,
            _ => 0,
        };
        // SAFETY: Setting Navigation checkboxes & terminal combo.
        unsafe {
            let _ = SendMessageW(
                self.restore_session_check,
                BM_SETCHECK,
                Some(WPARAM(if self.settings_draft.restore_previous_session {
                    BST_CHECKED_VAL
                } else {
                    BST_UNCHECKED_VAL
                })),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                self.show_hidden_check,
                BM_SETCHECK,
                Some(WPARAM(if self.settings_draft.show_hidden_files {
                    BST_CHECKED_VAL
                } else {
                    BST_UNCHECKED_VAL
                })),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                self.folders_first_check,
                BM_SETCHECK,
                Some(WPARAM(if self.settings_draft.folders_first {
                    BST_CHECKED_VAL
                } else {
                    BST_UNCHECKED_VAL
                })),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                self.natural_sort_check,
                BM_SETCHECK,
                Some(WPARAM(if self.settings_draft.natural_sort {
                    BST_CHECKED_VAL
                } else {
                    BST_UNCHECKED_VAL
                })),
                Some(LPARAM(0)),
            );
            let _ = SendMessageW(
                self.terminal_combo,
                CB_SETCURSEL,
                Some(WPARAM(term_idx)),
                Some(LPARAM(0)),
            );
        }

        // Tab 3: Indexing
        self.populate_indexing_page();
        // Tab 4: Storage
        self.populate_storage_page();
        // Tab 5: Shortcuts
        self.populate_shortcuts_page();
    }

    fn populate_indexing_page(&mut self) {
        self.volumes.clear();
        let drives = query_all_drive_metadata();
        for d in drives {
            if d.drive_type != DRIVE_FIXED_TYPE && d.drive_type != DRIVE_REMOVABLE_TYPE {
                continue;
            }
            let existing = self
                .settings_draft
                .indexing
                .iter()
                .find(|v| windows_path_equal(&v.key, &d.root_path));
            self.volumes.push(VolumeToggle {
                path: d.root_path.clone(),
                display_name: d.display_name(),
                indexed: existing.is_some_and(|v| v.enabled),
                in_selection: existing.is_some(),
            });
        }
        set_ctrl_text(
            self.vacuum_interval_edit,
            &self
                .settings_draft
                .vacuum_interval_hours
                .clamp(1, 8760)
                .to_string(),
        );
        set_ctrl_text(
            self.vacuum_growth_edit,
            &self
                .settings_draft
                .vacuum_size_growth_percent
                .clamp(1, 1000)
                .to_string(),
        );
        self.update_volume_list();
        self.update_rule_list();
        self.refresh_volume_statuses();
    }

    fn status_text_for_volume(&self, volume_idx: usize) -> String {
        let Some(v) = self.volumes.get(volume_idx) else {
            return String::new();
        };
        if !v.in_selection {
            return "Pending decision".to_owned();
        }
        if !v.indexed {
            return "Disabled".to_owned();
        }
        if !self.volume_status_received {
            return "Checking\u{2026}".to_owned();
        }
        let letter = v
            .path
            .as_bytes()
            .first()
            .copied()
            .unwrap_or(0)
            .to_ascii_uppercase();
        let flags = self.volume_status_flags.get(&letter).copied().unwrap_or(0);
        if (flags & 0x10) != 0 {
            return "Paused".to_owned();
        }
        let conds = VolumeIndexConditions {
            privileged_connection_active: self.engine_active,
            reachable: (flags & 0x01) == 0,
            scanning: (flags & 0x02) != 0,
            needs_reconciliation: (flags & 0x04) != 0,
            partially_indexed: (flags & 0x08) != 0,
        };
        index_health_name(derive_index_health(&conds)).to_owned()
    }

    fn update_volume_list(&mut self) {
        if self.volume_list.0.is_null() {
            return;
        }
        // Rebuilding the rows drops the selection that the buttons below the list act on.
        let selected = lv_selected_index(self.volume_list);
        self.updating_volume_list = true;
        // SAFETY: Updating `SysListView32` volume list rows and checkboxes.
        unsafe {
            let _ = SendMessageW(
                self.volume_list,
                LVM_DELETEALLITEMS,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }
        for (i, v) in self.volumes.iter().enumerate() {
            let status = self.status_text_for_volume(i);
            lv_insert_row(self.volume_list, i, &[&v.display_name, &status]);
            lv_set_check(self.volume_list, i, v.indexed);
        }
        if let Some(row) = selected.filter(|&row| row < self.volumes.len()) {
            lv_select_row(self.volume_list, row);
        }
        self.updating_volume_list = false;
        self.update_status_explanation(selected.unwrap_or(0));
    }

    fn update_volume_status_row(&self, row: usize) {
        if self.volume_list.0.is_null() || row >= self.volumes.len() {
            return;
        }
        let status = self.status_text_for_volume(row);
        let mut sw = to_wide_null(&status);
        let mut sub = LVITEMW {
            iSubItem: 1,
            pszText: windows_core::PWSTR(sw.as_mut_ptr()),
            ..Default::default()
        };
        // SAFETY: Updating volume row status subitem in `SysListView32`.
        unsafe {
            let _ = SendMessageW(
                self.volume_list,
                LVM_SETITEMTEXTW,
                Some(WPARAM(row)),
                Some(LPARAM((&raw mut sub) as isize)),
            );
        }
    }

    fn update_rule_list(&self) {
        if self.rule_list.0.is_null() {
            return;
        }
        // SAFETY: Clearing rule list view.
        unsafe {
            let _ = SendMessageW(
                self.rule_list,
                LVM_DELETEALLITEMS,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }
        let Some(sel) =
            lv_selected_index(self.volume_list).or_else(|| (!self.volumes.is_empty()).then_some(0))
        else {
            return;
        };
        let Some(v) = self.volumes.get(sel) else {
            return;
        };
        if let Some(vol_setting) = self
            .settings_draft
            .indexing
            .iter()
            .find(|vs| windows_path_equal(&vs.key, &v.path))
        {
            for (r_idx, rule) in vol_setting.rules.iter().enumerate() {
                let kind = if rule.include { "Include" } else { "Exclude" };
                lv_insert_row(self.rule_list, r_idx, &[kind, &rule.path]);
            }
        }
    }

    fn refresh_volume_statuses(&mut self) {
        let Some(bridge) = self.engine_bridge.clone() else {
            return;
        };
        let expected_gen = self.volume_status_gen;
        if expected_gen == 0 || self.dialog.0.is_null() {
            return;
        }
        let delivery = Arc::clone(&self.volume_status_delivery);
        let alive = Arc::clone(&self.alive);
        bridge.request_volume_status(Box::new(move |records| {
            if !alive.load(Ordering::Acquire) {
                return;
            }
            let _ = delivery.publish(expected_gen, records);
        }));
    }

    fn apply_volume_statuses(&mut self, records: Vec<BridgeVolumeStatusRecord>) {
        self.volume_status_flags.clear();
        for rec in &records {
            let mut f = rec.condition_flags;
            if rec.is_paused {
                f |= 0x10;
            }
            if rec.is_scanning {
                f |= 0x02;
            }
            self.volume_status_flags
                .insert(rec.drive_letter.to_ascii_uppercase(), f);
        }
        self.volume_status_received = true;
        self.update_volume_list();
    }

    fn update_status_explanation(&self, volume_idx: usize) {
        if let Some(v) = self.volumes.get(volume_idx) {
            let text = format!(
                "{}: {}",
                v.display_name,
                self.status_text_for_volume(volume_idx)
            );
            set_ctrl_text(self.status_detail, &text);
        } else {
            set_ctrl_text(
                self.status_detail,
                "Select a volume to view indexing health.",
            );
        }
    }

    fn ensure_storage_categories(&mut self) {
        if self.settings_draft.storage_categories.is_empty() {
            self.settings_draft.storage_categories = CategoryEngine::new().save_to_settings();
        }
    }

    fn populate_storage_page(&mut self) {
        if self.category_list.0.is_null() {
            return;
        }
        // SAFETY: Populating storage category list view.
        unsafe {
            let _ = SendMessageW(
                self.category_list,
                LVM_DELETEALLITEMS,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }
        let defaults_fallback;
        let entries: &[(String, String)] = if self.settings_draft.storage_categories.is_empty() {
            defaults_fallback = CategoryEngine::new().save_to_settings();
            &defaults_fallback
        } else {
            &self.settings_draft.storage_categories
        };
        for (i, (name, exts)) in entries.iter().enumerate() {
            lv_insert_row(self.category_list, i, &[name, exts]);
        }
    }

    fn populate_shortcuts_page(&mut self) {
        if self.shortcut_list.0.is_null() {
            return;
        }
        // SAFETY: Populating keyboard shortcuts list view.
        unsafe {
            let _ = SendMessageW(
                self.shortcut_list,
                LVM_DELETEALLITEMS,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }
        self.shortcut_row_command_ids.clear();
        for (i, cmd) in self.registry.commands().iter().enumerate() {
            if cmd.palette_hidden {
                continue;
            }
            let row = self.shortcut_row_command_ids.len();
            self.shortcut_row_command_ids.push(cmd.command_id.clone());
            let chord_str = self
                .shortcut_draft
                .find_by_command(&cmd.command_id)
                .map_or_else(String::new, |b| format_key_chord(b.chord));
            let _ = i;
            lv_insert_row(self.shortcut_list, row, &[&cmd.display_name, &chord_str]);
        }
    }

    fn save_current_page(&mut self) {
        // Persist edits from controls into `self.settings_draft`.
        // SAFETY: Reading combo/checkbox states from child controls.
        unsafe {
            self.settings_draft.theme = match SendMessageW(
                self.theme_combo,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0
            {
                0 => ThemePreference::Light,
                1 => ThemePreference::Dark,
                _ => ThemePreference::FollowSystem,
            };
            self.settings_draft.density = match SendMessageW(
                self.density_combo,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0
            {
                1 => DensityPreference::Comfortable,
                _ => DensityPreference::Compact,
            };
            self.settings_draft.default_view_mode = match SendMessageW(
                self.view_mode_combo,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0
            {
                1 => BrowseViewMode::Grid,
                // Both stored values show details; keep the stored one.
                _ if self.settings_draft.default_view_mode == BrowseViewMode::Columns => {
                    BrowseViewMode::Columns
                }
                _ => BrowseViewMode::Details,
            };
            self.settings_draft.preview_enabled = SendMessageW(
                self.preview_check,
                BM_GETCHECK,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as usize
                == BST_CHECKED_VAL;

            let scope_sel = SendMessageW(
                self.search_scope_combo,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            self.settings_draft.default_search_scope = match scope_sel {
                0 => "Current Folder",
                1 => "Current Folder + Subfolders",
                2 => "Current Drive",
                3 => "All Indexed Locations",
                _ => "Everywhere",
            }
            .to_owned();
            self.settings_draft.restore_previous_session = SendMessageW(
                self.restore_session_check,
                BM_GETCHECK,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as usize
                == BST_CHECKED_VAL;
            self.settings_draft.show_hidden_files = SendMessageW(
                self.show_hidden_check,
                BM_GETCHECK,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as usize
                == BST_CHECKED_VAL;
            self.settings_draft.folders_first = SendMessageW(
                self.folders_first_check,
                BM_GETCHECK,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as usize
                == BST_CHECKED_VAL;
            self.settings_draft.natural_sort = SendMessageW(
                self.natural_sort_check,
                BM_GETCHECK,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as usize
                == BST_CHECKED_VAL;
            let term_sel = SendMessageW(
                self.terminal_combo,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            self.settings_draft.preferred_terminal = match term_sel {
                1 => "Windows Terminal",
                2 => "PowerShell",
                3 => "Command Prompt",
                _ => "Auto",
            }
            .to_owned();
        }

        let mb = read_ctrl_text(self.preview_size_edit)
            .trim()
            .parse::<u64>()
            .unwrap_or(16)
            .clamp(1, 512);
        self.settings_draft.max_auto_preview_bytes = mb * 1024 * 1024;
        self.settings_draft.startup_location = read_ctrl_text(self.startup_path_edit);
        self.settings_draft.vacuum_interval_hours = read_ctrl_text(self.vacuum_interval_edit)
            .trim()
            .parse::<u64>()
            .unwrap_or(24)
            .clamp(1, 8760);
        self.settings_draft.vacuum_size_growth_percent = read_ctrl_text(self.vacuum_growth_edit)
            .trim()
            .parse::<u64>()
            .unwrap_or(10)
            .clamp(1, 1000);

        for (i, vol) in self.volumes.iter_mut().enumerate() {
            let checked = lv_get_check(self.volume_list, i);
            vol.indexed = checked;
            if let Some(vs) = self
                .settings_draft
                .indexing
                .iter_mut()
                .find(|s| windows_path_equal(&s.key, &vol.path))
            {
                vs.enabled = checked;
            } else if checked {
                vol.in_selection = true;
                self.settings_draft.indexing.push(VolumeSetting {
                    key: vol.path.clone(),
                    enabled: true,
                    rules: Vec::new(),
                });
            }
        }
    }

    fn commit_and_close(&mut self) {
        self.finish_category_edit();
        self.finish_shortcut_edit();
        self.save_current_page();
        self.warn_about_unmatchable_extensions();

        let s_path = settings_path();
        let sc_path = shortcut_settings_path();
        let bridge = self.engine_bridge.clone();
        let on_changed = self.on_changed.as_ref();
        let mut reload_cb = || {
            if let Some(b) = bridge.as_ref() {
                b.reload_indexing_config();
            }
        };
        let mut changed_cb = || {
            if let Some(cb) = on_changed {
                cb();
            }
            notify_global_settings_committed();
        };

        let report = commit_staged_drafts(
            &mut self.settings_base,
            &mut self.settings_draft,
            &mut self.shortcut_base_json,
            &self.shortcut_draft,
            &self.registry,
            s_path.as_deref(),
            sc_path.as_deref(),
            false,
            &mut reload_cb,
            &mut changed_cb,
        );

        if report.should_close {
            self.hide_internal();
        } else if !self.dialog.0.is_null() {
            let text_w = to_wide_null(&report.status_message);
            let title_w = to_wide_null("Settings Save Failed");
            // SAFETY: Displaying accurate partial/full persistence error while keeping dialog open for retry.
            unsafe {
                let _ = MessageBoxW(
                    Some(self.dialog),
                    PCWSTR(text_w.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
    }

    fn discard_drafts_and_hide(&mut self) {
        self.settings_draft = self.settings_base.clone();
        self.shortcut_draft.reset_defaults(&self.registry);
        if let Some(ref json) = self.shortcut_base_json {
            let _ = self
                .shortcut_draft
                .load_json_str(json, &self.registry, |_| {});
        }
        self.hide_internal();
    }

    fn hide_internal(&mut self) {
        self.visible = false;
        if !self.dialog.0.is_null() {
            // SAFETY: Hiding Settings dialog window.
            unsafe {
                let _ = ShowWindow(self.dialog, SW_HIDE);
            }
        }
        if !self.owner.0.is_null() {
            // SAFETY: Restoring focus to owner window when valid.
            unsafe {
                if IsWindow(Some(self.owner)).as_bool() {
                    let _ = SetForegroundWindow(self.owner);
                    let _ = SetFocus(Some(self.owner));
                }
            }
        }
    }

    fn pick_folder(&self, title: &str) -> Option<String> {
        let title_w = to_wide_null(title);
        // SAFETY: Opening COM `IFileOpenDialog` folder picker.
        unsafe {
            let Ok(dlg): windows_core::Result<IFileOpenDialog> =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            else {
                return None;
            };
            let _ = dlg.SetTitle(PCWSTR(title_w.as_ptr()));
            if let Ok(opts) = dlg.GetOptions() {
                let _ = dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
            }
            if dlg.Show(Some(self.dialog)).is_ok()
                && let Ok(item) = dlg.GetResult()
                && let Ok(pwstr) = item.GetDisplayName(SIGDN_FILESYSPATH)
                && !pwstr.is_null()
            {
                let path = pwstr.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pwstr.0.cast::<c_void>()));
                if !path.is_empty() {
                    return Some(path);
                }
            }
        }
        None
    }

    fn browse_startup_folder(&self) {
        if let Some(path) = self.pick_folder("Select Startup Folder") {
            set_ctrl_text(self.startup_path_edit, &path);
        }
    }

    fn add_volume_rule(&mut self) {
        let Some(path) = self.pick_folder("Select Folder for Indexing Rule") else {
            return;
        };
        // SAFETY: Reading `Exclude` rule checkbox state.
        let include = unsafe {
            SendMessageW(
                self.exclude_rule_check,
                BM_GETCHECK,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as usize
                != BST_CHECKED_VAL
        };
        if !self.add_rule_for_folder(path, include) {
            let text_w = to_wide_null("This folder is not on a drive that can be indexed.");
            let title_w = to_wide_null("Add Rule");
            // SAFETY: Both strings are NUL-terminated and outlive the modal call.
            unsafe {
                let _ = MessageBoxW(
                    Some(self.dialog),
                    PCWSTR(text_w.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
    }

    /// Adds a rule to the drive that holds `path`, whichever drive is selected: rules of any
    /// other drive never apply to the folder. Returns `false` when no listed drive holds it.
    fn add_rule_for_folder(&mut self, path: String, include: bool) -> bool {
        let root = std::path::Path::new(&path)
            .ancestors()
            .last()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(volume) = self
            .volumes
            .iter()
            .position(|v| windows_path_equal(&v.path, &root))
        else {
            return false;
        };
        let volume_key = self.volumes[volume].path.clone();

        let vs_idx = match self
            .settings_draft
            .indexing
            .iter()
            .position(|s| windows_path_equal(&s.key, &volume_key))
        {
            Some(idx) => idx,
            None => {
                self.settings_draft.indexing.push(VolumeSetting {
                    key: volume_key,
                    enabled: true,
                    rules: Vec::new(),
                });
                self.settings_draft.indexing.len() - 1
            }
        };

        let rules = &mut self.settings_draft.indexing[vs_idx].rules;
        if !rules
            .iter()
            .any(|r| windows_path_equal(&r.path, &path) && r.include == include)
        {
            rules.push(DirectoryRule { path, include });
        }
        lv_select_row(self.volume_list, volume);
        self.update_rule_list();
        true
    }

    fn begin_category_edit(&mut self, row: usize, col: usize) {
        self.finish_category_edit();
        self.ensure_storage_categories();
        if row >= self.settings_draft.storage_categories.len() {
            return;
        }
        let initial = if col == 0 {
            self.settings_draft.storage_categories[row].0.clone()
        } else {
            self.settings_draft.storage_categories[row].1.clone()
        };
        self.category_edit_row = Some(row);
        self.category_edit_col = col;
        *self.category_pending.lock() = None;
        let (x, y, w, h) = lv_subitem_rect(self.category_list, row, col).map_or_else(
            || {
                let x = if col == 0 { 8 } else { 150 };
                (x, (row as i32 + 1) * 20, 220, 22)
            },
            |r| {
                (
                    r.left,
                    r.top,
                    (r.right - r.left).max(40),
                    (r.bottom - r.top).max(18),
                )
            },
        );
        let ed = create_dlg_child(
            self.category_list,
            "EDIT",
            &initial,
            0,
            WS_CHILD.0 | WS_VISIBLE.0 | WS_BORDER.0 | ES_AUTOHSCROLL as u32,
            0,
        );
        self.category_edit = ed;
        if !ed.0.is_null() {
            // SAFETY: Positioning inline editor over category subitem cell and focusing.
            unsafe {
                if let Some(f) = self.body_font.as_ref() {
                    let _ = SendMessageW(
                        ed,
                        WM_SETFONT,
                        Some(WPARAM(f.as_raw().0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
                let _ = SetWindowPos(ed, None, x, y, w, h, SWP_NOZORDER);
                let _ = SetFocus(Some(ed));
            }
            self.category_subclass = SubclassGuard::attach(
                ed,
                K_CATEGORY_EDIT_SUBCLASS_ID,
                InlineEditSubState {
                    dialog: self.dialog,
                    finish_msg: K_WM_FINISH_CATEGORY_EDIT,
                    pending: Arc::clone(&self.category_pending),
                },
                category_edit_subclass_proc,
            );
        }
    }

    fn finish_category_edit(&mut self) {
        let pending = self.category_pending.lock().take();
        if let Some(row) = self.category_edit_row.take()
            && !self.category_edit.0.is_null()
        {
            if pending.is_none_or(|p| p.accept) {
                let val = read_ctrl_text(self.category_edit);
                if let Some(entry) = self.settings_draft.storage_categories.get_mut(row) {
                    if self.category_edit_col == 0 {
                        entry.0 = val;
                    } else {
                        entry.1 = val;
                    }
                }
                self.populate_storage_page();
            }
            self.category_subclass = None;
            // SAFETY: Destroying inline category editor control.
            unsafe {
                let _ = DestroyWindow(self.category_edit);
            }
            self.category_edit = HWND::default();
        }
    }

    /// Tells about new category extensions that no file can have. Only when they are saved: a
    /// message when the cell loses the focus would swallow the click that took it.
    fn warn_about_unmatchable_extensions(&self) {
        let before = &self.settings_base.storage_categories;
        let unmatchable: Vec<&str> = self
            .settings_draft
            .storage_categories
            .iter()
            .filter(|entry| !before.contains(entry))
            .flat_map(|(_, extensions)| unmatchable_rule_extensions(extensions))
            .collect();
        if unmatchable.is_empty() {
            return;
        }
        let msg = to_wide_null(&format!(
            "These extensions match no files: {}\n\nStorage analysis goes by the part after the \
             last dot. For example, use .gz instead of .tar.gz.",
            unmatchable.join("; ")
        ));
        let cap = to_wide_null("Storage categories");
        // SAFETY: Both texts are NUL-terminated and outlive the call.
        unsafe {
            let _ = MessageBoxW(
                Some(self.dialog),
                PCWSTR(msg.as_ptr()),
                PCWSTR(cap.as_ptr()),
                MB_OK | MB_ICONWARNING,
            );
        }
    }

    fn begin_shortcut_edit(&mut self, row: usize) {
        self.finish_shortcut_edit();
        if row >= self.shortcut_row_command_ids.len() {
            return;
        }
        self.shortcut_edit_row = Some(row);
        *self.shortcut_pending.lock() = None;
        let (x, y, w, h) = lv_subitem_rect(self.shortcut_list, row, 1).map_or_else(
            || (250, (row as i32 + 1) * 20, 210, 22),
            |r| {
                (
                    r.left,
                    r.top,
                    (r.right - r.left).max(80),
                    (r.bottom - r.top).max(18),
                )
            },
        );
        let ed = create_dlg_child(
            self.shortcut_list,
            "EDIT",
            "Press shortcut keys\u{2026}",
            0,
            WS_CHILD.0 | WS_VISIBLE.0 | WS_BORDER.0,
            0,
        );
        self.shortcut_edit = ed;
        if !ed.0.is_null() {
            // SAFETY: Positioning inline shortcut recorder over shortcut cell and focusing.
            unsafe {
                if let Some(f) = self.body_font.as_ref() {
                    let _ = SendMessageW(
                        ed,
                        WM_SETFONT,
                        Some(WPARAM(f.as_raw().0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
                let _ = SetWindowPos(ed, None, x, y, w, h, SWP_NOZORDER);
                let _ = SetFocus(Some(ed));
            }
            self.shortcut_subclass = SubclassGuard::attach(
                ed,
                K_SHORTCUT_EDIT_SUBCLASS_ID,
                InlineEditSubState {
                    dialog: self.dialog,
                    finish_msg: K_WM_FINISH_SHORTCUT_EDIT,
                    pending: Arc::clone(&self.shortcut_pending),
                },
                shortcut_edit_subclass_proc,
            );
        }
    }

    fn finish_shortcut_edit(&mut self) {
        let pending = self.shortcut_pending.lock().take();
        if let Some(row) = self.shortcut_edit_row.take()
            && !self.shortcut_edit.0.is_null()
        {
            self.shortcut_subclass = None;
            // SAFETY: Destroying inline shortcut recorder control.
            unsafe {
                let _ = DestroyWindow(self.shortcut_edit);
            }
            self.shortcut_edit = HWND::default();

            if let Some(act) = pending
                && act.accept
                && let Some(chord) = act.captured_chord
                && let Some(cmd_id) = self.shortcut_row_command_ids.get(row).cloned()
            {
                if ShortcutMap::is_windows_reserved(chord) {
                    let msg = to_wide_null("Alt+F4 is reserved by Windows.");
                    let cap = to_wide_null("Shortcut");
                    // SAFETY: Notifying user of reserved Windows shortcut.
                    unsafe {
                        let _ = MessageBoxW(
                            Some(self.dialog),
                            PCWSTR(msg.as_ptr()),
                            PCWSTR(cap.as_ptr()),
                            MB_OK | MB_ICONWARNING,
                        );
                    }
                    return;
                }
                match self.shortcut_draft.rebind(&cmd_id, chord, false) {
                    RebindResult::Applied => self.populate_shortcuts_page(),
                    RebindResult::Conflict => {
                        let msg = to_wide_null(
                            "That shortcut is already assigned to another command. Reassign it?",
                        );
                        let cap = to_wide_null("Shortcut conflict");
                        // SAFETY: Confirming shortcut conflict reassignment.
                        let yn = unsafe {
                            MessageBoxW(
                                Some(self.dialog),
                                PCWSTR(msg.as_ptr()),
                                PCWSTR(cap.as_ptr()),
                                MB_YESNO | MB_ICONWARNING,
                            )
                        };
                        if yn == IDYES {
                            let _ = self.shortcut_draft.rebind(&cmd_id, chord, true);
                            self.populate_shortcuts_page();
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `SettingsInner` is heap-pinned in `SettingsDialog` while `dialog` exists.
    unsafe {
        let mut inner_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsInner;
        if msg == WM_NCCREATE && lparam.0 != 0 {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            inner_ptr = cs.lpCreateParams.cast::<SettingsInner>();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, inner_ptr as isize);
        }
        let Some(inner) = inner_ptr.as_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        match msg {
            WM_CREATE => {
                inner.dialog = hwnd;
                inner.volume_status_gen = inner.volume_status_delivery.bind(hwnd);
                let st = WS_CHILD.0 | WS_VISIBLE.0;
                let chk = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32;
                let ed = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32;
                let cmb = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | CBS_DROPDOWNLIST as u32;
                let btn = WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_PUSHBUTTON as u32;

                inner.tab_control = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    WC_TABCONTROLW,
                    PCWSTR(to_wide_null("").as_ptr()),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                    0,
                    0,
                    10,
                    10,
                    Some(hwnd),
                    Some(HMENU(K_TAB_CONTROL_ID as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();
                for (i, label) in [
                    "General",
                    "Search",
                    "Navigation",
                    "Indexing",
                    "Storage",
                    "Shortcuts",
                ]
                .into_iter()
                .enumerate()
                {
                    let mut lw = to_wide_null(label);
                    let mut tci = TCITEMW {
                        mask: TCIF_TEXT,
                        pszText: windows_core::PWSTR(lw.as_mut_ptr()),
                        ..Default::default()
                    };
                    let _ = SendMessageW(
                        inner.tab_control,
                        TCM_INSERTITEMW,
                        Some(WPARAM(i)),
                        Some(LPARAM((&raw mut tci) as isize)),
                    );
                }

                inner.reset_all_btn =
                    create_dlg_child(hwnd, "BUTTON", "Reset Defaults", 0, btn, K_RESET_ALL_ID);
                inner.ok_btn = create_dlg_child(
                    hwnd,
                    "BUTTON",
                    "OK",
                    0,
                    WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32,
                    IDOK.0 as usize,
                );
                inner.cancel_btn =
                    create_dlg_child(hwnd, "BUTTON", "Cancel", 0, btn, IDCANCEL.0 as usize);

                // General controls
                inner.appearance_header = create_dlg_child(hwnd, "STATIC", "Appearance", 0, st, 0);
                inner.theme_label = create_dlg_child(hwnd, "STATIC", "Theme:", 0, st, 0);
                inner.theme_combo = create_dlg_child(hwnd, "COMBOBOX", "", 0, cmb, 0);
                for opt in ["Light", "Dark", "Follow system"] {
                    let ow = to_wide_null(opt);
                    let _ = SendMessageW(
                        inner.theme_combo,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(ow.as_ptr() as isize)),
                    );
                }
                inner.density_label = create_dlg_child(hwnd, "STATIC", "Density:", 0, st, 0);
                inner.density_combo = create_dlg_child(hwnd, "COMBOBOX", "", 0, cmb, 0);
                for opt in ["Compact", "Comfortable"] {
                    let ow = to_wide_null(opt);
                    let _ = SendMessageW(
                        inner.density_combo,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(ow.as_ptr() as isize)),
                    );
                }
                inner.view_mode_label = create_dlg_child(hwnd, "STATIC", "Default view:", 0, st, 0);
                inner.view_mode_combo = create_dlg_child(hwnd, "COMBOBOX", "", 0, cmb, 0);
                for opt in ["Details", "Grid"] {
                    let ow = to_wide_null(opt);
                    let _ = SendMessageW(
                        inner.view_mode_combo,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(ow.as_ptr() as isize)),
                    );
                }
                inner.appearance_hint =
                    create_dlg_child(hwnd, "STATIC", "Changes apply when you click OK.", 0, st, 0);
                inner.preview_header = create_dlg_child(hwnd, "STATIC", "Preview", 0, st, 0);
                inner.preview_check =
                    create_dlg_child(hwnd, "BUTTON", "Enable automatic preview", 0, chk, 0);
                inner.preview_size_label = create_dlg_child(
                    hwnd,
                    "STATIC",
                    "Automatic preview size limit (MB):",
                    0,
                    st,
                    0,
                );
                inner.preview_size_edit = create_dlg_child(
                    hwnd,
                    "EDIT",
                    "16",
                    WS_EX_CLIENTEDGE.0,
                    ed | ES_NUMBER as u32,
                    0,
                );
                inner.preview_size_hint =
                    create_dlg_child(hwnd, "STATIC", "Range: 1 to 512 MB", 0, st, 0);

                // Search controls
                inner.search_scope_label =
                    create_dlg_child(hwnd, "STATIC", "Default scope:", 0, st, 0);
                inner.search_scope_combo = create_dlg_child(hwnd, "COMBOBOX", "", 0, cmb, 0);
                for opt in [
                    "Current Folder",
                    "Current Folder + Subfolders",
                    "Current Drive",
                    "All Indexed Locations",
                    "Everywhere",
                ] {
                    let ow = to_wide_null(opt);
                    let _ = SendMessageW(
                        inner.search_scope_combo,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(ow.as_ptr() as isize)),
                    );
                }

                // Navigation controls
                inner.startup_label = create_dlg_child(hwnd, "STATIC", "Startup folder:", 0, st, 0);
                inner.startup_path_edit =
                    create_dlg_child(hwnd, "EDIT", "", WS_EX_CLIENTEDGE.0, ed, 0);
                inner.startup_browse_btn = create_dlg_child(
                    hwnd,
                    "BUTTON",
                    "Browse\u{2026}",
                    0,
                    btn,
                    K_STARTUP_BROWSE_ID,
                );
                inner.restore_session_check = create_dlg_child(
                    hwnd,
                    "BUTTON",
                    "Restore previous tabs and window on startup",
                    0,
                    chk,
                    0,
                );
                inner.show_hidden_check =
                    create_dlg_child(hwnd, "BUTTON", "Show hidden files and folders", 0, chk, 0);
                inner.folders_first_check =
                    create_dlg_child(hwnd, "BUTTON", "Keep folders first when sorting", 0, chk, 0);
                inner.natural_sort_check =
                    create_dlg_child(hwnd, "BUTTON", "Use natural number sorting", 0, chk, 0);
                inner.terminal_label = create_dlg_child(hwnd, "STATIC", "Terminal:", 0, st, 0);
                inner.terminal_combo = create_dlg_child(hwnd, "COMBOBOX", "", 0, cmb, 0);
                for opt in ["Auto", "Windows Terminal", "PowerShell", "Command Prompt"] {
                    let ow = to_wide_null(opt);
                    let _ = SendMessageW(
                        inner.terminal_combo,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(ow.as_ptr() as isize)),
                    );
                }

                // Indexing controls
                let empty_w = to_wide_null("");
                let lv_style = WINDOW_STYLE(
                    WS_CHILD.0
                        | WS_VISIBLE.0
                        | WS_BORDER.0
                        | WS_TABSTOP.0
                        | LVS_REPORT
                        | LVS_SINGLESEL
                        | LVS_SHOWSELALWAYS,
                );
                inner.volume_list = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    WC_LISTVIEWW,
                    PCWSTR(empty_w.as_ptr()),
                    lv_style,
                    0,
                    0,
                    10,
                    10,
                    Some(hwnd),
                    Some(HMENU(K_VOLUME_LIST_ID as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();
                let _ = SendMessageW(
                    inner.volume_list,
                    LVM_SETEXTENDEDLISTVIEWSTYLE,
                    Some(WPARAM((LVS_EX_FULLROWSELECT | LVS_EX_CHECKBOXES) as usize)),
                    Some(LPARAM((LVS_EX_FULLROWSELECT | LVS_EX_CHECKBOXES) as isize)),
                );
                for (i, (t, w)) in [("Volume", 340), ("Status", 124)].into_iter().enumerate() {
                    let mut tw = to_wide_null(t);
                    let mut col = LVCOLUMNW {
                        mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                        fmt: LVCFMT_LEFT,
                        cx: w,
                        pszText: windows_core::PWSTR(tw.as_mut_ptr()),
                        ..Default::default()
                    };
                    let _ = SendMessageW(
                        inner.volume_list,
                        LVM_INSERTCOLUMNW,
                        Some(WPARAM(i)),
                        Some(LPARAM((&raw mut col) as isize)),
                    );
                }

                inner.status_detail = create_dlg_child(hwnd, "STATIC", "", 0, st, 0);
                inner.pause_all_check =
                    create_dlg_child(hwnd, "BUTTON", "Pause all indexing", 0, chk, K_PAUSE_ALL_ID);

                inner.rule_list = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    WC_LISTVIEWW,
                    PCWSTR(empty_w.as_ptr()),
                    lv_style,
                    0,
                    0,
                    10,
                    10,
                    Some(hwnd),
                    Some(HMENU(K_RULE_LIST_ID as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();
                let _ = SendMessageW(
                    inner.rule_list,
                    LVM_SETEXTENDEDLISTVIEWSTYLE,
                    Some(WPARAM(LVS_EX_FULLROWSELECT as usize)),
                    Some(LPARAM(LVS_EX_FULLROWSELECT as isize)),
                );
                for (i, (t, w)) in [("Rule", 70), ("Path", 394)].into_iter().enumerate() {
                    let mut tw = to_wide_null(t);
                    let mut col = LVCOLUMNW {
                        mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                        fmt: LVCFMT_LEFT,
                        cx: w,
                        pszText: windows_core::PWSTR(tw.as_mut_ptr()),
                        ..Default::default()
                    };
                    let _ = SendMessageW(
                        inner.rule_list,
                        LVM_INSERTCOLUMNW,
                        Some(WPARAM(i)),
                        Some(LPARAM((&raw mut col) as isize)),
                    );
                }

                inner.add_rule_btn =
                    create_dlg_child(hwnd, "BUTTON", "Add Rule", 0, btn, K_ADD_RULE_ID);
                inner.remove_rule_btn =
                    create_dlg_child(hwnd, "BUTTON", "Remove", 0, btn, K_REMOVE_RULE_ID);
                inner.move_up_btn = create_dlg_child(hwnd, "BUTTON", "Up", 0, btn, K_MOVE_UP_ID);
                inner.move_down_btn =
                    create_dlg_child(hwnd, "BUTTON", "Down", 0, btn, K_MOVE_DOWN_ID);
                inner.pause_resume_btn =
                    create_dlg_child(hwnd, "BUTTON", "Pause/Resume", 0, btn, K_PAUSE_RESUME_ID);
                inner.add_to_indexing_btn = create_dlg_child(
                    hwnd,
                    "BUTTON",
                    "Add to Indexing",
                    0,
                    btn,
                    K_ADD_TO_INDEXING_ID,
                );
                inner.exclude_rule_check =
                    create_dlg_child(hwnd, "BUTTON", "Exclude rule", 0, chk, K_EXCLUDE_RULE_ID);
                inner.vacuum_interval_label =
                    create_dlg_child(hwnd, "STATIC", "Vacuum interval (hrs):", 0, st, 0);
                inner.vacuum_interval_edit = create_dlg_child(
                    hwnd,
                    "EDIT",
                    "24",
                    WS_EX_CLIENTEDGE.0,
                    ed | ES_NUMBER as u32,
                    0,
                );
                inner.vacuum_growth_label =
                    create_dlg_child(hwnd, "STATIC", "Vacuum on growth (%):", 0, st, 0);
                inner.vacuum_growth_edit = create_dlg_child(
                    hwnd,
                    "EDIT",
                    "10",
                    WS_EX_CLIENTEDGE.0,
                    ed | ES_NUMBER as u32,
                    0,
                );

                // Storage controls
                inner.category_list = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    WC_LISTVIEWW,
                    PCWSTR(empty_w.as_ptr()),
                    lv_style,
                    0,
                    0,
                    10,
                    10,
                    Some(hwnd),
                    Some(HMENU(K_CATEGORY_LIST_ID as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();
                let _ = SendMessageW(
                    inner.category_list,
                    LVM_SETEXTENDEDLISTVIEWSTYLE,
                    Some(WPARAM(LVS_EX_FULLROWSELECT as usize)),
                    Some(LPARAM(LVS_EX_FULLROWSELECT as isize)),
                );
                for (i, (t, w)) in [("Category", 145), ("Extensions", 321)]
                    .into_iter()
                    .enumerate()
                {
                    let mut tw = to_wide_null(t);
                    let mut col = LVCOLUMNW {
                        mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                        fmt: LVCFMT_LEFT,
                        cx: w,
                        pszText: windows_core::PWSTR(tw.as_mut_ptr()),
                        ..Default::default()
                    };
                    let _ = SendMessageW(
                        inner.category_list,
                        LVM_INSERTCOLUMNW,
                        Some(WPARAM(i)),
                        Some(LPARAM((&raw mut col) as isize)),
                    );
                }
                inner.add_category_btn =
                    create_dlg_child(hwnd, "BUTTON", "Add", 0, btn, K_ADD_CATEGORY_ID);
                inner.remove_category_btn =
                    create_dlg_child(hwnd, "BUTTON", "Remove", 0, btn, K_REMOVE_CATEGORY_ID);

                // Shortcuts controls
                inner.shortcut_list = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    WC_LISTVIEWW,
                    PCWSTR(empty_w.as_ptr()),
                    lv_style,
                    0,
                    0,
                    10,
                    10,
                    Some(hwnd),
                    Some(HMENU(K_SHORTCUT_LIST_ID as *mut c_void)),
                    None,
                    None,
                )
                .unwrap_or_default();
                let _ = SendMessageW(
                    inner.shortcut_list,
                    LVM_SETEXTENDEDLISTVIEWSTYLE,
                    Some(WPARAM(LVS_EX_FULLROWSELECT as usize)),
                    Some(LPARAM(LVS_EX_FULLROWSELECT as isize)),
                );
                for (i, (t, w)) in [("Command", 248), ("Shortcut", 216)]
                    .into_iter()
                    .enumerate()
                {
                    let mut tw = to_wide_null(t);
                    let mut col = LVCOLUMNW {
                        mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                        fmt: LVCFMT_LEFT,
                        cx: w,
                        pszText: windows_core::PWSTR(tw.as_mut_ptr()),
                        ..Default::default()
                    };
                    let _ = SendMessageW(
                        inner.shortcut_list,
                        LVM_INSERTCOLUMNW,
                        Some(WPARAM(i)),
                        Some(LPARAM((&raw mut col) as isize)),
                    );
                }
                inner.reset_shortcuts_btn = create_dlg_child(
                    hwnd,
                    "BUTTON",
                    "Reset Shortcuts",
                    0,
                    btn,
                    K_RESET_SHORTCUTS_ID,
                );

                inner.dark_strips = [
                    inner.volume_list,
                    inner.rule_list,
                    inner.category_list,
                    inner.shortcut_list,
                ]
                .into_iter()
                .filter_map(DarkStrip::for_list_header)
                .chain(DarkStrip::for_tabs(inner.tab_control))
                .collect();
                inner.update_theme_resources();
                inner.layout_controls();
                inner.populate_all_pages();
                inner.switch_page(0);
                LRESULT(0)
            }
            x if x == K_WM_VOLUME_STATUS_READY => {
                if let Some(records) = inner
                    .volume_status_delivery
                    .take_ready(inner.volume_status_gen)
                {
                    inner.apply_volume_statuses(records);
                }
                LRESULT(0)
            }
            x if x == K_WM_FINISH_CATEGORY_EDIT => {
                inner.finish_category_edit();
                LRESULT(0)
            }
            x if x == K_WM_FINISH_SHORTCUT_EDIT => {
                inner.finish_shortcut_edit();
                LRESULT(0)
            }
            WM_NOTIFY => {
                if lparam.0 != 0 {
                    let hdr = &*(lparam.0 as *const NMHDR);
                    if hdr.idFrom == K_TAB_CONTROL_ID && hdr.code == TCN_SELCHANGE {
                        let page = SendMessageW(
                            inner.tab_control,
                            TCM_GETCURSEL,
                            Some(WPARAM(0)),
                            Some(LPARAM(0)),
                        )
                        .0 as usize;
                        inner.switch_page(page);
                        return LRESULT(0);
                    }
                    if hdr.idFrom == K_VOLUME_LIST_ID && hdr.code == K_LVN_ITEMCHANGED {
                        let nmlv = &*(lparam.0 as *const NMLISTVIEW);
                        if nmlv.iItem >= 0 && !inner.updating_volume_list {
                            let row = nmlv.iItem as usize;
                            let state_changed = (nmlv.uChanged & LVIF_STATE).0 != 0
                                && ((nmlv.uNewState ^ nmlv.uOldState) & 0xF000) != 0;
                            if state_changed && row < inner.volumes.len() {
                                let checked = ((nmlv.uNewState >> 12) & 0xF) == 2;
                                let vol_path = inner.volumes[row].path.clone();
                                inner.volumes[row].indexed = checked;
                                if let Some(vs) = inner
                                    .settings_draft
                                    .indexing
                                    .iter_mut()
                                    .find(|s| windows_path_equal(&s.key, &vol_path))
                                {
                                    vs.enabled = checked;
                                } else if checked {
                                    inner.volumes[row].in_selection = true;
                                    inner.settings_draft.indexing.push(VolumeSetting {
                                        key: vol_path,
                                        enabled: true,
                                        rules: Vec::new(),
                                    });
                                }
                                inner.update_volume_status_row(row);
                            }
                            inner.update_status_explanation(row);
                            inner.update_rule_list();
                        }
                        return LRESULT(0);
                    }
                    if hdr.idFrom == K_CATEGORY_LIST_ID && hdr.code == K_NM_DBLCLK {
                        let nma = &*(lparam.0 as *const NMITEMACTIVATE);
                        let row = if nma.iItem >= 0 {
                            Some(nma.iItem as usize)
                        } else {
                            lv_selected_index(inner.category_list)
                        };
                        if let Some(row) = row {
                            let col = if nma.iSubItem == 0 { 0 } else { 1 };
                            inner.begin_category_edit(row, col);
                        }
                        return LRESULT(0);
                    }
                    if hdr.idFrom == K_SHORTCUT_LIST_ID && hdr.code == K_NM_DBLCLK {
                        let nma = &*(lparam.0 as *const NMITEMACTIVATE);
                        let row = if nma.iItem >= 0 {
                            Some(nma.iItem as usize)
                        } else {
                            lv_selected_index(inner.shortcut_list)
                        };
                        if let Some(row) = row {
                            inner.begin_shortcut_edit(row);
                        }
                        return LRESULT(0);
                    }
                    if hdr.idFrom == K_CATEGORY_LIST_ID && hdr.code == K_LVN_KEYDOWN {
                        let nmk = &*(lparam.0 as *const NMLVKEYDOWN);
                        if (nmk.wVKey == VK_RETURN.0 || nmk.wVKey == VK_F2.0)
                            && let Some(row) = lv_selected_index(inner.category_list)
                        {
                            let col = if nmk.wVKey == VK_F2.0 { 0 } else { 1 };
                            inner.begin_category_edit(row, col);
                            return LRESULT(0);
                        }
                    }
                    if hdr.idFrom == K_SHORTCUT_LIST_ID && hdr.code == K_LVN_KEYDOWN {
                        let nmk = &*(lparam.0 as *const NMLVKEYDOWN);
                        if (nmk.wVKey == VK_RETURN.0 || nmk.wVKey == VK_F2.0)
                            && let Some(row) = lv_selected_index(inner.shortcut_list)
                        {
                            inner.begin_shortcut_edit(row);
                            return LRESULT(0);
                        }
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                if id == IDOK.0 as usize {
                    inner.commit_and_close();
                    return LRESULT(0);
                }
                if id == IDCANCEL.0 as usize {
                    inner.discard_drafts_and_hide();
                    return LRESULT(0);
                }
                match id {
                    K_RESET_ALL_ID => {
                        inner.settings_draft = default_settings();
                        inner.shortcut_draft.reset_defaults(&inner.registry);
                        inner.populate_all_pages();
                    }
                    K_STARTUP_BROWSE_ID => inner.browse_startup_folder(),
                    K_PAUSE_ALL_ID => {
                        let paused = SendMessageW(
                            inner.pause_all_check,
                            BM_GETCHECK,
                            Some(WPARAM(0)),
                            Some(LPARAM(0)),
                        )
                        .0 as usize
                            == BST_CHECKED_VAL;
                        if let Some(b) = inner.engine_bridge.as_ref() {
                            b.set_indexing_paused(0, paused);
                        }
                        inner.refresh_volume_statuses();
                    }
                    K_PAUSE_RESUME_ID => {
                        if let Some(sel) = lv_selected_index(inner.volume_list)
                            && let Some(vol) = inner.volumes.get(sel)
                        {
                            let letter = vol
                                .path
                                .as_bytes()
                                .first()
                                .copied()
                                .unwrap_or(0)
                                .to_ascii_uppercase();
                            let is_paused = inner
                                .volume_status_flags
                                .get(&letter)
                                .is_some_and(|f| (f & 0x10) != 0);
                            if let Some(b) = inner.engine_bridge.as_ref() {
                                b.set_indexing_paused(letter, !is_paused);
                            }
                            inner.refresh_volume_statuses();
                        }
                    }
                    K_ADD_TO_INDEXING_ID => {
                        if let Some(sel) = lv_selected_index(inner.volume_list)
                            && let Some(vol) = inner.volumes.get_mut(sel)
                            && !vol.in_selection
                        {
                            vol.in_selection = true;
                            vol.indexed = true;
                            inner.settings_draft.indexing.push(VolumeSetting {
                                key: vol.path.clone(),
                                enabled: true,
                                rules: Vec::new(),
                            });
                            inner.update_volume_list();
                        }
                    }
                    K_ADD_RULE_ID => {
                        inner.add_volume_rule();
                    }
                    K_REMOVE_RULE_ID => {
                        if let (Some(vsel), Some(rsel)) = (
                            lv_selected_index(inner.volume_list),
                            lv_selected_index(inner.rule_list),
                        ) && let Some(vol) = inner.volumes.get(vsel)
                            && let Some(vs) = inner
                                .settings_draft
                                .indexing
                                .iter_mut()
                                .find(|s| windows_path_equal(&s.key, &vol.path))
                            && rsel < vs.rules.len()
                        {
                            vs.rules.remove(rsel);
                            inner.update_rule_list();
                        }
                    }
                    K_MOVE_UP_ID => {
                        if let (Some(vsel), Some(rsel)) = (
                            lv_selected_index(inner.volume_list),
                            lv_selected_index(inner.rule_list),
                        ) && rsel > 0
                            && let Some(vol) = inner.volumes.get(vsel)
                            && let Some(vs) = inner
                                .settings_draft
                                .indexing
                                .iter_mut()
                                .find(|s| windows_path_equal(&s.key, &vol.path))
                            && rsel < vs.rules.len()
                        {
                            vs.rules.swap(rsel - 1, rsel);
                            inner.update_rule_list();
                        }
                    }
                    K_MOVE_DOWN_ID => {
                        if let (Some(vsel), Some(rsel)) = (
                            lv_selected_index(inner.volume_list),
                            lv_selected_index(inner.rule_list),
                        ) && let Some(vol) = inner.volumes.get(vsel)
                            && let Some(vs) = inner
                                .settings_draft
                                .indexing
                                .iter_mut()
                                .find(|s| windows_path_equal(&s.key, &vol.path))
                            && rsel + 1 < vs.rules.len()
                        {
                            vs.rules.swap(rsel, rsel + 1);
                            inner.update_rule_list();
                        }
                    }
                    K_ADD_CATEGORY_ID => {
                        inner.ensure_storage_categories();
                        inner
                            .settings_draft
                            .storage_categories
                            .push(("Custom".to_owned(), ".ext".to_owned()));
                        inner.populate_storage_page();
                    }
                    K_REMOVE_CATEGORY_ID => {
                        inner.ensure_storage_categories();
                        if let Some(row) = lv_selected_index(inner.category_list)
                            && row < inner.settings_draft.storage_categories.len()
                        {
                            inner.settings_draft.storage_categories.remove(row);
                            inner.populate_storage_page();
                        }
                    }
                    K_RESET_SHORTCUTS_ID => {
                        inner.shortcut_draft.reset_defaults(&inner.registry);
                        inner.populate_shortcuts_page();
                    }
                    _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
                }
                if inner.category_pending.lock().is_some() {
                    inner.finish_category_edit();
                }
                if inner.shortcut_pending.lock().is_some() {
                    inner.finish_shortcut_edit();
                }
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_ESCAPE.0 {
                    inner.hide_internal();
                    return LRESULT(0);
                }
                if vk == VK_F2.0 {
                    if inner.current_page == 4
                        && let Some(row) = lv_selected_index(inner.category_list)
                    {
                        inner.begin_category_edit(row, 1);
                        return LRESULT(0);
                    }
                    if inner.current_page == 5
                        && let Some(row) = lv_selected_index(inner.shortcut_list)
                    {
                        inner.begin_shortcut_edit(row);
                        return LRESULT(0);
                    }
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_DPICHANGED => {
                ff_ui_win32::util::apply_suggested_dpi_bounds(hwnd, lparam);
                inner.layout_controls();
                LRESULT(0)
            }
            WM_THEMECHANGED | WM_SETTINGCHANGE => {
                inner.update_theme_resources();
                LRESULT(0)
            }
            WM_ERASEBKGND if inner.theme_brush.is_some() => {
                let brush = inner.theme_brush.as_ref().map(OwnedHbrush::as_raw);
                erase_dialog_background(hwnd, wparam, brush.unwrap_or_default())
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let hdc = HDC(wparam.0 as *mut c_void);
                let hc = system_high_contrast();
                let theme = get_ui_theme(inner.dark_theme);
                SetTextColor(
                    hdc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
                    } else {
                        to_colorref(theme.text)
                    },
                );
                SetBkColor(
                    hdc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
                    } else {
                        to_colorref(theme.background)
                    },
                );
                inner
                    .theme_brush
                    .as_ref()
                    .map_or(LRESULT(0), |b| LRESULT(b.as_raw().0 as isize))
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                let hdc = HDC(wparam.0 as *mut c_void);
                let hc = system_high_contrast();
                let theme = get_ui_theme(inner.dark_theme);
                SetTextColor(
                    hdc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT))
                    } else {
                        to_colorref(theme.text)
                    },
                );
                SetBkColor(
                    hdc,
                    if hc {
                        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::COLOR_WINDOW))
                    } else {
                        to_colorref(theme.surface_elevated)
                    },
                );
                inner
                    .edit_brush
                    .as_ref()
                    .map_or(LRESULT(0), |b| LRESULT(b.as_raw().0 as isize))
            }
            WM_CLOSE => {
                inner.discard_drafts_and_hide();
                LRESULT(0)
            }
            WM_DESTROY => {
                inner.visible = false;
                inner.volume_status_delivery.close();
                drain_owned_messages_on_destroy(hwnd, K_WM_VOLUME_STATUS_READY, |_| {});
                inner.dark_strips.clear();
                inner.category_subclass = None;
                inner.shortcut_subclass = None;
                inner.dialog = HWND::default();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

impl SettingsDialogHost for SettingsDialog {
    fn show(&mut self) {
        if self.is_visible() {
            // Loading everything again would throw away edits that are not saved yet.
            // SAFETY: Focusing the live Settings dialog.
            unsafe {
                let _ = SetForegroundWindow(self.inner.dialog);
            }
            return;
        }
        let loaded = load_settings(false);
        self.inner.settings_base = loaded.clone();
        self.inner.settings_draft = loaded;
        load_shortcuts_from_disk(&self.inner.registry, &mut self.inner.shortcut_draft);
        self.inner.shortcut_base_json = self.inner.shortcut_draft.save_json_str();
        self.inner.ensure_dialog();
        self.inner.populate_all_pages();
        self.inner.switch_page(0);
        if !self.inner.tab_control.0.is_null() {
            // SAFETY: Resetting selected tab to page 0 (`General`).
            unsafe {
                let _ = SendMessageW(
                    self.inner.tab_control,
                    TCM_SETCURSEL,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                );
            }
        }
        self.inner.visible = true;
        if !self.inner.dialog.0.is_null() {
            // SAFETY: Showing and focusing the Settings dialog.
            unsafe {
                let _ = ShowWindow(self.inner.dialog, SW_SHOW);
                let _ = SetForegroundWindow(self.inner.dialog);
            }
        }
    }

    fn hide(&mut self) {
        self.inner.hide_internal();
    }

    fn is_visible(&self) -> bool {
        self.inner.visible
            && !self.inner.dialog.0.is_null()
            // SAFETY: Querying Win32 visibility of owned Settings dialog HWND.
            && unsafe { IsWindowVisible(self.inner.dialog).as_bool() }
    }

    fn set_engine_bridge(&mut self, bridge: Option<Arc<dyn EngineControlBridge>>) {
        self.inner.engine_bridge = bridge;
        if self.inner.visible {
            self.inner.refresh_volume_statuses();
        }
    }

    fn set_engine_active(&mut self, active: bool) {
        self.inner.engine_active = active;
        if self.inner.visible {
            self.inner.update_volume_list();
        }
    }

    fn set_dark_theme(&mut self, dark: bool) {
        self.inner.dark_theme = dark;
        self.inner.update_theme_resources();
    }

    fn on_dpi_changed(&mut self) {
        self.inner.layout_controls();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_protocol::settings::{K_MAX_SETTINGS_BYTES, save_settings_to_path};
    use tempfile::TempDir;

    #[test]
    fn e1_cancelled_draft_after_page_edit_and_add_volume_writes_nothing_and_skips_reload() {
        let dir = TempDir::new().unwrap();
        let s_path = dir.path().join("settings.json");
        let sc_path = dir.path().join("shortcuts.json");
        let s_str = s_path.to_string_lossy().into_owned();
        let sc_str = sc_path.to_string_lossy().into_owned();

        let initial = default_settings();
        assert!(save_settings_to_path(&initial, &s_str));
        let before_bytes = std::fs::read(&s_path).unwrap();

        let mut session = SettingsDraftSession::load_from_paths(Some(&s_str), Some(&sc_str));
        // Edit General/Navigation pages and stage adding a new volume:
        session.settings_draft.theme = ThemePreference::Dark;
        session.settings_draft.folders_first = false;
        assert!(session.stage_add_volume(r"Z:\"));

        // Cancel -> nothing written to disk, draft reset, zero reload/notify calls!
        session.cancel();
        assert_eq!(std::fs::read(&s_path).unwrap(), before_bytes);
        assert_eq!(session.settings_draft, initial);
        assert!(
            !session
                .settings_draft
                .indexing
                .iter()
                .any(|v| v.key == r"Z:\")
        );
    }

    #[test]
    fn saving_a_shortcut_keeps_what_other_windows_and_versions_wrote() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("shortcuts.json");
        let path_str = path.to_string_lossy().into_owned();
        let open = || SettingsDraftSession::load_from_paths(None, Some(&path_str));
        let chord = |key: u8| {
            KeyChord::new(
                u16::from(key),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT,
            )
        };
        let save = |session: &mut SettingsDraftSession| {
            session
                .commit_to_paths(None, Some(&path_str), false, &mut || {}, &mut || {})
                .shortcuts_status
        };
        let text = || std::fs::read_to_string(&path).unwrap();

        std::fs::write(
            &path,
            r#"{"version":1,"bindings":[{"commandId":"future.command","unbound":true}]}"#,
        )
        .unwrap();
        let (mut first, mut second, mut third) = (open(), open(), open());
        let _ = first
            .shortcut_draft
            .rebind("file.new-folder", chord(b'J'), true);
        let _ = second
            .shortcut_draft
            .rebind("file.delete", chord(b'K'), true);
        assert_eq!(save(&mut first), DestinationSaveStatus::Saved);
        assert_eq!(save(&mut second), DestinationSaveStatus::Saved);
        for kept in ["future.command", "file.new-folder", "file.delete"] {
            assert!(text().contains(kept), "{kept}: {}", text());
        }

        // The same key for another command: the file stays valid and the last choice counts,
        // without taking the shortcuts that have nothing to do with it.
        let _ = third
            .shortcut_draft
            .rebind("file.rename", chord(b'J'), true);
        assert_eq!(save(&mut third), DestinationSaveStatus::Saved);
        let mut loaded = ShortcutMap::new();
        assert!(loaded.load_json_str(&text(), third.registry(), |_| {}));
        let key_of = |id: &str| loaded.find_by_command(id).map(|binding| binding.chord);
        assert_eq!(key_of("file.rename"), Some(chord(b'J')));
        assert_eq!(key_of("file.delete"), Some(chord(b'K')));
        assert_ne!(key_of("file.new-folder"), Some(chord(b'J')));
        assert!(text().contains("future.command"));

        // One window gives F2 to another command and a free key to a third one. That key is
        // what the other window wants, and nothing else changes for it.
        std::fs::remove_file(&path).unwrap();
        let (mut first, mut second) = (open(), open());
        let f2 = KeyChord::new(0x71, KeyModifiers::empty());
        let _ = first.shortcut_draft.rebind("file.delete", f2, true);
        let _ = first
            .shortcut_draft
            .rebind("file.new-folder", chord(b'J'), true);
        let _ = second.shortcut_draft.rebind("file.copy", chord(b'J'), true);
        assert_eq!(save(&mut first), DestinationSaveStatus::Saved);
        assert_eq!(save(&mut second), DestinationSaveStatus::Saved);
        let mut loaded = ShortcutMap::new();
        assert!(loaded.load_json_str(&text(), second.registry(), |_| {}));
        let key_of = |id: &str| loaded.find_by_command(id).map(|binding| binding.chord);
        assert_eq!(key_of("file.copy"), Some(chord(b'J')));
        assert_eq!(key_of("file.delete"), Some(f2));
        assert_eq!(
            (key_of("file.rename"), key_of("file.new-folder")),
            (None, None)
        );

        // A command that one window took the key of keeps the new key from the other window,
        // unless that is wanted as well.
        for (wanted, renames_with) in [(false, Some(chord(b'R'))), (true, None)] {
            std::fs::remove_file(&path).unwrap();
            let (mut first, mut second) = (open(), open());
            let _ = first
                .shortcut_draft
                .rebind("file.rename", chord(b'R'), true);
            let _ = second.shortcut_draft.rebind("file.delete", f2, true);
            if wanted {
                let _ = second.shortcut_draft.rebind("file.copy", chord(b'R'), true);
            }
            assert_eq!(save(&mut first), DestinationSaveStatus::Saved);
            assert_eq!(save(&mut second), DestinationSaveStatus::Saved);
            let mut loaded = ShortcutMap::new();
            assert!(loaded.load_json_str(&text(), second.registry(), |_| {}));
            let key_of = |id: &str| loaded.find_by_command(id).map(|binding| binding.chord);
            assert_eq!(key_of("file.delete"), Some(f2));
            assert_eq!(key_of("file.rename"), renames_with);
        }

        // A file that cannot be understood is kept as a copy.
        for damaged in [
            b"\xff\xfe{\0".as_slice(),
            br#"{"version":1,"bindings":[{"commandId":"x","unbound":true},{"commandId":"x","unbound":true}]}"#,
        ] {
            std::fs::write(&path, damaged).unwrap();
            let mut session = open();
            let _ = session
                .shortcut_draft
                .rebind("file.delete", chord(b'M'), true);
            assert_eq!(save(&mut session), DestinationSaveStatus::Saved);
            assert!(ShortcutMap::new().load_json_str(&text(), session.registry(), |_| {}));
            let copy = std::fs::read(dir.path().join("shortcuts.json.bak")).unwrap();
            assert_eq!(copy, damaged);
        }
        std::fs::write(&path, "{ half").unwrap();
        let mut fourth = open();
        let _ = fourth
            .shortcut_draft
            .rebind("file.delete", chord(b'L'), true);
        assert_eq!(save(&mut fourth), DestinationSaveStatus::Saved);
        assert!(text().contains("file.delete"));
        let copy = std::fs::read_to_string(dir.path().join("shortcuts.json.bak")).unwrap();
        assert_eq!(copy, "{ half");
    }

    #[test]
    fn e1_partial_failure_reports_outcomes_preserves_retryable_draft_and_avoids_false_notifications()
     {
        let dir = TempDir::new().unwrap();
        let s_path = dir.path().join("settings.json");
        let blocked_sc = dir.path().join("shortcuts_dir_as_file");
        std::fs::create_dir(&blocked_sc).unwrap();
        let good_sc = dir.path().join("shortcuts.json");
        let s_str = s_path.to_string_lossy().into_owned();
        let blocked_sc_str = blocked_sc.to_string_lossy().into_owned();
        let good_sc_str = good_sc.to_string_lossy().into_owned();

        let initial = default_settings();
        assert!(save_settings_to_path(&initial, &s_str));

        let mut session = SettingsDraftSession::load_from_paths(Some(&s_str), Some(&good_sc_str));
        // Edit both settings (non-indexing) and shortcuts:
        session.settings_draft.preferred_terminal = "Command Prompt".to_owned();
        let chord = KeyChord {
            virtual_key: u16::from(b'K'),
            modifiers: KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        };
        let _ = session
            .shortcut_draft
            .rebind("file.new-folder", chord, true);

        // Attempt 1: Settings succeeds, Shortcuts fails to write (partial failure).
        let mut reloads = 0usize;
        let mut notifies = 0usize;
        let report1 = session.commit_to_paths(
            Some(&s_str),
            Some(&blocked_sc_str),
            false,
            &mut || reloads += 1,
            &mut || notifies += 1,
        );
        assert_eq!(report1.settings_status, DestinationSaveStatus::Saved);
        assert_eq!(report1.shortcuts_status, DestinationSaveStatus::WriteFailed);
        assert!(!report1.should_close, "dialog must stay open for retry");
        assert_eq!(reloads, 0, "indexing did not change -> 0 indexing reloads");
        assert_eq!(notifies, 1, "settings actually persisted -> notify once");
        assert!(report1.status_message.contains("Settings: saved"));
        assert!(
            report1
                .status_message
                .contains("Shortcuts: failed to write")
        );

        // Retry with fixed shortcuts path: settings is now Unchanged, shortcuts saves & dialog closes!
        let report2 = session.commit_to_paths(
            Some(&s_str),
            Some(&good_sc_str),
            false,
            &mut || reloads += 1,
            &mut || notifies += 1,
        );
        assert_eq!(report2.settings_status, DestinationSaveStatus::Unchanged);
        assert_eq!(report2.shortcuts_status, DestinationSaveStatus::Saved);
        assert!(report2.should_close);
        assert_eq!(reloads, 0);
        assert_eq!(notifies, 2);
        assert!(good_sc.exists());

        // Attempt 3: Settings serialization fails (> 1 MiB) AND shortcuts serialization fails -> 0 notifies, stays open!
        session.settings_draft.startup_location = "A".repeat(K_MAX_SETTINGS_BYTES + 16);
        let report3 = session.commit_to_paths(
            Some(&s_str),
            Some(&good_sc_str),
            true,
            &mut || reloads += 1,
            &mut || notifies += 1,
        );
        assert_eq!(
            report3.settings_status,
            DestinationSaveStatus::SerializationFailed
        );
        assert_eq!(
            report3.shortcuts_status,
            DestinationSaveStatus::SerializationFailed
        );
        assert!(!report3.should_close);
        assert!(!report3.notified_consumers);
        assert_eq!(notifies, 2, "must NOT fire false success notification");

        // Attempt 4: Fix startup_location and add a volume -> indexing reloads exactly ONCE!
        session.settings_draft.startup_location = r"C:\".to_owned();
        assert!(session.stage_add_volume(r"Y:\"));
        let report4 = session.commit_to_paths(
            Some(&s_str),
            Some(&good_sc_str),
            false,
            &mut || reloads += 1,
            &mut || notifies += 1,
        );
        assert_eq!(report4.settings_status, DestinationSaveStatus::Saved);
        assert_eq!(report4.shortcuts_status, DestinationSaveStatus::Unchanged);
        assert!(report4.should_close);
        assert!(report4.indexing_reloaded);
        assert_eq!(reloads, 1);

        // Verify persisted disk data survives reload!
        let persisted = load_settings_from_path(&s_str, false, None);
        assert_eq!(persisted.preferred_terminal, "Command Prompt");
        assert!(persisted.indexing.iter().any(|v| v.key == r"Y:\"));
    }

    fn two_drives() -> SettingsDialog {
        let mut dialog = SettingsDialog::new(BridgeHwnd(0));
        dialog.inner.settings_draft = default_settings();
        dialog.inner.settings_draft.indexing.clear();
        dialog.inner.volumes = [r"C:\", r"D:\"]
            .map(|root| VolumeToggle {
                path: root.to_owned(),
                display_name: root.to_owned(),
                indexed: false,
                in_selection: false,
            })
            .into();
        dialog
    }

    #[test]
    fn a_rule_is_added_to_the_drive_that_holds_its_folder() {
        let mut dialog = two_drives();
        let inner = &mut dialog.inner;
        inner.ensure_dialog();
        inner.volumes = two_drives().inner.volumes.clone();
        inner.settings_draft.indexing.clear();
        inner.update_volume_list();
        lv_select_row(inner.volume_list, 0);

        assert!(inner.add_rule_for_folder(r"d:\Build".to_owned(), false));
        assert_eq!(inner.settings_draft.indexing.len(), 1);
        let volume = &inner.settings_draft.indexing[0];
        assert_eq!(volume.key, r"D:\");
        assert_eq!(volume.rules[0].path, r"d:\Build");
        // The rule is visible: its drive became the selected one.
        assert_eq!(lv_selected_index(inner.volume_list), Some(1));

        assert!(!inner.add_rule_for_folder(r"\\server\share\x".to_owned(), false));
        assert_eq!(inner.settings_draft.indexing.len(), 1);
    }

    #[test]
    fn a_status_update_keeps_the_selected_drive() {
        let mut dialog = two_drives();
        let inner = &mut dialog.inner;
        inner.ensure_dialog();
        inner.volumes = two_drives().inner.volumes.clone();
        inner.update_volume_list();
        lv_select_row(inner.volume_list, 1);
        inner.apply_volume_statuses(Vec::new());
        assert_eq!(lv_selected_index(inner.volume_list), Some(1));
    }

    #[test]
    fn moving_to_a_monitor_with_another_scale_resizes_the_dialog() {
        let mut dialog = SettingsDialog::new(BridgeHwnd(0));
        dialog.inner.ensure_dialog();
        let hwnd = dialog.inner.dialog;
        let suggested = RECT {
            left: 40,
            top: 30,
            right: 940,
            bottom: 730,
        };
        let mut actual = RECT::default();
        // SAFETY: Synchronous message to the dialog of this thread; both rectangles outlive it.
        unsafe {
            SendMessageW(
                hwnd,
                WM_DPICHANGED,
                Some(WPARAM(144 | (144 << 16))),
                Some(LPARAM((&raw const suggested) as isize)),
            );
            GetWindowRect(hwnd, &raw mut actual).unwrap();
        }
        assert_eq!(actual, suggested);
    }
}
