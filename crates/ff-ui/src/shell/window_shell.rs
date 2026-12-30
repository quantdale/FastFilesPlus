//! Top-level Windows 11 Fluent 2 Mica Alt shell (`WindowShell.*`).
//!
//! Coordinates the custom non-client frame (`native_chrome`), `D2DRenderer` +
//! DirectComposition (`CreateTargetForHwnd(hwnd, false)`), live COM UIA bridge
//! (`uia_bridge`), `OwnedMessageDrain` on `WM_DESTROY`, `EngineClient`, caches,
//! tabs + dual-pane split view (`Ctrl+Shift+2`), live character-1 search,
//! `HomeView` / `ThisPcView` / `GalleryView`, `ExplorerInspectorPane`, and
//! `ff_ui::features` tools (`DiskMapView`, `StorageAnalysisView`, `FileOperations`,
//! `PreviewHost`, `CommandPaletteHost`, `SettingsDialogHost`, `QuickLookWindow`,
//! `ShellContextMenu`, `OleDragDrop`, `BatchRenameDialog`, `ConflictDialog`,
//! `ArchiveWorker`, `ParallelStorageScanner`, `QuickActions`).

use crate::app_messages::{
    K_WM_APP_ARCHIVE_DONE, K_WM_APP_CHROME_EDIT_ACTION, K_WM_APP_ENGINE_DIRECTORY_ERROR,
    K_WM_APP_ENGINE_FOLDER_AGGREGATE, K_WM_APP_ENGINE_SEARCH_READY,
    K_WM_APP_ENGINE_SNAPSHOT_CHANGED, K_WM_APP_ENGINE_STATUS_CHANGED,
    K_WM_APP_FILE_OPERATION_AVAILABILITY, K_WM_APP_FILE_OPERATION_CONFLICT,
    K_WM_APP_FILE_OPERATION_EVENT, K_WM_APP_FOLDER_WORKER_READY, K_WM_APP_LOCAL_SEARCH_READY,
    K_WM_APP_PREVIEW_READY, K_WM_APP_QUERY_DROP_TARGET, K_WM_APP_RENAME_EDIT_ACTION,
    K_WM_APP_SESSION_CHANGED, K_WM_APP_SETTINGS_CHANGED, K_WM_APP_SHELL_ACTION,
    K_WM_APP_STORAGE_SCAN_EVENT, K_WM_APP_UIA_MUTATION, K_WM_APP_UPDATE_DROP_FEEDBACK,
    WM_APP_GALLERY_ITEMS_READY, WM_APP_ICON_READY, WM_APP_THUMBNAIL_READY,
};
use crate::features::command_palette::load_shortcuts_from_disk;
use crate::worker_lane::WorkerPool;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ff_protocol::settings::{
    BrowseViewMode, DensityPreference, Settings, SettingsPatch, ThemePreference,
    commit_settings_patch, load_settings, logs_directory, settings_commit_generation,
};
use ff_protocol::snapshot_format::{DirectoryEnumerationStatus, SnapshotDirectory};
use ff_protocol::ui_protocol::{
    DirectoryErrorReason, FolderAggregateStatus, IndexedSearchResponse, IndexedSearchStatus,
};
use ff_protocol::windows_path::windows_path_equal;
use ff_search::needle::AsciiFoldNeedle;
use ff_search::query::{FilterRegistry, append_required_clauses, parse_query};
use ff_ui_core::commands::{
    CommandRegistry, KeyChord, KeyModifiers, ShortcutMap, noop_handler, register_baseline_commands,
};
use ff_ui_core::explorer_types::{
    EngineConnectionState, ExplorerFileItem, ExplorerSearchState, ExplorerShellRects,
    ExplorerSortField, ExplorerStatusInfo, ExplorerTabInfo, ExplorerViewKind, FileDisplayMode,
    InspectorPaneMode,
};
use ff_ui_core::navigation::{
    NavigationLocation, NavigationWorkspace, location_of, parent_navigation_path,
    parse_navigation_path_with,
};
use ff_ui_core::seams::uia_identity::uia_hash_str;
use ff_ui_core::storage::{BoundedStorageTreeCache, StorageCategoryRuleset};
use ff_ui_core::ui_theme::{RectF, UiDensityProfile, get_ui_theme};
use ff_ui_core::uia::{UiaEventKind, UiaEventNotification, UiaOwnerState};
use ff_ui_win32::d2d_renderer::D2DRenderer;
use ff_ui_win32::drive_info::{DriveMetadata, query_all_drive_metadata};
use ff_ui_win32::extended_path::extended_length_path_wide;
use ff_ui_win32::native_chrome::{
    NcMaximizeButtonState, apply_immersive_dark_title_bar, apply_mica_alt_backdrop,
    enable_native_dark_popup_menus, handle_wm_nccalcsize, handle_wm_nchittest,
    handle_wm_nclbuttondown, handle_wm_nclbuttonup, handle_wm_ncmouseleave, handle_wm_ncmousemove,
    system_high_contrast,
};
use ff_ui_win32::owned_message_drain::drain_owned_messages_on_destroy;
use ff_ui_win32::ui_style::{sys_color_d2d, to_d2d_color, to_d2d_rect};
use ff_ui_win32::uia_bridge::{
    UiaActionBinding, UiaAdvisedEvents, UiaMutationChannel, UiaNodeDescriptor, UiaNodeKey,
    UiaNodeMutationKind, UiaProviderModel, UiaQueuedMutation, UiaRootProvider, UiaSurfaceNamespace,
    UiaTreeSnapshot, bind_uia_event_router, disconnect_uia_provider, handle_wm_getobject,
    is_wm_getobject_uia_root,
};
use ff_ui_win32::util::{dpi_scale_for_window, from_wide, to_wide_null};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, POINTL, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
use windows::Win32::Graphics::Direct2D::{ID2D1Brush, ID2D1DeviceContext};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, BeginPaint, COLOR_WINDOW, ClientToScreen, EndPaint, FillRect, GetStockObject,
    HBRUSH, HDC, InvalidateRect, MONITOR_DEFAULTTONULL, MonitorFromRect, PAINTSTRUCT,
    ScreenToClient,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    DROPEFFECT_COPY, DROPEFFECT_MOVE, IDropTarget, RegisterDragDrop, RevokeDragDrop,
};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, ExpandCollapseState_LeafNode,
    IRawElementProviderSimple,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, GetKeyboardLayout, GetKeyboardState, MAPVK_VK_TO_VSC, MapVirtualKeyExW,
    ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, ToUnicodeEx, TrackMouseEvent,
    VK_BACK, VK_CONTROL, VK_F6, VK_MENU, VK_RMENU, VK_SHIFT,
};
const K_WM_MOUSELEAVE: u32 = 0x02A3;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CREATESTRUCTW, CS_DBLCLKS, CW_USEDEFAULT, CreatePopupMenu, CreateWindowExW,
    DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE, DefWindowProcW, DestroyMenu, DestroyWindow,
    FindWindowExW, GWLP_USERDATA, GWLP_WNDPROC, GetClassNameW, GetClientRect, GetCursorPos,
    GetWindowLongPtrW, GetWindowPlacement, IDC_ARROW, IsWindow, IsZoomed, KillTimer, LoadCursorW,
    LoadIconW, MB_ICONINFORMATION, MB_OK, MF_SEPARATOR, MF_STRING, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SHOW_WINDOW_CMD, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE,
    SW_RESTORE, SW_SHOW, SW_SHOWMINIMIZED, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW,
    SetWindowPlacement, SetWindowPos, ShowWindow, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
    TrackPopupMenu, WINDOW_EX_STYLE, WINDOWPLACEMENT, WM_ACTIVATE, WM_CAPTURECHANGED, WM_CHAR,
    WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_CREATE, WM_CTLCOLOREDIT, WM_DESTROY, WM_DEVICECHANGE,
    WM_DPICHANGED, WM_ENDSESSION, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCCREATE,
    WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
    WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_SIZE, WM_SYSCOLORCHANGE,
    WM_SYSKEYDOWN, WM_THEMECHANGED, WM_TIMER, WNDCLASSEXW, WPF_RESTORETOMAXIMIZED, WS_CLIPCHILDREN,
    WS_OVERLAPPEDWINDOW,
};
use windows_core::{HRESULT, HSTRING, Interface, PCWSTR, w};

use crate::features::archive_operations::{
    ArchiveOperationResult, ArchiveWorker, is_supported_archive_path,
};
use crate::features::batch_rename_dialog::BatchRenameDialog;
use crate::features::conflict_dialog::{
    ConflictDialog, FileOperationConflictQuestion, set_conflict_dialog_dark_theme,
};
use crate::features::disk_map_view::DiskMapView;
use crate::features::file_operations::{
    FileOpPostedEvent, FileOperations, format_file_op_terminal_status,
};
use crate::features::parallel_storage_scanner::{
    ParallelStorageScanner, ScanOptions, ScanTerminalState, StorageScanDeliverySlot,
};
use crate::features::quick_actions::{
    QuickActions, paths_relative_to, set_quick_actions_dark_theme,
};
use crate::features::quick_look_window::{
    QuickLookSiblingView, QuickLookTargetResolution, QuickLookWindow, resolve_quick_look_target,
};
use crate::features::settings_dialog::set_settings_committed_notifier;
use crate::features::shell_context_menu::ShellContextMenu;
use crate::features::storage_analysis_view::StorageAnalysisView;
use crate::features::{
    PreviewDeliverySlot, create_command_palette_host, create_preview_host_with_slot,
    create_settings_dialog_host,
};
use crate::shell_bridge::{
    BridgeCommandContext, BridgeDriveMetadata, BridgeFileItem, BridgeFileOpEvent,
    BridgeFileOpEventKind, BridgeFileOpKind, BridgeFileOpRequest, BridgeHwnd, BridgePoint,
    BridgePreMutationHook, BridgePreviewDescriptor, BridgeRectF, CommandPaletteHost,
    DiskMapCallbacks, DiskMapHost, EngineControlBridge, FileOpsHost, PreviewHost,
    SettingsDialogHost, StorageAnalysisCallbacks, StorageAnalysisHost,
};

use super::engine_client::{EngineClient, FolderAggregateDelivery, ScopeCoverage};
use super::engine_status_policy::get_engine_status_presentation;
use super::explorer_chrome::{
    ChromeCommandId, ExplorerChrome, ExplorerChromeCallbacks, ScreenPoint, SearchChipCategory,
};
use super::explorer_sidebar::{ExplorerSidebar, SidebarItemKind, is_shell_uri};
use super::file_list_view::{
    FileListCallbacks, FileListView, K_TIMER_TYPE_AHEAD, ListRefreshOutcome, ListReplaceMode,
    ListSortOrder,
};
use super::folder_worker::{
    AsyncFolderWorker, DirectoryRenderSignature, FolderFilterRequest, FolderFilterResult,
    FolderListingSource, FolderLoadRequest, FolderLoadResult, FolderOutcome,
    K_ASYNC_FOLDER_FILTER_THRESHOLD, compute_directory_render_signature, filter_directory_borrowed,
};
use super::helpers::{
    UIA_CONTROL_BUTTON, UIA_CONTROL_LIST_ITEM, UiaSurfaceNodeDesc, default_system_drive_root,
    describe_type_label, expand_environment_variables, extract_extension_lower, file_name_of,
    format_display_name, is_directory_on_disk, join_path, normalize_folder_path,
    parent_directory_of, path_exists_on_disk, resolve_effective_theme, search_match_tier,
    snapshot_entry_to_explorer_item, system_prefers_dark_mode,
};
use super::icon_cache::IconCache;
use super::inspector_pane::{
    ExplorerInspectorPane, InspectorCallbacks, InspectorFolderAggregateState,
    InspectorMultiSelectionSummary,
};
use super::search_worker::{LocalSearchCoordinator, LocalSearchDeliverySlot, LocalSearchRequest};
use super::special_views::{
    GalleryView, GalleryViewCallbacks, HomeView, HomeViewCallbacks, ThisPcView, ThisPcViewCallbacks,
};
use super::thumbnail_cache::{ContentRevision, ThumbnailCache};
use crate::shell::session_store::{self, SaveScope};

const K_SHELL_CLASS_NAME: &str = "FastFilesMainWindow";

const K_TIMER_NOTICE_CLEAR: usize = 2;
const K_TIMER_DRIVES_CHANGED: usize = 7;
const K_TIMER_RENDER_RETRY: usize = 8;
// The file list starts its own timer on this window.
const _: () = assert!(
    K_TIMER_DRIVES_CHANGED != K_TIMER_TYPE_AHEAD && K_TIMER_RENDER_RETRY != K_TIMER_TYPE_AHEAD
);
const K_TIMER_MARQUEE_SCROLL: usize = 3;
const K_TIMER_STORAGE_SCAN_POLL: usize = 4;
/// Collects worker results whose wake message could not be posted (Q6).
const K_TIMER_WORKER_DELIVERY_POLL: usize = 5;
const K_WORKER_DELIVERY_POLL_MS: u32 = 250;
const K_MK_CONTROL: usize = 0x0008;
const K_MK_SHIFT: usize = 0x0004;

const K_SPECIAL_DISK_MAP_PREFIX: &str = "Disk Map|";
const K_SPECIAL_STORAGE_ANALYSIS_PREFIX: &str = "Storage Analysis|";

static ACTIVE_WINDOW_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALL_SHELL_HWNDS: parking_lot::Mutex<Vec<isize>> = parking_lot::Mutex::new(Vec::new());

fn register_global_shell_hwnd(hwnd: HWND) {
    let raw = hwnd.0 as isize;
    if raw == 0 {
        return;
    }
    let mut list = ALL_SHELL_HWNDS.lock();
    if !list.contains(&raw) {
        list.push(raw);
    }
}

fn unregister_global_shell_hwnd(hwnd: HWND) {
    let raw = hwnd.0 as isize;
    let mut list = ALL_SHELL_HWNDS.lock();
    list.retain(|&h| h != raw);
}

fn broadcast_settings_changed_to_all_windows() {
    let targets: Vec<isize> = ALL_SHELL_HWNDS.lock().clone();
    for raw in targets {
        let hwnd = HWND(raw as *mut c_void);
        // SAFETY: Posting refresh notification to live `WindowShell` HWNDs.
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = PostMessageW(Some(hwnd), K_WM_APP_SETTINGS_CHANGED, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedSearchScope {
    scope_code: u8,
    scope_path: String,
    everywhere: bool,
    instant_current_folder_filter: bool,
}

fn drive_root_for_path(path: &str) -> Option<String> {
    let norm = normalize_folder_path(path);
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        return Some(format!("{letter}:\\"));
    }
    None
}

/// Resolves effective search scope from saved `default_search_scope` without
/// overriding an explicit per-pane choice (E2).
fn resolve_search_scope(
    default_search_scope: &str,
    explicit_scope_everywhere: Option<bool>,
    in_folder: bool,
    folder_path: &str,
) -> ResolvedSearchScope {
    if !in_folder {
        return ResolvedSearchScope {
            scope_code: 3,
            scope_path: String::new(),
            everywhere: true,
            instant_current_folder_filter: false,
        };
    }
    if let Some(explicit_everywhere) = explicit_scope_everywhere {
        if explicit_everywhere {
            return ResolvedSearchScope {
                scope_code: 3,
                scope_path: String::new(),
                everywhere: true,
                instant_current_folder_filter: false,
            };
        }
        let code = if default_search_scope.eq_ignore_ascii_case("Current Folder") {
            0
        } else {
            1
        };
        return ResolvedSearchScope {
            scope_code: code,
            scope_path: folder_path.to_owned(),
            everywhere: false,
            instant_current_folder_filter: true,
        };
    }

    match default_search_scope.trim() {
        s if s.eq_ignore_ascii_case("Current Folder") => ResolvedSearchScope {
            scope_code: 0,
            scope_path: folder_path.to_owned(),
            everywhere: false,
            instant_current_folder_filter: true,
        },
        s if s.eq_ignore_ascii_case("Current Folder + Subfolders") => ResolvedSearchScope {
            scope_code: 1,
            scope_path: folder_path.to_owned(),
            everywhere: false,
            instant_current_folder_filter: true,
        },
        s if s.eq_ignore_ascii_case("Current Drive") => ResolvedSearchScope {
            scope_code: 2,
            scope_path: drive_root_for_path(folder_path).unwrap_or_else(|| folder_path.to_owned()),
            everywhere: false,
            instant_current_folder_filter: false,
        },
        _ => ResolvedSearchScope {
            scope_code: 3,
            scope_path: String::new(),
            everywhere: true,
            instant_current_folder_filter: false,
        },
    }
}

/// Returns the ordered terminal executable preference list matching
/// `QuickActions::launch_terminal_here` for deterministic testing without spawning processes (E2).
#[cfg(test)]
fn terminal_launch_candidates(preferred_terminal: &str) -> Vec<&'static str> {
    let pref = preferred_terminal.trim();
    let pref_auto = pref.is_empty() || pref.eq_ignore_ascii_case("Auto");
    let pref_ps = pref.eq_ignore_ascii_case("PowerShell");
    let mut out = Vec::new();
    if pref_auto
        || pref.eq_ignore_ascii_case("Windows Terminal")
        || pref.eq_ignore_ascii_case("wt.exe")
    {
        out.push("wt.exe");
    }
    if pref_auto
        || pref_ps
        || pref.eq_ignore_ascii_case("PowerShell 7")
        || pref.eq_ignore_ascii_case("pwsh.exe")
    {
        out.push("pwsh.exe");
    }
    if pref_auto
        || pref_ps
        || pref.eq_ignore_ascii_case("Windows PowerShell")
        || pref.eq_ignore_ascii_case("powershell.exe")
    {
        out.push("powershell.exe");
    }
    out.push("cmd.exe");
    out
}

thread_local! {
    static LIVE_SHELL_HWNDS: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
    static UNADOPTED_SHELL_PTRS: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
    /// Calls into each shell that are still on the stack, and whether its window is gone.
    static SHELL_FRAMES: RefCell<HashMap<usize, (u32, bool)>> = RefCell::new(HashMap::new());
}

/// A call into a `WindowShell` that is on the stack.
///
/// Closing a tab, a menu, a message box or a drag can destroy the window while such a call is
/// still running. The shell is therefore freed when the outermost call returns, not when
/// `WM_NCDESTROY` arrives.
struct ShellFrame(*mut WindowShell);

impl ShellFrame {
    fn enter(shell: *mut WindowShell) -> Self {
        SHELL_FRAMES.with(|frames| {
            frames
                .borrow_mut()
                .entry(shell as usize)
                .or_insert((0, false))
                .0 += 1;
        });
        Self(shell)
    }

    /// Hands the shell over to the outermost frame, which frees it.
    fn retire(&self) {
        SHELL_FRAMES.with(|frames| {
            if let Some(frame) = frames.borrow_mut().get_mut(&(self.0 as usize)) {
                frame.1 = true;
            }
        });
    }
}

impl Drop for ShellFrame {
    fn drop(&mut self) {
        let free = SHELL_FRAMES.with(|frames| {
            let mut frames = frames.borrow_mut();
            let key = self.0 as usize;
            let Some(frame) = frames.get_mut(&key) else {
                return false;
            };
            frame.0 -= 1;
            if frame.0 > 0 {
                return false;
            }
            let retired = frame.1;
            frames.remove(&key);
            retired
        });
        if free {
            // SAFETY: `WM_NCDESTROY` detached the pointer from the window and retired it exactly
            // once, and this was the last frame that could still use it.
            drop(unsafe { Box::from_raw(self.0) });
        }
    }
}

/// What a search does with the rows that are in the list when its results arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchRows {
    /// They belong to something else.
    Replace,
    /// They answer the same query, which is only repeated because files changed. They stay until
    /// the new answer is complete.
    Hold,
    /// They are the first part of this answer.
    Extend,
}

impl SearchRows {
    /// Whether the selection, the scroll position and a rename in progress are kept.
    fn keeps_interaction(self) -> bool {
        self != Self::Replace
    }
}

/// Captured per-pane search request context so replies, fallback, cancellation,
/// and policy changes always bind to the originating pane, root, sort, and visibility (Q1-Q3).
#[derive(Debug, Clone)]
struct ActiveSearchContext {
    pane_epoch: u64,
    engine_request_id: u64,
    local_gen: u64,
    effective_query: String,
    scope_code: u8,
    scope_path: String,
    everywhere: bool,
    show_hidden: bool,
    sort_field: ExplorerSortField,
    sort_ascending: bool,
    sort_supported_by_engine: bool,
    used_hidden_filter_clause: bool,
    scope_coverage: ScopeCoverage,
    rows: SearchRows,
}

/// Wire scope of a search that must not leave its folder.
const K_SCOPE_CURRENT_DIRECTORY: u8 = 0;

/// Maps UI sort selection onto the engine wire sort field (`0..=6`) and reports
/// whether the engine natively orders by that field before applying `max_results`.
const fn map_explorer_sort_to_wire(field: ExplorerSortField, ascending: bool) -> (u8, bool, bool) {
    match field {
        ExplorerSortField::Relevance => (0, false, true),
        ExplorerSortField::Name => (1, !ascending, true),
        ExplorerSortField::Path => (2, !ascending, true),
        ExplorerSortField::Size => (3, !ascending, true),
        ExplorerSortField::DateModified => (4, !ascending, true),
        // Wire sort enum 0..=6 has no Type column; sort locally and flag truncation limitation.
        ExplorerSortField::Type => (1, !ascending, false),
    }
}

/// Decides whether an empty engine search response for `ctx` should fall back to
/// bounded local enumeration rather than trusting the empty reply as complete (Q2).
fn should_run_local_fallback_for_search_response(
    status: IndexedSearchStatus,
    candidate_count: usize,
    ctx: &ActiveSearchContext,
) -> bool {
    if status == IndexedSearchStatus::Unavailable {
        return true;
    }
    if status != IndexedSearchStatus::Completed || candidate_count > 0 {
        return false;
    }
    match ctx.scope_coverage {
        ScopeCoverage::Covered => false,
        ScopeCoverage::WatchedFolderOnly => ctx.scope_code != 0,
        ScopeCoverage::Uncertain | ScopeCoverage::Uncovered => !ctx.everywhere,
    }
}

struct DropQueryPayload {
    pt: POINTL,
    destination: String,
}

struct DropFeedbackPayload {
    active: bool,
    pt: POINTL,
    effect: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct UiaPublishedSignature {
    view_kind: u8,
    pane_idx: usize,
    pane_epoch: u64,
    list_revision: u64,
    search_mode: bool,
    scope_hash: u64,
    inspector_mode: u8,
    tab_count: usize,
    active_tab: usize,
    enabled_buttons: u64,
    window_w_tenths: i32,
    window_h_tenths: i32,
    content_tenths: [i32; 4],
    dpi: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusRegion {
    Sidebar,
    CenterView,
    SplitRightView,
    Inspector,
}

/// What a typed path leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FoundPath {
    Folder,
    File,
    Nothing,
}

impl FoundPath {
    /// Asks the disk or the network, which can take long.
    fn look_up(path: &str) -> Self {
        if is_directory_on_disk(path) {
            Self::Folder
        } else if path_exists_on_disk(path) {
            Self::File
        } else {
            Self::Nothing
        }
    }

    /// The same for an item picked in a view. One that needs a sign-in counts as a file, so that
    /// Windows is asked to open it and can say so.
    fn look_up_picked(path: &str) -> Self {
        const REFUSALS: [i32; 10] = [5, 86, 1219, 1244, 1326, 1327, 1330, 1331, 1907, 1909];
        let found = Self::look_up(path);
        if found == Self::Nothing
            && let Err(error) = std::fs::symlink_metadata(path)
            && error
                .raw_os_error()
                .is_some_and(|code| REFUSALS.contains(&code))
        {
            return Self::File;
        }
        found
    }
}

/// A path being looked up on the network, and where the user was when it was typed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PathLookup {
    path: String,
    pane_idx: usize,
    from: NavigationLocation,
    /// An item picked in a view, not a path typed as the place to go to.
    is_picked: bool,
}

impl PathLookup {
    /// Whether the answer still counts once the user has gone elsewhere: a picked file opens in its
    /// own program, wherever this window is by then.
    fn outlives_navigation(&self, found: FoundPath) -> bool {
        self.is_picked && found == FoundPath::File
    }

    fn status(&self) -> String {
        format!("Looking for {}\u{2026}", self.path)
    }
}

#[derive(Debug, Clone)]
enum ShellAction {
    Back,
    Forward,
    Up,
    Refresh,
    NavigatePath(String),
    ShowBreadcrumbMenu(String, ScreenPoint),
    SelectTab(usize),
    CloseTab(usize),
    NewTab(Option<String>),
    ReorderTab(usize, usize),
    TabContextMenu(usize, ScreenPoint),
    Command(ChromeCommandId),
    ExecuteCommandId(String),
    ShowNewMenu(ScreenPoint),
    ShowSortMenu(ScreenPoint),
    ShowViewMenu(ScreenPoint),
    ShowMoreMenu(ScreenPoint),
    ToggleInspector,
    ToggleSplitPane,
    SearchTextChanged(String),
    SearchSubmit,
    SearchFocusResults,
    SearchClear,
    ToggleSearchScope(bool),
    ToggleSearchChip(SearchChipCategory, String),
    SetDisplayMode(FileDisplayMode),
    IndexBadgeClick,
    Minimize,
    MaximizeRestore,
    CloseWindow,
    OpenItem(ExplorerFileItem),
    OpenPath(String, bool),
    OpenDiskMap(String),
    OpenDiskMapExtension(String, u16),
    OpenStorageAnalysis(String),
    StartStorageScan(String),
    CancelStorageScan,
    StorageMetricChanged(bool),
    PickStorageScope(ScreenPoint),
    SelectionChanged,
    SortChanged(ExplorerSortField, bool),
    StartDrag(Vec<String>),
    DropFiles {
        sources: Vec<String>,
        effect: u32,
        destination: String,
    },
    FileContextMenu(Option<usize>, ScreenPoint, usize),
    PathContextMenu(String, ScreenPoint),
    /// A network path that was typed or picked has been looked up.
    PathLookedUp(Arc<PathLookup>, FoundPath),
    RenameItem(ExplorerFileItem, String),
    TogglePin(String, bool),
    InspectorSetMode(InspectorPaneMode),
    InspectorProperties(Vec<String>),
    InspectorQuickLook(String),
    InspectorDelete(Vec<String>),
    CopyText(String),
    RevealPath(String),
    RequestRepaint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FolderAggregateTarget {
    pub pane_idx: usize,
    pub pane_epoch: u64,
    pub folder_path: String,
    pub volume_row_id: i64,
    pub frn_low: u64,
    pub frn_high: u64,
    pub is_selected_child: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggregateTargetDecision {
    NoChange,
    RequestNew,
    WaitColdIdentity,
    MarkUnavailable,
    Cleared,
}

/// Coordinates active folder aggregate requests across panes and selection transitions (G2).
#[derive(Default)]
pub(crate) struct FolderAggregateTracker {
    active_target: Option<FolderAggregateTarget>,
    active_request_id: u64,
    pending_cold: bool,
}

impl FolderAggregateTracker {
    pub(crate) fn reconcile(
        &mut self,
        next_target: Option<FolderAggregateTarget>,
        can_await_cold_identity: bool,
    ) -> AggregateTargetDecision {
        let Some(target) = next_target else {
            self.active_target = None;
            self.active_request_id = 0;
            self.pending_cold = false;
            return AggregateTargetDecision::Cleared;
        };

        let same_target = self.active_target.as_ref().is_some_and(|cur| {
            cur.pane_idx == target.pane_idx
                && cur.pane_epoch == target.pane_epoch
                && cur.is_selected_child == target.is_selected_child
                && cur.volume_row_id == target.volume_row_id
                && cur.frn_low == target.frn_low
                && cur.frn_high == target.frn_high
                && windows_path_equal(&cur.folder_path, &target.folder_path)
        });

        if same_target {
            if target.volume_row_id > 0 && self.active_request_id != 0 {
                return AggregateTargetDecision::NoChange;
            }
            if target.volume_row_id == 0 {
                if self.pending_cold && !can_await_cold_identity {
                    self.pending_cold = false;
                    return AggregateTargetDecision::MarkUnavailable;
                }
                return AggregateTargetDecision::NoChange;
            }
        }

        self.active_target = Some(target.clone());
        self.active_request_id = 0;
        if target.volume_row_id > 0 {
            self.pending_cold = false;
            AggregateTargetDecision::RequestNew
        } else if can_await_cold_identity {
            self.pending_cold = true;
            AggregateTargetDecision::WaitColdIdentity
        } else {
            self.pending_cold = false;
            AggregateTargetDecision::MarkUnavailable
        }
    }

    pub(crate) fn bind_request_id(&mut self, request_id: u64) {
        self.active_request_id = request_id;
    }

    pub(crate) fn matches_inspector_delivery(
        &self,
        active_pane_idx: usize,
        target: &FolderAggregateTarget,
        request_id: u64,
    ) -> bool {
        target.pane_idx == active_pane_idx
            && request_id != 0
            && request_id == self.active_request_id
            && self.active_target.as_ref().is_some_and(|cur| {
                cur.pane_idx == target.pane_idx
                    && cur.pane_epoch == target.pane_epoch
                    && cur.is_selected_child == target.is_selected_child
                    && cur.volume_row_id == target.volume_row_id
                    && cur.frn_low == target.frn_low
                    && cur.frn_high == target.frn_high
                    && windows_path_equal(&cur.folder_path, &target.folder_path)
            })
    }
}

struct FolderAggregateResultMsg {
    target: FolderAggregateTarget,
    delivery: FolderAggregateDelivery,
}

struct DirectoryErrorMsg {
    path: String,
    reason: DirectoryErrorReason,
}

struct PaneViewState {
    file_list: FileListView,
    /// The place whose content the pane holds. `None` when it has to be loaded again.
    shown_location: Option<NavigationLocation>,
    search_state: ExplorerSearchState,
    explicit_search_scope: Option<bool>,
    last_search_request_id: u64,
    active_search: Option<ActiveSearchContext>,
    search_started_at: Instant,
    current_loaded_path: String,
    current_dir_identity: Option<(i64, u64, u64)>,
    current_dir_from_snapshot: bool,
    cached_listing: Option<FolderListingSource>,
    last_dir_signature: Option<DirectoryRenderSignature>,
    latest_load_req_id: u64,
    /// The load that [`WindowShell::reread_folder_the_engine_cannot_show`] is waiting for, and
    /// whether the folder has changed since it was submitted.
    reread_req_id: Option<u64>,
    reread_again: bool,
    /// The quick folder filter has already answered the search in progress.
    search_rows_are_new: bool,
    /// The list's replacement count when a new query began. While it is the same, the rows are
    /// those from before that query.
    replacements_before_query: Option<u64>,
    latest_filter_req_id: u64,
    pane_epoch: u64,
    is_partial_fallback: bool,
    directory_status: DirectoryEnumerationStatus,
}

impl PaneViewState {
    fn new(pane_index: usize, queue: Arc<Mutex<VecDeque<ShellAction>>>) -> Self {
        let mut file_list = FileListView::new();

        let q1 = Arc::clone(&queue);
        let q2 = Arc::clone(&queue);
        let q3 = Arc::clone(&queue);
        let q4 = Arc::clone(&queue);
        let q5 = Arc::clone(&queue);
        let q6 = Arc::clone(&queue);
        let q7 = Arc::clone(&queue);
        let q8 = Arc::clone(&queue);
        let q9 = Arc::clone(&queue);
        let q10 = Arc::clone(&queue);

        file_list.callbacks = FileListCallbacks {
            on_activate_item: Some(Box::new(move |item| {
                if let Ok(mut q) = q1.lock() {
                    q.push_back(ShellAction::OpenItem(item.clone()));
                }
            })),
            on_selection_changed: Some(Box::new(move || {
                if let Ok(mut q) = q2.lock() {
                    q.push_back(ShellAction::SelectionChanged);
                }
            })),
            on_sort_changed: Some(Box::new(move |field, asc| {
                if let Ok(mut q) = q3.lock() {
                    q.push_back(ShellAction::SortChanged(field, asc));
                }
            })),
            on_start_drag: Some(Box::new(move |paths| {
                if let Ok(mut q) = q4.lock() {
                    q.push_back(ShellAction::StartDrag(paths.to_vec()));
                }
            })),
            on_context_menu: Some(Box::new(move |idx, pt| {
                if let Ok(mut q) = q5.lock() {
                    q.push_back(ShellAction::FileContextMenu(idx, pt, pane_index));
                }
            })),
            on_navigate_up: Some(Box::new(move || {
                if let Ok(mut q) = q6.lock() {
                    q.push_back(ShellAction::Up);
                }
            })),
            on_rename_item: Some(Box::new(move |item, new_name| {
                if let Ok(mut q) = q7.lock() {
                    q.push_back(ShellAction::RenameItem(item.clone(), new_name.to_owned()));
                }
            })),
            on_search_everywhere: Some(Box::new(move || {
                if let Ok(mut q) = q8.lock() {
                    q.push_back(ShellAction::ToggleSearchScope(true));
                }
            })),
            on_empty_action: Some(Box::new(move || {
                if let Ok(mut q) = q10.lock() {
                    q.push_back(ShellAction::Refresh);
                }
            })),
            on_request_repaint: Some(Box::new(move || {
                if let Ok(mut q) = q9.lock() {
                    q.push_back(ShellAction::RequestRepaint);
                }
            })),
        };

        Self {
            file_list,
            shown_location: None,
            search_state: ExplorerSearchState::default(),
            explicit_search_scope: None,
            last_search_request_id: 0,
            active_search: None,
            search_started_at: Instant::now(),
            current_loaded_path: String::new(),
            current_dir_identity: None,
            current_dir_from_snapshot: false,
            cached_listing: None,
            last_dir_signature: None,
            latest_load_req_id: 0,
            reread_req_id: None,
            reread_again: false,
            search_rows_are_new: false,
            replacements_before_query: None,
            latest_filter_req_id: 0,
            pane_epoch: 1,
            is_partial_fallback: false,
            directory_status: DirectoryEnumerationStatus::Success,
        }
    }
}

/// Primary desktop Explorer window hosting chrome, sidebar, file list/special views,
/// storage analytics, inspector, engine IPC client, and COM UIA tree.
pub struct WindowShell {
    hwnd: HWND,
    actions: Arc<Mutex<VecDeque<ShellAction>>>,
    settings: Settings,
    dark_theme: bool,
    window_active: bool,
    renderer: D2DRenderer,
    nc_max_state: NcMaximizeButtonState,
    tracking_mouse_leave: bool,
    marquee_timer_active: bool,
    /// The network path, typed or picked, that is being looked up; a later navigation takes its place.
    path_lookup: Option<Arc<PathLookup>>,
    shortcuts: ShortcutMap,
    drop_target: Option<IDropTarget>,

    // Services & caches
    engine: Arc<EngineClient>,
    engine_state: EngineConnectionState,
    engine_privileged_active: bool,
    engine_has_coverage: bool,
    local_search_delivery: Arc<LocalSearchDeliverySlot>,
    local_search: Option<LocalSearchCoordinator>,
    worker_delivery_poll_active: bool,
    folder_worker: Option<AsyncFolderWorker>,
    icon_cache: Option<IconCache>,
    thumbnail_cache: Option<ThumbnailCache>,
    drives: Vec<DriveMetadata>,

    // Navigation & Panes
    workspace: NavigationWorkspace,
    panes: [PaneViewState; 2],
    sidebar_width_dip: f32,
    inspector_width_dip: f32,
    inspector_mode: InspectorPaneMode,
    splitter_dragging: Option<u8>, // 1 = sidebar splitter, 2 = inspector splitter
    focus_region: FocusRegion,

    // Core UI surfaces
    chrome: ExplorerChrome,
    sidebar: ExplorerSidebar,
    home_view: HomeView,
    this_pc_view: ThisPcView,
    gallery_view: GalleryView,
    inspector: ExplorerInspectorPane,

    // Feature hosts & tools (M3-D)
    disk_map: DiskMapView,
    storage_analysis: StorageAnalysisView,
    scanner: ParallelStorageScanner,
    storage_scan_delivery: Arc<StorageScanDeliverySlot>,
    storage_tree_cache: BoundedStorageTreeCache,
    committed_category_ruleset: Arc<StorageCategoryRuleset>,
    active_storage_scan_scope: Option<String>,
    active_storage_scan_id: u64,
    displayed_storage_scope: String,
    archive_worker: ArchiveWorker,
    file_ops: Arc<FileOperations>,
    preview_delivery: Arc<PreviewDeliverySlot>,
    preview_window_gen: u64,
    preview_host: Arc<dyn PreviewHost>,
    command_palette: Option<Box<dyn CommandPaletteHost>>,
    settings_dialog: Option<Box<dyn SettingsDialogHost>>,
    quick_look: QuickLookWindow,
    quick_look_sibling_cache: [(
        u64,
        ExplorerSortField,
        bool,
        std::sync::Weak<QuickLookSiblingView>,
    ); 2],

    // Status & transient notices
    transient_status: String,
    last_operation_errors: Vec<String>,
    active_preview_req_id: u64,
    active_preview_path: String,
    active_preview_revision: Option<ContentRevision>,
    aggregate_tracker: FolderAggregateTracker,
    current_rects: ExplorerShellRects,
    content_rect: RectF,
    left_pane_rect: RectF,
    right_pane_rect: RectF,
    sidebar_splitter_rect: RectF,
    inspector_splitter_rect: RectF,

    // UIA Bridge
    uia_owner_state: Arc<UiaOwnerState>,
    uia_snapshot: Arc<UiaTreeSnapshot>,
    uia_channel: Arc<UiaMutationChannel>,
    uia_advised: Arc<UiaAdvisedEvents>,
    uia_root_simple: Option<IRawElementProviderSimple>,
    uia_router: ff_ui_core::uia::UiaEventRouter,
    uia_client_requested: bool,
    uia_tree_dirty: bool,
    uia_last_published: Option<UiaPublishedSignature>,
}

impl WindowShell {
    /// Creates and displays a new FastFiles shell window, optionally navigated to `initial_path`.
    pub fn create(initial_path: Option<&str>, n_cmd_show: i32) -> Option<HWND> {
        let class_name = to_wide_null(K_SHELL_CLASS_NAME);
        // SAFETY: Querying process module handle for window class registration.
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(Self::wnd_proc),
            hInstance: instance,
            // SAFETY: Loading application icon resource for window class.
            hIcon: unsafe {
                LoadIconW(Some(instance), PCWSTR(101 as *const u16)).unwrap_or_default()
            },
            // SAFETY: Loading default arrow cursor for window class.
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: Class registration lasts for process lifetime.
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let settings = load_settings(false);
        let initial_dir = initial_path
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| settings.startup_location.clone());

        let actions = Arc::new(Mutex::new(VecDeque::new()));
        let uia_owner_state = Arc::new(UiaOwnerState::new());
        let placeholder_hwnd = HWND::default();
        let uia_snapshot = Arc::new(UiaTreeSnapshot::new(
            placeholder_hwnd,
            Arc::clone(&uia_owner_state),
            1.0,
        ));
        let uia_channel = Arc::new(UiaMutationChannel::new(
            placeholder_hwnd,
            K_WM_APP_UIA_MUTATION,
        ));
        let uia_advised = Arc::new(UiaAdvisedEvents::new());
        let mut uia_router = ff_ui_core::uia::UiaEventRouter::default();
        bind_uia_event_router(
            &mut uia_router,
            Arc::clone(&uia_snapshot) as Arc<dyn UiaProviderModel>,
            Arc::clone(&uia_channel),
            Arc::clone(&uia_advised),
        );

        let dark_theme = resolve_dark_theme(&settings);
        let is_first_window = ACTIVE_WINDOW_COUNT.load(Ordering::Acquire) == 0;
        let mut workspace = match session_store::session_file() {
            Some(path) => session_store::load(path, &default_system_drive_root()),
            None => NavigationWorkspace::new(default_system_drive_root()),
        };
        let restore = is_first_window
            && initial_path.is_none_or(str::is_empty)
            && settings.restore_previous_session;
        if !(restore && workspace.restore_open_tabs_from_state()) {
            workspace.start_at(initial_location(&initial_dir));
        }
        let saved_rect = Some(workspace.state())
            .filter(|state| is_first_window && state.has_window_rect)
            .map(|state| {
                let rect = RECT {
                    left: state.window_left,
                    top: state.window_top,
                    right: state.window_left.saturating_add(state.window_width),
                    bottom: state.window_top.saturating_add(state.window_height),
                };
                (rect, state.window_maximized)
            });

        let file_ops = Arc::new(FileOperations::new());
        let preview_delivery = Arc::new(PreviewDeliverySlot::new_closed());
        let preview_host = create_preview_host_with_slot(Arc::clone(&preview_delivery));

        let shell = Box::new(Self {
            hwnd: HWND::default(),
            actions: Arc::clone(&actions),
            settings,
            dark_theme,
            window_active: true,
            renderer: D2DRenderer::new(),
            nc_max_state: NcMaximizeButtonState::default(),
            tracking_mouse_leave: false,
            marquee_timer_active: false,
            path_lookup: None,
            shortcuts: ShortcutMap::new(),
            drop_target: None,
            engine: Arc::new(EngineClient::new()),
            engine_state: EngineConnectionState::Starting,
            engine_privileged_active: false,
            engine_has_coverage: false,
            local_search_delivery: Arc::new(LocalSearchDeliverySlot::new()),
            local_search: None,
            worker_delivery_poll_active: false,
            folder_worker: None,
            icon_cache: None,
            thumbnail_cache: None,
            drives: query_all_drive_metadata(),
            workspace,
            panes: [
                PaneViewState::new(0, Arc::clone(&actions)),
                PaneViewState::new(1, Arc::clone(&actions)),
            ],
            sidebar_width_dip: 240.0,
            inspector_width_dip: 310.0,
            inspector_mode: InspectorPaneMode::None,
            splitter_dragging: None,
            focus_region: FocusRegion::CenterView,
            chrome: ExplorerChrome::new(),
            sidebar: ExplorerSidebar::new(),
            home_view: HomeView::new(),
            this_pc_view: ThisPcView::new(),
            gallery_view: GalleryView::new(0),
            inspector: ExplorerInspectorPane::new(),
            disk_map: DiskMapView::new(),
            storage_analysis: StorageAnalysisView::new(),
            scanner: ParallelStorageScanner::new(),
            storage_scan_delivery: Arc::new(StorageScanDeliverySlot::new()),
            storage_tree_cache: BoundedStorageTreeCache::single_scope(),
            committed_category_ruleset: Arc::new(StorageCategoryRuleset::from_defaults(0)),
            active_storage_scan_scope: None,
            active_storage_scan_id: 0,
            displayed_storage_scope: String::new(),
            archive_worker: ArchiveWorker::new(),
            file_ops,
            preview_delivery,
            preview_window_gen: 0,
            preview_host,
            command_palette: None,
            settings_dialog: None,
            quick_look: QuickLookWindow::new(),
            quick_look_sibling_cache: [
                (0, ExplorerSortField::Name, true, std::sync::Weak::new()),
                (0, ExplorerSortField::Name, true, std::sync::Weak::new()),
            ],
            transient_status: String::new(),
            last_operation_errors: Vec::new(),
            active_preview_req_id: 0,
            active_preview_path: String::new(),
            active_preview_revision: None,
            aggregate_tracker: FolderAggregateTracker::default(),
            current_rects: ExplorerShellRects::default(),
            content_rect: RectF::default(),
            left_pane_rect: RectF::default(),
            right_pane_rect: RectF::default(),
            sidebar_splitter_rect: RectF::default(),
            inspector_splitter_rect: RectF::default(),
            uia_owner_state,
            uia_snapshot,
            uia_channel,
            uia_advised,
            uia_root_simple: None,
            uia_router,
            uia_client_requested: false,
            uia_tree_dirty: false,
            uia_last_published: None,
        });

        let title = to_wide_null("FastFiles+");
        let raw_ptr = Box::into_raw(shell);
        UNADOPTED_SHELL_PTRS.with(|set| {
            set.borrow_mut().insert(raw_ptr as usize);
        });
        // SAFETY: `CreateWindowExW` uses `WINDOW_EX_STYLE(0)` (never `WS_EX_NOREDIRECTIONBITMAP`)
        // and passes `raw_ptr` cleanly to `WM_NCCREATE`.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1320,
                840,
                None,
                None,
                Some(instance),
                Some(raw_ptr.cast()),
            )
        };

        let Ok(hwnd) = hwnd else {
            // Reclaim `Box` ONLY if `WM_NCCREATE` never adopted `raw_ptr` (avoids double-free if `WM_NCDESTROY` already freed it).
            let unadopted =
                UNADOPTED_SHELL_PTRS.with(|set| set.borrow_mut().remove(&(raw_ptr as usize)));
            if unadopted {
                // SAFETY: Window creation failed before `WM_NCCREATE` adopted `raw_ptr`.
                unsafe {
                    drop(Box::from_raw(raw_ptr));
                }
            }
            return None;
        };
        if hwnd.0.is_null() {
            let unadopted =
                UNADOPTED_SHELL_PTRS.with(|set| set.borrow_mut().remove(&(raw_ptr as usize)));
            if unadopted {
                // SAFETY: `raw_ptr` was never adopted by `WM_NCCREATE`.
                unsafe {
                    drop(Box::from_raw(raw_ptr));
                }
            }
            return None;
        }

        // SAFETY: Force WM_NCCALCSIZE recalculation before showing so the custom title bar
        // replaces the standard Win32 caption immediately, then show with caller's `SW_*` flag.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let maximize = saved_rect.is_some_and(|(rect, maximized)| {
                place_window(hwnd, rect) && maximized && n_cmd_show == SW_SHOW.0
            });
            let show = if maximize {
                SW_MAXIMIZE
            } else {
                SHOW_WINDOW_CMD(n_cmd_show)
            };
            let _ = ShowWindow(hwnd, show);
        }
        Some(hwnd)
    }

    /// Returns `true` iff `hwnd` is a live, valid [`WindowShell`] window on the UI thread.
    #[must_use]
    pub fn is_shell_window(hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        // SAFETY: Checking Win32 window validity before inspecting class name/wndproc.
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return false;
        }
        let in_live_set = LIVE_SHELL_HWNDS.with(|set| set.borrow().contains(&(hwnd.0 as isize)));
        if !in_live_set {
            return false;
        }
        let mut cls_buf = [0u16; 64];
        // SAFETY: Querying window class name into stack buffer.
        let len = unsafe { GetClassNameW(hwnd, &mut cls_buf) };
        if len <= 0 || from_wide(&cls_buf[..len as usize]) != K_SHELL_CLASS_NAME {
            return false;
        }
        // SAFETY: Verifying `GWLP_WNDPROC` matches `Self::wnd_proc`.
        let proc_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
        proc_ptr == (Self::wnd_proc as *const () as usize as isize)
    }

    /// Routes keyboard accelerators from the main message loop.
    pub fn handle_message_filter(
        hwnd: HWND,
        msg: &windows::Win32::UI::WindowsAndMessaging::MSG,
    ) -> bool {
        if !Self::is_shell_window(hwnd) {
            return false;
        }
        // SAFETY: `is_shell_window` verified `hwnd` owns a live `WindowShell` instance.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowShell;
        if ptr.is_null() {
            return false;
        }
        let _frame = ShellFrame::enter(ptr);
        // SAFETY: Used only on the UI thread, and `_frame` keeps the shell allocated.
        let shell = unsafe { &mut *ptr };
        if let Some(palette) = shell.command_palette.as_mut()
            && palette.is_visible()
        {
            return false;
        }
        // SAFETY: Checking current Win32 focus owner.
        let focused = unsafe { GetFocus() };
        let is_edit_focused = focused == shell.chrome.address_edit_hwnd()
            || focused == shell.chrome.search_edit_hwnd()
            || focused == shell.panes[0].file_list.rename_edit_hwnd()
            || focused == shell.panes[1].file_list.rename_edit_hwnd();
        if msg.message == WM_KEYDOWN || msg.message == WM_SYSKEYDOWN {
            let vk = msg.wParam.0 as u16;
            if shell.handle_global_shortcut(vk, is_edit_focused) {
                return true;
            }
        }
        false
    }

    fn on_create(&mut self, hwnd: HWND) {
        self.hwnd = hwnd;
        ACTIVE_WINDOW_COUNT.fetch_add(1, Ordering::Relaxed);
        register_global_shell_hwnd(hwnd);
        set_settings_committed_notifier(Arc::new(broadcast_settings_changed_to_all_windows));
        for p in &mut self.panes {
            p.file_list
                .set_sort_options(self.settings.folders_first, self.settings.natural_sort);
        }

        let dpi_scale = dpi_scale_for_window(hwnd);
        apply_immersive_dark_title_bar(hwnd, self.dark_theme);
        let mica_ok = apply_mica_alt_backdrop(hwnd, self.dark_theme);
        let _ = self.renderer.initialize(hwnd);
        self.renderer.set_mica_active(mica_ok);
        self.renderer.apply_dpi();
        enable_native_dark_popup_menus(self.dark_theme);
        set_conflict_dialog_dark_theme(self.dark_theme);
        set_quick_actions_dark_theme(self.dark_theme);
        self.reload_shortcuts_from_disk();

        // Rebind UIA state with live HWND now that `hwnd` is known.
        self.uia_snapshot = Arc::new(UiaTreeSnapshot::new(
            hwnd,
            Arc::clone(&self.uia_owner_state),
            dpi_scale,
        ));
        self.uia_channel = Arc::new(UiaMutationChannel::new(hwnd, K_WM_APP_UIA_MUTATION));
        let mut router = ff_ui_core::uia::UiaEventRouter::default();
        bind_uia_event_router(
            &mut router,
            Arc::clone(&self.uia_snapshot) as Arc<dyn UiaProviderModel>,
            Arc::clone(&self.uia_channel),
            Arc::clone(&self.uia_advised),
        );
        self.uia_router = router;
        let root_prov: IRawElementProviderSimple = UiaRootProvider::new(
            Arc::clone(&self.uia_snapshot) as Arc<dyn UiaProviderModel>,
            Arc::clone(&self.uia_channel),
            Arc::clone(&self.uia_advised),
        )
        .into();
        self.uia_root_simple = Some(root_prov);

        // Initialize caches & child windows
        let worker_hwnd = hwnd.0 as usize;
        self.folder_worker = Some(AsyncFolderWorker::new(Arc::new(move |pane_idx| {
            // SAFETY: Waking the UI thread; the message carries no payload, so a late or
            // lost wake can neither leak a listing nor touch a new owner of the handle.
            unsafe {
                PostMessageW(
                    Some(HWND(worker_hwnd as *mut c_void)),
                    K_WM_APP_FOLDER_WORKER_READY,
                    WPARAM(pane_idx),
                    LPARAM(0),
                )
                .is_ok()
            }
        })));
        let search_wake_hwnd = hwnd.0 as usize;
        self.local_search = Some(LocalSearchCoordinator::new(
            Arc::clone(&self.local_search_delivery),
            Arc::new(move |pane_idx| {
                // SAFETY: Waking UI thread to drain coalesced single-slot search update.
                unsafe {
                    PostMessageW(
                        Some(HWND(search_wake_hwnd as *mut c_void)),
                        K_WM_APP_LOCAL_SEARCH_READY,
                        WPARAM(pane_idx),
                        LPARAM(0),
                    )
                    .is_ok()
                }
            }),
        ));
        self.icon_cache = Some(IconCache::new(hwnd));
        self.thumbnail_cache = Some(ThumbnailCache::new(hwnd));
        self.gallery_view.set_notify_hwnd(hwnd.0 as isize);
        self.panes[0].file_list.attach_parent_hwnd(hwnd);
        self.panes[1].file_list.attach_parent_hwnd(hwnd);

        self.wire_callbacks();

        self.chrome.initialize(hwnd);
        self.chrome.apply_theme(self.dark_theme);

        let drop_hwnd_val = hwnd.0 as usize;
        let drop_q = Arc::clone(&self.actions);
        let dt = crate::features::OleDragDrop::create_file_drop_target(
            Box::new(move |pt| {
                let target_hwnd = HWND(drop_hwnd_val as *mut c_void);
                if !WindowShell::is_shell_window(target_hwnd) {
                    return String::new();
                }
                let mut payload = DropQueryPayload {
                    pt,
                    destination: String::new(),
                };
                // SAFETY: Synchronous STA UI-thread query against live `WindowShell`.
                unsafe {
                    let _ = SendMessageW(
                        target_hwnd,
                        K_WM_APP_QUERY_DROP_TARGET,
                        Some(WPARAM(0)),
                        Some(LPARAM(&raw mut payload as isize)),
                    );
                }
                payload.destination
            }),
            Box::new(move |sources, effect, destination| {
                if let Ok(mut guard) = drop_q.lock() {
                    guard.push_back(ShellAction::DropFiles {
                        sources,
                        effect,
                        destination,
                    });
                }
                let target_hwnd = HWND(drop_hwnd_val as *mut c_void);
                // SAFETY: Waking UI thread to enqueue dropped file operation.
                unsafe {
                    let _ = PostMessageW(
                        Some(target_hwnd),
                        K_WM_APP_SHELL_ACTION,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }),
            Some(Box::new(move |active, pt, effect| {
                let target_hwnd = HWND(drop_hwnd_val as *mut c_void);
                if !WindowShell::is_shell_window(target_hwnd) {
                    return;
                }
                let payload = DropFeedbackPayload { active, pt, effect };
                // SAFETY: Synchronous STA UI-thread drop-target visual feedback update.
                unsafe {
                    let _ = SendMessageW(
                        target_hwnd,
                        K_WM_APP_UPDATE_DROP_FEEDBACK,
                        Some(WPARAM(0)),
                        Some(LPARAM(&raw const payload as isize)),
                    );
                }
            })),
        );
        // SAFETY: Registering `IDropTarget` for this STA shell window (revoked in `on_destroy`).
        if unsafe { RegisterDragDrop(hwnd, &dt) }.is_ok() {
            self.drop_target = Some(dt);
        }

        // Bind receiver-owned preview slot to this live HWND (existing `preview_host` already
        // targets `self.preview_delivery`, avoiding a redundant worker-pool recreation and
        // ensuring `Drop` of a temporary controller never closes the bound slot).
        let bridge_hwnd = BridgeHwnd(hwnd.0 as isize);
        self.preview_window_gen = self.preview_window_gen.wrapping_add(1).max(1);
        self.preview_delivery
            .bind(bridge_hwnd, K_WM_APP_PREVIEW_READY, self.preview_window_gen);
        let q_exec = Arc::clone(&self.actions);
        let wake_hwnd = hwnd.0 as usize;
        self.command_palette = Some(create_command_palette_host(
            bridge_hwnd,
            Box::new(move |cmd_id| {
                if let Ok(mut q) = q_exec.lock() {
                    q.push_back(ShellAction::ExecuteCommandId(cmd_id.to_owned()));
                }
                // SAFETY: Waking UI window after command selection.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(wake_hwnd as *mut c_void)),
                        K_WM_APP_SHELL_ACTION,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }),
        ));
        let mut sd = create_settings_dialog_host(bridge_hwnd);
        sd.set_engine_bridge(Some(
            Arc::clone(&self.engine) as Arc<dyn EngineControlBridge>
        ));
        sd.set_dark_theme(self.dark_theme);
        self.settings_dialog = Some(sd);

        let preview_hook_ref = Arc::clone(&self.preview_host);
        let engine_hook_ref = Arc::clone(&self.engine);
        let pre_hook: BridgePreMutationHook = Arc::new(move |paths| {
            preview_hook_ref.cancel_and_wait_for_paths(paths, 400);
            let _ = engine_hook_ref.release_directory_watches(paths, 250);
        });
        self.file_ops.set_pre_mutation_hook(Some(pre_hook));
        let _ = self.file_ops.start(bridge_hwnd);

        // Start EngineClient
        let raw_hwnd_val = hwnd.0 as usize;
        let gen_hwnd = raw_hwnd_val;
        let status_hwnd = raw_hwnd_val;
        let dir_err_hwnd = raw_hwnd_val;
        self.engine.start(
            Arc::new(move |_gen| {
                // SAFETY: Waking UI thread on snapshot generation transition.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(gen_hwnd as *mut c_void)),
                        K_WM_APP_ENGINE_SNAPSHOT_CHANGED,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }),
            Arc::new(move |state, has_cov| {
                let code = match state {
                    EngineConnectionState::Starting => 0,
                    EngineConnectionState::Connected => 1,
                    EngineConnectionState::Unavailable => 2,
                };
                // SAFETY: Notifying UI thread of engine connection status change.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(status_hwnd as *mut c_void)),
                        K_WM_APP_ENGINE_STATUS_CHANGED,
                        WPARAM(code),
                        LPARAM(usize::from(has_cov) as isize),
                    );
                }
            }),
            Arc::new(move |path, reason: DirectoryErrorReason| {
                let boxed = Box::into_raw(Box::new(DirectoryErrorMsg {
                    path: path.to_owned(),
                    reason,
                }));
                // SAFETY: Posting heap-owned `DirectoryErrorMsg` to the shell window.
                if unsafe {
                    PostMessageW(
                        Some(HWND(dir_err_hwnd as *mut c_void)),
                        K_WM_APP_ENGINE_DIRECTORY_ERROR,
                        WPARAM(0),
                        LPARAM(boxed as isize),
                    )
                    .is_err()
                } {
                    // SAFETY: Reclaiming payload on post failure.
                    unsafe {
                        drop(Box::from_raw(boxed));
                    }
                }
            }),
            None,
        );

        self.sidebar.set_drives(self.drives.clone());
        self.refresh_places();
        self.this_pc_view.set_drives(self.drives.clone());

        self.apply_settings_to_views();
        self.apply_default_view_mode();
        self.recompute_layout();
        self.sync_ui_to_active_context(true);
    }

    fn wire_callbacks(&mut self) {
        let q = Arc::clone(&self.actions);
        let push = |q: &Arc<Mutex<VecDeque<ShellAction>>>, act: ShellAction| {
            if let Ok(mut guard) = q.lock() {
                guard.push_back(act);
            }
        };

        macro_rules! mk_cb {
            ($e:expr) => {{
                let qq = Arc::clone(&q);
                Some(Box::new(move || {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back($e);
                    }
                }))
            }};
        }

        self.chrome.set_callbacks(ExplorerChromeCallbacks {
            on_back: mk_cb!(ShellAction::Back),
            on_forward: mk_cb!(ShellAction::Forward),
            on_up: mk_cb!(ShellAction::Up),
            on_refresh: mk_cb!(ShellAction::Refresh),
            on_navigate_path: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    push(&qq, ShellAction::NavigatePath(p.to_owned()))
                }))
            },
            on_show_breadcrumb_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p, pt| {
                    push(&qq, ShellAction::ShowBreadcrumbMenu(p.to_owned(), pt));
                }))
            },
            on_select_tab: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |idx| push(&qq, ShellAction::SelectTab(idx))))
            },
            on_close_tab: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |idx| push(&qq, ShellAction::CloseTab(idx))))
            },
            on_new_tab: mk_cb!(ShellAction::NewTab(None)),
            on_reorder_tab: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |from, to| {
                    push(&qq, ShellAction::ReorderTab(from, to));
                }))
            },
            on_tab_context_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |idx, pt| {
                    push(&qq, ShellAction::TabContextMenu(idx, pt));
                }))
            },
            on_command: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |cmd| push(&qq, ShellAction::Command(cmd))))
            },
            on_show_new_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |pt| push(&qq, ShellAction::ShowNewMenu(pt))))
            },
            on_show_sort_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |pt| push(&qq, ShellAction::ShowSortMenu(pt))))
            },
            on_show_view_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |pt| push(&qq, ShellAction::ShowViewMenu(pt))))
            },
            on_show_more_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |pt| push(&qq, ShellAction::ShowMoreMenu(pt))))
            },
            on_toggle_inspector: mk_cb!(ShellAction::ToggleInspector),
            on_toggle_split_pane: mk_cb!(ShellAction::ToggleSplitPane),
            on_search_text_changed: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |text| {
                    push(&qq, ShellAction::SearchTextChanged(text.to_owned()));
                }))
            },
            on_search_submit: mk_cb!(ShellAction::SearchSubmit),
            on_search_focus_results: mk_cb!(ShellAction::SearchFocusResults),
            on_search_clear: mk_cb!(ShellAction::SearchClear),
            on_toggle_search_scope: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |ev| {
                    push(&qq, ShellAction::ToggleSearchScope(ev))
                }))
            },
            on_toggle_search_chip: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |cat, val| {
                    push(&qq, ShellAction::ToggleSearchChip(cat, val.to_owned()));
                }))
            },
            on_set_display_mode: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |m| push(&qq, ShellAction::SetDisplayMode(m))))
            },
            on_index_badge_click: mk_cb!(ShellAction::IndexBadgeClick),
            on_minimize: mk_cb!(ShellAction::Minimize),
            on_maximize_restore: mk_cb!(ShellAction::MaximizeRestore),
            on_close: mk_cb!(ShellAction::CloseWindow),
            on_request_repaint: mk_cb!(ShellAction::RequestRepaint),
        });

        self.sidebar.on_navigate = {
            let qq = Arc::clone(&q);
            Some(Box::new(move |item| {
                let act = match item.kind {
                    SidebarItemKind::Home => ShellAction::NavigatePath("Home".to_owned()),
                    SidebarItemKind::Gallery => ShellAction::NavigatePath("Gallery".to_owned()),
                    SidebarItemKind::ThisPc => ShellAction::NavigatePath("This PC".to_owned()),
                    SidebarItemKind::DiskMap => ShellAction::OpenDiskMap(item.path.clone()),
                    SidebarItemKind::StorageAnalysis => {
                        ShellAction::OpenStorageAnalysis(item.path.clone())
                    }
                    _ => ShellAction::NavigatePath(item.path.clone()),
                };
                if let Ok(mut guard) = qq.lock() {
                    guard.push_back(act);
                }
            }))
        };
        self.sidebar.on_open_in_new_tab = {
            let qq = Arc::clone(&q);
            Some(Box::new(move |item| {
                let storage_view = |prefix: &str| {
                    let scope = if item.path.is_empty() {
                        default_system_drive_root()
                    } else {
                        normalize_folder_path(&item.path)
                    };
                    format!("{prefix}{scope}")
                };
                let target = match item.kind {
                    SidebarItemKind::Home => "Home".to_owned(),
                    SidebarItemKind::Gallery => "Gallery".to_owned(),
                    SidebarItemKind::ThisPc => "This PC".to_owned(),
                    SidebarItemKind::DiskMap => storage_view(K_SPECIAL_DISK_MAP_PREFIX),
                    SidebarItemKind::StorageAnalysis => {
                        storage_view(K_SPECIAL_STORAGE_ANALYSIS_PREFIX)
                    }
                    _ => item.path.clone(),
                };
                if let Ok(mut guard) = qq.lock() {
                    guard.push_back(ShellAction::NewTab(Some(target)));
                }
            }))
        };
        self.sidebar.on_context_menu = {
            let qq = Arc::clone(&q);
            Some(Box::new(move |item, pt| {
                if !item.path.is_empty()
                    && let Ok(mut guard) = qq.lock()
                {
                    guard.push_back(ShellAction::PathContextMenu(item.path.clone(), pt));
                }
            }))
        };

        self.home_view.set_callbacks(HomeViewCallbacks {
            on_open_folder: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::NavigatePath(p.to_owned()));
                    }
                }))
            },
            on_open_file: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::OpenPath(p.to_owned(), false));
                    }
                }))
            },
            on_selection_changed: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |_| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::SelectionChanged);
                    }
                }))
            },
            on_context_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p, pt| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::PathContextMenu(
                            p.to_owned(),
                            ScreenPoint { x: pt.x, y: pt.y },
                        ));
                    }
                }))
            },
            on_toggle_pin: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p, pinned| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::TogglePin(p.to_owned(), pinned));
                    }
                }))
            },
            on_request_repaint: mk_cb!(ShellAction::RequestRepaint),
        });

        self.this_pc_view.set_callbacks(ThisPcViewCallbacks {
            on_open_path: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::NavigatePath(p.to_owned()));
                    }
                }))
            },
            on_open_disk_map: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |drive| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::OpenDiskMap(drive.to_owned()));
                    }
                }))
            },
            on_selection_changed: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |_| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::SelectionChanged);
                    }
                }))
            },
            on_context_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p, pt| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::PathContextMenu(
                            p.to_owned(),
                            ScreenPoint { x: pt.x, y: pt.y },
                        ));
                    }
                }))
            },
            on_request_repaint: mk_cb!(ShellAction::RequestRepaint),
        });

        self.gallery_view.set_callbacks(GalleryViewCallbacks {
            on_open_file: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::OpenPath(p.to_owned(), false));
                    }
                }))
            },
            on_selection_changed: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |_| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::SelectionChanged);
                    }
                }))
            },
            on_quick_look: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |item| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::InspectorQuickLook(item.full_path.clone()));
                    }
                }))
            },
            on_context_menu: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p, pt| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::PathContextMenu(
                            p.to_owned(),
                            ScreenPoint { x: pt.x, y: pt.y },
                        ));
                    }
                }))
            },
            on_request_repaint: mk_cb!(ShellAction::RequestRepaint),
        });

        self.inspector.callbacks = InspectorCallbacks {
            on_set_mode: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |m| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::InspectorSetMode(m));
                    }
                }))
            },
            on_close: {
                let qq = Arc::clone(&q);
                Some(Box::new(move || {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::InspectorSetMode(InspectorPaneMode::None));
                    }
                }))
            },
            on_open_item: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::OpenPath(p.to_owned(), false));
                    }
                }))
            },
            on_copy_path: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::CopyText(p.to_owned()));
                    }
                }))
            },
            on_properties: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |paths| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::InspectorProperties(paths.to_vec()));
                    }
                }))
            },
            on_open_disk_map: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::OpenDiskMap(p.to_owned()));
                    }
                }))
            },
            on_navigate_location: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::NavigatePath(p.to_owned()));
                    }
                }))
            },
            on_quick_look: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |p| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::InspectorQuickLook(p.to_owned()));
                    }
                }))
            },
            on_delete_items: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |paths| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::InspectorDelete(paths.to_vec()));
                    }
                }))
            },
            on_copy_text: {
                let qq = Arc::clone(&q);
                Some(Box::new(move |txt| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::CopyText(txt.to_owned()));
                    }
                }))
            },
        };

        let bridge_hwnd = BridgeHwnd(self.hwnd.0 as isize);
        self.disk_map.set_owner_hwnd(bridge_hwnd);
        let raw_hwnd = bridge_hwnd.0;
        self.disk_map.set_classification_wake(Arc::new(move || {
            // SAFETY: Payload-free wake; the result is collected on the UI thread. The poll
            // timer covers a failed post.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw_hwnd as *mut c_void)),
                    K_WM_APP_STORAGE_SCAN_EVENT,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }));
        self.disk_map.set_callbacks(DiskMapCallbacks {
            on_pick_drive: {
                let qq = Arc::clone(&q);
                Box::new(move |pt| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::PickStorageScope(ScreenPoint {
                            x: pt.x,
                            y: pt.y,
                        }));
                    }
                })
            },
            on_request_scan: {
                let qq = Arc::clone(&q);
                Box::new(move |scope| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::StartStorageScan(scope.to_owned()));
                    }
                })
            },
            on_cancel_scan: {
                let qq = Arc::clone(&q);
                Box::new(move || {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::CancelStorageScan);
                    }
                })
            },
            on_open_path: {
                let qq = Arc::clone(&q);
                Box::new(move |p, is_dir| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::OpenPath(p.to_owned(), is_dir));
                    }
                })
            },
            on_reveal_path: {
                let qq = Arc::clone(&q);
                Box::new(move |p, _| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::RevealPath(p.to_owned()));
                    }
                })
            },
            on_context_menu: {
                let qq = Arc::clone(&q);
                Box::new(move |p, _, pt| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::PathContextMenu(
                            p.to_owned(),
                            ScreenPoint { x: pt.x, y: pt.y },
                        ));
                    }
                })
            },
            on_selection_changed: {
                let qq = Arc::clone(&q);
                Box::new(move |_| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::SelectionChanged);
                    }
                })
            },
            on_metric_mode_changed: {
                let qq = Arc::clone(&q);
                Box::new(move |alloc| {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::StorageMetricChanged(alloc));
                    }
                })
            },
            on_request_repaint: {
                let qq = Arc::clone(&q);
                Box::new(move || {
                    if let Ok(mut guard) = qq.lock() {
                        guard.push_back(ShellAction::RequestRepaint);
                    }
                })
            },
        });

        self.storage_analysis.set_owner_hwnd(bridge_hwnd);
        self.storage_analysis
            .set_callbacks(StorageAnalysisCallbacks {
                on_pick_scope: {
                    let qq = Arc::clone(&q);
                    Box::new(move |pt| {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::PickStorageScope(ScreenPoint {
                                x: pt.x,
                                y: pt.y,
                            }));
                        }
                    })
                },
                on_request_scan: {
                    let qq = Arc::clone(&q);
                    Box::new(move |scope| {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::StartStorageScan(scope.to_owned()));
                        }
                    })
                },
                on_cancel_scan: {
                    let qq = Arc::clone(&q);
                    Box::new(move || {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::CancelStorageScan);
                        }
                    })
                },
                on_open_disk_map: {
                    let qq = Arc::clone(&q);
                    Box::new(move |p| {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::OpenDiskMap(p.to_owned()));
                        }
                    })
                },
                on_open_disk_map_extension: {
                    let qq = Arc::clone(&q);
                    Box::new(move |p, ext_id| {
                        if let Ok(mut guard) = qq.lock() {
                            guard
                                .push_back(ShellAction::OpenDiskMapExtension(p.to_owned(), ext_id));
                        }
                    })
                },
                on_open_path: {
                    let qq = Arc::clone(&q);
                    Box::new(move |p, is_dir| {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::OpenPath(p.to_owned(), is_dir));
                        }
                    })
                },
                on_reveal_path: {
                    let qq = Arc::clone(&q);
                    Box::new(move |p, _| {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::RevealPath(p.to_owned()));
                        }
                    })
                },
                on_context_menu: {
                    let qq = Arc::clone(&q);
                    Box::new(move |p, _, pt| {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::PathContextMenu(
                                p.to_owned(),
                                ScreenPoint { x: pt.x, y: pt.y },
                            ));
                        }
                    })
                },
                on_selection_changed: {
                    let qq = Arc::clone(&q);
                    Box::new(move |_| {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::SelectionChanged);
                        }
                    })
                },
                on_metric_mode_changed: {
                    let qq = Arc::clone(&q);
                    Box::new(move |alloc| {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::StorageMetricChanged(alloc));
                        }
                    })
                },
                on_request_repaint: {
                    let qq = Arc::clone(&q);
                    Box::new(move || {
                        if let Ok(mut guard) = qq.lock() {
                            guard.push_back(ShellAction::RequestRepaint);
                        }
                    })
                },
            });
    }

    fn drain_actions(&mut self) {
        loop {
            let next = self.actions.lock().ok().and_then(|mut q| q.pop_front());
            let Some(action) = next else {
                break;
            };
            self.execute_action(action);
        }
    }

    fn execute_action(&mut self, action: ShellAction) {
        match action {
            ShellAction::Back => {
                if self.workspace.go_back() {
                    self.clear_active_search();
                    self.sync_ui_to_active_context(true);
                }
            }
            ShellAction::Forward => {
                if self.workspace.go_forward() {
                    self.clear_active_search();
                    self.sync_ui_to_active_context(true);
                }
            }
            ShellAction::Up => {
                self.clear_active_search();
                let loc = location_of(self.workspace.active_context());
                let vk = location_to_view_kind(&loc);
                if vk == ExplorerViewKind::Folder {
                    // A drive or share root has an empty parent.
                    let parent = parent_navigation_path(loc.path())
                        .filter(|parent| !parent.is_empty())
                        .unwrap_or_else(|| "This PC".to_owned());
                    self.workspace.navigate_path(parent);
                } else if vk != ExplorerViewKind::Home {
                    self.workspace.navigate(NavigationLocation::home());
                }
                self.sync_ui_to_active_context(true);
            }
            ShellAction::Refresh => {
                self.refresh_drives();
                self.sync_ui_to_active_context_with_mode(true, true);
            }
            ShellAction::NavigatePath(raw) => self.navigate_to_input(&raw, true),
            ShellAction::PathLookedUp(lookup, found) => self.finish_path_lookup(&lookup, found),
            ShellAction::ShowBreadcrumbMenu(path, pt) => self.show_breadcrumb_popup(&path, pt),
            ShellAction::SelectTab(idx) => {
                self.clear_all_searches();
                if self.workspace.switch_tab(idx) {
                    self.invalidate_all_pane_async_work();
                    self.sync_ui_to_active_context(true);
                }
            }
            ShellAction::CloseTab(idx) => {
                if self.workspace.tab_count() <= 1 {
                    self.close_window();
                    return;
                }
                // Closing another tab leaves the user where the path was typed.
                let lookup = self
                    .path_lookup
                    .take_if(|_| idx != self.workspace.active_tab_index());
                self.clear_all_searches();
                self.path_lookup = lookup;
                if self.workspace.close_tab(idx) {
                    self.invalidate_all_pane_async_work();
                    self.sync_ui_to_active_context(true);
                }
            }
            ShellAction::NewTab(opt_path) => {
                self.clear_all_searches();
                match opt_path {
                    Some(p) if !p.eq_ignore_ascii_case("home") => self.workspace.open_path_tab(p),
                    _ => self.workspace.open_home_tab(),
                }
                self.invalidate_all_pane_async_work();
                self.sync_ui_to_active_context(true);
            }
            ShellAction::ReorderTab(_from, _to) => self.request_repaint(),
            ShellAction::TabContextMenu(idx, pt) => self.show_tab_context_menu(idx, pt),
            ShellAction::Command(cmd) => self.handle_chrome_command(cmd),
            ShellAction::ExecuteCommandId(cmd_id) => self.execute_command_id(&cmd_id),
            ShellAction::ShowNewMenu(pt) => self.show_new_popup_menu(pt),
            ShellAction::ShowSortMenu(pt) => self.show_sort_popup_menu(pt),
            ShellAction::ShowViewMenu(pt) => self.show_view_popup_menu(pt),
            ShellAction::ShowMoreMenu(pt) => self.show_more_popup_menu(pt),
            ShellAction::ToggleInspector => {
                self.inspector_mode = match self.inspector_mode {
                    InspectorPaneMode::None => InspectorPaneMode::Details,
                    InspectorPaneMode::Details | InspectorPaneMode::Preview => {
                        InspectorPaneMode::None
                    }
                };
                self.recompute_layout();
                self.update_inspector_selection();
                self.request_repaint();
            }
            ShellAction::ToggleSplitPane => {
                self.clear_all_searches();
                if self.workspace.is_dual_pane() {
                    self.workspace.disable_dual_pane();
                } else {
                    self.workspace.enable_dual_pane();
                }
                // Nothing kept a hidden pane up to date.
                self.panes[1].shown_location = None;
                self.focus_active_list();
                self.recompute_layout();
                self.sync_ui_to_active_context(true);
            }
            ShellAction::SearchTextChanged(text) => self.on_search_query_changed(&text),
            ShellAction::SearchSubmit => self.on_search_submit(),
            ShellAction::SearchFocusResults => {
                self.focus_active_list();
                // SAFETY: Moving focus from Search EDIT back to shell HWND.
                unsafe {
                    let _ = SetFocus(Some(self.hwnd));
                }
            }
            ShellAction::SearchClear => {
                self.chrome.set_search_text("", false);
                self.on_search_query_changed("");
                // SAFETY: Restoring focus to main window.
                unsafe {
                    let _ = SetFocus(Some(self.hwnd));
                }
            }
            ShellAction::ToggleSearchScope(everywhere) => {
                let pane_idx = self.workspace.active_pane_index().min(1);
                self.panes[pane_idx].explicit_search_scope = Some(everywhere);
                self.panes[pane_idx].search_state.scope_everywhere = everywhere;
                let q = self.chrome.search_text();
                self.on_search_query_changed(&q);
            }
            ShellAction::ToggleSearchChip(cat, value) => {
                let pane_idx = self.workspace.active_pane_index().min(1);
                let ss = &mut self.panes[pane_idx].search_state;
                match cat {
                    SearchChipCategory::Type => {
                        ss.type_chip = if ss.type_chip == value {
                            String::new()
                        } else {
                            value
                        };
                    }
                    SearchChipCategory::Date => {
                        ss.date_chip = if ss.date_chip == value {
                            String::new()
                        } else {
                            value
                        };
                    }
                    SearchChipCategory::Size => {
                        ss.size_chip = if ss.size_chip == value {
                            String::new()
                        } else {
                            value
                        };
                    }
                }
                let q = self.chrome.search_text();
                self.on_search_query_changed(&q);
            }
            ShellAction::SetDisplayMode(mode) => {
                let pane_idx = self.workspace.active_pane_index().min(1);
                self.panes[pane_idx].file_list.set_display_mode(mode);
                self.request_repaint();
            }
            ShellAction::IndexBadgeClick => self.open_settings(),
            ShellAction::Minimize => {
                // SAFETY: Minimizing main window.
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                }
            }
            ShellAction::MaximizeRestore => {
                // SAFETY: Toggling maximized/restored window state.
                unsafe {
                    let zoomed = IsZoomed(self.hwnd).as_bool();
                    let _ = ShowWindow(self.hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
                }
            }
            ShellAction::CloseWindow => self.close_window(),
            ShellAction::OpenItem(item) => {
                if item.is_directory {
                    self.clear_active_search();
                    self.workspace.navigate_path(&item.full_path);
                    self.sync_ui_to_active_context(true);
                } else {
                    let _ = QuickActions::open_with_default_application(self.hwnd, &item.full_path);
                }
            }
            ShellAction::OpenPath(path, false) if self.is_network_path(&path) => {
                self.drop_path_lookup();
                self.start_path_lookup(path, true, FoundPath::look_up_picked);
            }
            ShellAction::OpenPath(path, is_dir) => {
                if is_dir || is_directory_on_disk(&path) {
                    self.clear_active_search();
                    self.workspace.navigate_path(&path);
                    self.sync_ui_to_active_context(true);
                } else {
                    let _ = QuickActions::open_with_default_application(self.hwnd, &path);
                }
            }
            ShellAction::OpenDiskMap(scope) => self.open_disk_map(&scope, 0),
            ShellAction::OpenDiskMapExtension(scope, ext_id) => self.open_disk_map(&scope, ext_id),
            ShellAction::OpenStorageAnalysis(scope) => self.open_storage_analysis(&scope),
            ShellAction::StartStorageScan(scope) => self.start_storage_scan(&scope),
            ShellAction::CancelStorageScan => {
                self.active_storage_scan_id = self.active_storage_scan_id.wrapping_add(1).max(1);
                self.storage_scan_delivery
                    .invalidate(self.active_storage_scan_id);
                self.scanner.cancel_and_detach();
                self.stop_storage_scan_poll_timer();
                if let Some(scope) = self.active_storage_scan_scope.take() {
                    self.mark_storage_scope_incomplete(
                        &scope,
                        ff_ui_core::storage::ScanCoverageStatus::Cancelled,
                    );
                }
                self.disk_map.set_scan_progress(false, 0, 0, 0);
                self.storage_analysis.set_scan_progress(false, 0, 0, 0);
                self.follow_storage_classification();
                self.request_repaint();
            }
            ShellAction::StorageMetricChanged(alloc) => {
                self.disk_map.set_use_allocated(alloc);
                self.storage_analysis.set_use_allocated(alloc);
                self.request_repaint();
            }
            ShellAction::PickStorageScope(pt) => self.show_storage_scope_menu(pt),
            ShellAction::SelectionChanged => {
                self.update_inspector_selection();
                let prev_focus = self.uia_snapshot.focus_key();
                self.sync_uia_selection_and_focus();
                self.notify_uia_event(UiaEventKind::SelectionInvalidated);
                if self.uia_snapshot.focus_key() != prev_focus {
                    self.notify_uia_event(UiaEventKind::FocusChanged);
                }
                self.request_repaint();
            }
            ShellAction::SortChanged(field, asc) => {
                let pane_idx = self.workspace.active_pane_index().min(1);
                if self.panes[pane_idx].search_state.active {
                    self.panes[pane_idx].file_list.set_sort(field, asc);
                    let q = self.panes[pane_idx].search_state.query.clone();
                    if !q.is_empty() {
                        self.execute_pane_search(pane_idx, &q);
                        return;
                    }
                }
                self.panes[pane_idx].file_list.sort_in_place(field, asc);
                self.mark_or_refresh_uia_structure(false);
                self.notify_uia_event(UiaEventKind::StructureChanged);
                self.request_repaint();
            }
            ShellAction::StartDrag(paths) => {
                if !paths.is_empty() {
                    let mut state = 0u32;
                    // SAFETY: Querying modifier key state for drag effect.
                    unsafe {
                        if GetKeyState(VK_CONTROL.0 as i32) < 0 {
                            state |= K_MK_CONTROL as u32;
                        }
                        if GetKeyState(VK_SHIFT.0 as i32) < 0 {
                            state |= K_MK_SHIFT as u32;
                        }
                    }
                    let _ = crate::features::OleDragDrop::begin_file_drag(paths, state);
                }
            }
            ShellAction::DropFiles {
                sources,
                effect,
                destination,
            } => {
                self.sidebar.clear_drop_target();
                self.panes[0].file_list.set_drop_target_index(None);
                self.panes[1].file_list.set_drop_target_index(None);
                let dest = if destination.is_empty() {
                    self.active_directory_or_fallback()
                } else {
                    destination
                };
                if !sources.is_empty() && !dest.is_empty() && effect != 0 {
                    let kind = drop_operation_kind(effect);
                    self.file_ops.enqueue(BridgeFileOpRequest {
                        kind,
                        sources,
                        destination: dest,
                        new_name: String::new(),
                        recycle: true,
                        record_history: true,
                        clears_cut_clipboard: false,
                        cut_clipboard_sequence: 0,
                        undo_token: 0,
                        batch_rename_pairs: Vec::new(),
                    });
                }
                self.request_repaint();
            }
            ShellAction::FileContextMenu(hit_idx, pt, pane_idx) => {
                let p_idx = pane_idx.min(1);
                let paths = self.panes[p_idx].file_list.selected_paths();
                if !paths.is_empty() {
                    let _ = ShellContextMenu::show(self.hwnd, &paths, POINT { x: pt.x, y: pt.y });
                } else if hit_idx.is_none() {
                    let dir = self
                        .workspace
                        .pane_context(p_idx)
                        .map(|c| location_of(c).path().to_owned())
                        .unwrap_or_default();
                    if !dir.is_empty() {
                        let _ =
                            ShellContextMenu::show(self.hwnd, &[dir], POINT { x: pt.x, y: pt.y });
                    }
                }
            }
            ShellAction::PathContextMenu(path, pt) => {
                if !path.is_empty() {
                    let _ = ShellContextMenu::show(self.hwnd, &[path], POINT { x: pt.x, y: pt.y });
                }
            }
            ShellAction::RenameItem(item, new_name) => {
                if !new_name.is_empty() && new_name != item.name {
                    self.file_ops.enqueue(BridgeFileOpRequest {
                        kind: BridgeFileOpKind::Rename,
                        sources: vec![item.full_path],
                        destination: String::new(),
                        new_name,
                        recycle: true,
                        record_history: true,
                        clears_cut_clipboard: false,
                        cut_clipboard_sequence: 0,
                        undo_token: 0,
                        batch_rename_pairs: Vec::new(),
                    });
                }
            }
            ShellAction::TogglePin(path, pin) => {
                if pin {
                    self.workspace.add_bookmark(&path, &file_name_of(&path));
                } else if let Some(idx) = self
                    .workspace
                    .state()
                    .bookmarks
                    .iter()
                    .position(|b| windows_path_equal(&b.path, &path))
                {
                    let _ = self.workspace.remove_bookmark(idx);
                }
                self.refresh_places();
                self.save_session(SaveScope::Shared);
                self.request_repaint();
            }
            ShellAction::InspectorSetMode(mode) => {
                self.inspector_mode = mode;
                self.recompute_layout();
                self.update_inspector_selection();
                self.request_repaint();
            }
            ShellAction::InspectorProperties(paths) => {
                let target_paths = if paths.is_empty() {
                    self.active_selected_paths()
                } else {
                    paths
                };
                if let Some(first) = target_paths.first() {
                    show_shell_properties(self.hwnd, first);
                }
            }
            ShellAction::InspectorQuickLook(path) => self.open_quick_look_for_path(Some(&path)),
            ShellAction::InspectorDelete(paths) => {
                let target_paths = if paths.is_empty() {
                    self.active_selected_paths()
                } else {
                    paths
                };
                if !target_paths.is_empty() {
                    self.delete_paths(target_paths, true);
                }
            }
            ShellAction::CopyText(text) => {
                let _ = QuickActions::copy_text_to_clipboard(self.hwnd, &text);
                self.set_transient_status("Copied to clipboard");
            }
            ShellAction::RevealPath(path) => {
                let _ = QuickActions::reveal_in_explorer(self.hwnd, &path);
            }
            ShellAction::RequestRepaint => self.request_repaint(),
        }
    }

    fn cancel_pane_search_work(&mut self, pane_idx: usize) {
        let idx = pane_idx.min(1);
        let prev_req = self.panes[idx].last_search_request_id;
        if prev_req != 0 {
            self.panes[idx].last_search_request_id = 0;
            self.engine.cancel_indexed_search(prev_req);
        }
        if let Some(coord) = self.local_search.as_ref() {
            let _ = coord.cancel_pane(idx);
        } else {
            self.local_search_delivery.clear_pane(idx);
        }
        if let Some(worker) = self.folder_worker.as_ref() {
            worker.invalidate_filter(idx);
            self.panes[idx].latest_filter_req_id = worker.latest_filter_request_id(idx);
        } else {
            self.panes[idx].latest_filter_req_id =
                self.panes[idx].latest_filter_req_id.wrapping_add(1);
        }
        self.panes[idx].active_search = None;
    }

    fn clear_active_search(&mut self) {
        self.drop_path_lookup();
        if self.clear_pane_search(self.workspace.active_pane_index().min(1)) {
            self.chrome.set_search_text("", false);
            self.recompute_layout();
        }
    }

    /// Ends the searches of both panes, which all tabs share.
    fn clear_all_searches(&mut self) {
        self.drop_path_lookup();
        self.clear_pane_search(0);
        self.clear_pane_search(1);
        self.show_active_pane_search();
    }

    /// Lets the keyboard act on what the active pane shows.
    fn focus_active_list(&mut self) {
        self.focus_region =
            if self.workspace.is_dual_pane() && self.workspace.active_pane_index() == 1 {
                FocusRegion::SplitRightView
            } else {
                FocusRegion::CenterView
            };
    }

    /// Shows what belongs to the pane that has just become the active one.
    fn on_active_pane_changed(&mut self) {
        self.show_active_pane_search();
        let loc = location_of(self.workspace.active_context());
        let view = location_to_view_kind(&loc);
        let display_path = display_path_for_location(&loc);
        match view {
            // Both panes share one Disk Map and one Storage Analysis.
            ExplorerViewKind::DiskMap | ExplorerViewKind::StorageAnalysis => {
                self.sync_storage_views_for_scope(&display_path);
            }
            ExplorerViewKind::Home => self.fill_home(),
            _ => {}
        }
        self.sidebar.set_active_destination(view, &display_path);
        self.update_inspector_selection();
    }

    /// Selects a new item in the pane that shows its folder, the active one first.
    fn select_new_item(&mut self, full_path: &str) {
        let folder = parent_directory_of(full_path);
        let active = self.workspace.active_pane_index().min(1);
        let other = self.workspace.is_dual_pane().then_some(1 - active);
        for pane_idx in std::iter::once(active).chain(other) {
            if windows_path_equal(&self.pane_location_path(pane_idx), &folder) {
                self.panes[pane_idx].file_list.select_when_listed(full_path);
                return;
            }
        }
    }

    /// Makes the search box and the search strip show the search of the active pane.
    fn show_active_pane_search(&mut self) {
        let pane_idx = self.workspace.active_pane_index().min(1);
        let query = &self.panes[pane_idx].search_state.query;
        if self.chrome.search_text().trim() != query {
            self.chrome.set_search_text(query, false);
        }
        self.recompute_layout();
    }

    /// Ends the search of a pane; `false` when it had none.
    fn clear_pane_search(&mut self, pane_idx: usize) -> bool {
        let was_active = self.panes[pane_idx].search_state.active
            || !self.panes[pane_idx].search_state.query.is_empty()
            || self.panes[pane_idx].last_search_request_id != 0
            || self.panes[pane_idx].active_search.is_some();
        if !was_active {
            return false;
        }
        self.cancel_pane_search_work(pane_idx);
        // The rows are those of the search.
        self.panes[pane_idx].shown_location = None;
        self.panes[pane_idx].explicit_search_scope = None;
        self.panes[pane_idx].search_state.active = false;
        self.panes[pane_idx].search_state.searching = false;
        self.panes[pane_idx].search_state.scope_everywhere = false;
        self.panes[pane_idx].search_state.result_count = 0;
        self.panes[pane_idx].search_state.truncated = false;
        self.panes[pane_idx].search_state.query.clear();
        self.panes[pane_idx]
            .file_list
            .set_search_mode(false, "", false);
        self.panes[pane_idx].file_list.set_loading(false);
        true
    }

    /// Leaves a search on screen unless there is somewhere to go: its rows belong to it. With
    /// `may_finish_later`, a network path is looked up without holding up the window.
    fn navigate_to_input(&mut self, raw: &str, may_finish_later: bool) {
        self.drop_path_lookup();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("home") {
            self.clear_active_search();
            self.workspace.navigate(NavigationLocation::home());
            self.sync_ui_to_active_context(true);
            return;
        }
        if trimmed.eq_ignore_ascii_case("this pc") || trimmed.eq_ignore_ascii_case("computer") {
            self.clear_active_search();
            self.workspace.navigate_path("This PC");
            self.sync_ui_to_active_context(true);
            return;
        }
        if trimmed.eq_ignore_ascii_case("gallery") {
            self.clear_active_search();
            self.workspace.navigate_path("Gallery");
            self.sync_ui_to_active_context(true);
            return;
        }
        if is_shell_uri(trimmed) {
            // Shell folders such as the Recycle Bin have no disk path to list here.
            if !QuickActions::open_with_default_application(self.hwnd, trimmed) {
                self.set_transient_status(&format!("Windows could not open {trimmed}"));
            }
            return;
        }
        let parsed = parse_navigation_path_with(trimmed, expand_environment_variables);
        if parsed.path.is_empty() {
            let reason = if parsed.error.is_empty() {
                "Enter an absolute path."
            } else {
                parsed.error.as_str()
            };
            self.set_transient_status(reason);
            return;
        }
        if may_finish_later && self.is_network_path(&parsed.path) {
            self.start_path_lookup(parsed.path, false, FoundPath::look_up);
        } else {
            let found = FoundPath::look_up(&parsed.path);
            self.open_found_path(&parsed.path, found);
        }
    }

    fn open_found_path(&mut self, path: &str, found: FoundPath) {
        match found {
            FoundPath::Folder => {
                self.clear_active_search();
                self.workspace.navigate_path(path);
                self.sync_ui_to_active_context(true);
            }
            FoundPath::File => {
                let _ = QuickActions::open_with_default_application(self.hwnd, path);
            }
            FoundPath::Nothing => self.set_transient_status(&format!("Path not found: {path}")),
        }
    }

    fn is_network_path(&self, path: &str) -> bool {
        path.starts_with(r"\\")
            || self.drives.iter().any(|drive| {
                drive.is_network()
                    && path
                        .get(..2)
                        .zip(drive.root_path.get(..2))
                        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            })
    }

    fn start_path_lookup(&mut self, path: String, is_picked: bool, look_up: fn(&str) -> FoundPath) {
        let lookup = Arc::new(PathLookup {
            path,
            pane_idx: self.workspace.active_pane_index().min(1),
            from: location_of(self.workspace.active_context()),
            is_picked,
        });
        let actions = Arc::clone(&self.actions);
        let hwnd = self.hwnd.0 as usize;
        let asked = Arc::clone(&lookup);
        let started = WorkerPool::path_lookups().start("ff-path-lookup", move || {
            let found = look_up(&asked.path);
            if let Ok(mut actions) = actions.lock() {
                actions.push_back(ShellAction::PathLookedUp(asked, found));
            }
            // SAFETY: Waking the window; a window that is gone ignores it.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut c_void)),
                    K_WM_APP_SHELL_ACTION,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        if started {
            // Stays until the answer is there, so without the timer of an earlier notice.
            if !self.hwnd.0.is_null() {
                // SAFETY: Stopping a timer of the live window.
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), K_TIMER_NOTICE_CLEAR);
                }
            }
            self.transient_status = lookup.status();
            self.path_lookup = Some(lookup);
            self.request_repaint();
        } else {
            self.set_transient_status("Windows is still looking for other network locations");
        }
    }

    /// Forgets the path being looked up: the user has gone elsewhere, to another tab or search.
    fn drop_path_lookup(&mut self) {
        if let Some(lookup) = self.path_lookup.take()
            && self.transient_status == lookup.status()
        {
            self.transient_status.clear();
            self.request_repaint();
        }
    }

    /// Opens what was found, unless the user has gone elsewhere since.
    fn finish_path_lookup(&mut self, lookup: &Arc<PathLookup>, found: FoundPath) {
        // Retrying the same path from the same pane still creates a distinct request.
        let is_awaited = self
            .path_lookup
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, lookup));
        if is_awaited {
            self.drop_path_lookup();
        }
        let is_here = self.workspace.active_pane_index().min(1) == lookup.pane_idx
            && location_of(self.workspace.active_context()) == lookup.from;
        if lookup.outlives_navigation(found) || (is_awaited && is_here) {
            self.open_found_path(&lookup.path, found);
        }
    }

    /// Opens the menu that a right-click on the selection opens, or on the empty part of a list.
    fn keyboard_menu_action(&self) -> Option<ShellAction> {
        if self.focus_region == FocusRegion::Sidebar {
            return None;
        }
        if let Some(pane_idx) = self.visible_list_pane() {
            let bounds = self.active_pane_rect(pane_idx);
            let list = &self.panes[pane_idx].file_list;
            let selected = list.selected_indices();
            let item = list
                .focused_index()
                .filter(|index| selected.contains(index))
                .or_else(|| selected.first().copied());
            let rect = item.map_or(bounds, |index| list.get_item_rect(index, bounds));
            let x = (rect.left + 24.0).min(bounds.right);
            let y = ((rect.top + rect.bottom) * 0.5)
                .min(bounds.bottom)
                .max(bounds.top);
            let pt = self.screen_point_from_dip(x, y);
            Some(ShellAction::FileContextMenu(item, pt, pane_idx))
        } else if let Some(item) = self.selected_item_outside_list() {
            let bounds = self.left_pane_rect;
            let x = (bounds.left + bounds.right) * 0.5;
            let y = (bounds.top + bounds.bottom) * 0.5;
            let pt = self.screen_point_from_dip(x, y);
            Some(ShellAction::PathContextMenu(item.full_path, pt))
        } else {
            None
        }
    }

    fn screen_point_from_dip(&self, x: f32, y: f32) -> ScreenPoint {
        let scale = self.renderer.dpi_scale().max(1.0);
        let mut pt = POINT {
            x: (x * scale) as i32,
            y: (y * scale) as i32,
        };
        // SAFETY: Translating a point of the live window to screen coordinates.
        unsafe {
            let _ = ClientToScreen(self.hwnd, &mut pt);
        }
        ScreenPoint { x: pt.x, y: pt.y }
    }

    fn sync_storage_views_for_scope(&mut self, scope: &str) {
        let target = if scope.is_empty() {
            default_system_drive_root()
        } else {
            normalize_folder_path(scope)
        };
        let scope_key = target.to_lowercase();

        let bridge_drives: Vec<BridgeDriveMetadata> = self
            .drives
            .iter()
            .map(|d| BridgeDriveMetadata {
                root_path: d.root_path.clone(),
                volume_label: d.volume_label.clone(),
                file_system: d.file_system.clone(),
                drive_type: d.drive_type,
                total_bytes: d.total_bytes,
                free_bytes: d.free_bytes,
                used_bytes: d.used_bytes,
                is_ntfs: d.is_ntfs(),
                is_removable: d.is_removable(),
                is_network: d.is_network(),
                is_ready: d.space_known,
            })
            .collect();
        self.storage_analysis.set_drives(bridge_drives);

        let scope_changed = self.displayed_storage_scope != scope_key;
        self.displayed_storage_scope = scope_key.clone();
        self.disk_map.set_scope_path(&target);
        self.storage_analysis.set_scope_path(&target);

        let is_actively_scanning_this_scope = self
            .active_storage_scan_scope
            .as_deref()
            .is_some_and(|s| s == scope_key);

        if let Some(cached) = self.storage_tree_cache.get(&scope_key) {
            let needs_apply = scope_changed || self.disk_map.tree().is_none();
            if needs_apply {
                self.disk_map.set_tree(Some(Arc::clone(&cached)));
                self.storage_analysis.set_tree(Some(cached));
            }
            if !is_actively_scanning_this_scope {
                self.disk_map.set_scan_progress(false, 0, 0, 0);
                self.storage_analysis.set_scan_progress(false, 0, 0, 0);
            }
        } else if !is_actively_scanning_this_scope && scope_changed {
            self.disk_map.set_tree(None);
            self.storage_analysis.set_tree(None);
            self.disk_map.set_scan_progress(false, 0, 0, 0);
            self.storage_analysis.set_scan_progress(false, 0, 0, 0);
        }
        self.follow_storage_classification();
    }

    /// Applies a terminal scan state to every holder of `scope_key` and to nothing else (S8).
    fn mark_storage_scope_incomplete(
        &mut self,
        scope_key: &str,
        status: ff_ui_core::storage::ScanCoverageStatus,
    ) {
        let _ = self.storage_tree_cache.mark_incomplete(scope_key, status);
        if self.displayed_storage_scope == scope_key {
            self.disk_map.mark_incomplete(status);
            self.storage_analysis.mark_incomplete(status);
        }
    }

    /// Hands a finished classification of the displayed tree to every holder of that tree,
    /// and keeps the fallback timer running while one is outstanding (S9).
    fn follow_storage_classification(&mut self) {
        let _ = self.disk_map.adopt_ready_classification();
        if !self.disk_map.is_classification_pending()
            && let Some(tree) = self.disk_map.tree()
        {
            let _ = self
                .storage_tree_cache
                .adopt_revision(&self.displayed_storage_scope, tree);
            self.storage_analysis.adopt_revision(tree);
        }
        if self.disk_map.is_classification_pending() {
            self.start_storage_scan_poll_timer();
        }
    }

    fn open_disk_map(&mut self, scope: &str, ext_id: u16) {
        self.clear_active_search();
        let target = if scope.is_empty() {
            if !self.displayed_storage_scope.is_empty() {
                self.storage_analysis_scope_or_default()
            } else {
                default_system_drive_root()
            }
        } else {
            normalize_folder_path(scope)
        };
        self.workspace
            .navigate_path(format!("{K_SPECIAL_DISK_MAP_PREFIX}{target}"));
        self.sync_storage_views_for_scope(&target);
        if ext_id != 0 {
            self.disk_map.set_highlight_extension(ext_id);
        }
        self.sync_ui_to_active_context(true);
    }

    fn open_storage_analysis(&mut self, scope: &str) {
        self.clear_active_search();
        let target = if scope.is_empty() {
            if !self.displayed_storage_scope.is_empty() {
                self.storage_analysis_scope_or_default()
            } else {
                default_system_drive_root()
            }
        } else {
            normalize_folder_path(scope)
        };
        self.workspace
            .navigate_path(format!("{K_SPECIAL_STORAGE_ANALYSIS_PREFIX}{target}"));
        self.sync_storage_views_for_scope(&target);
        self.sync_ui_to_active_context(true);
    }

    fn storage_analysis_scope_or_default(&self) -> String {
        let cur = self.storage_analysis.scope_path();
        if cur.is_empty() {
            default_system_drive_root()
        } else {
            cur.to_owned()
        }
    }

    fn start_storage_scan_poll_timer(&self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: Lightweight 250ms fallback timer guarantees terminal delivery
            // recovery even if a final `PostMessageW` wake failed (U4).
            unsafe {
                let _ = SetTimer(Some(self.hwnd), K_TIMER_STORAGE_SCAN_POLL, 250, None);
            }
        }
    }

    fn stop_storage_scan_poll_timer(&self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: Stopping fallback poll timer once storage scan settles.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), K_TIMER_STORAGE_SCAN_POLL);
            }
        }
    }

    fn drain_storage_scan_delivery(&mut self) -> bool {
        let Some(update) = self.storage_scan_delivery.take_pending() else {
            return false;
        };
        if update.scan_id != self.active_storage_scan_id || !self.any_visible_pane_is_storage_view()
        {
            return false;
        }
        let is_terminal = update.terminal.is_some();
        let still_scanning = !is_terminal;
        let scope_matches = self.displayed_storage_scope == update.scope_key;
        if is_terminal {
            self.stop_storage_scan_poll_timer();
            if self.active_storage_scan_scope.as_deref() == Some(update.scope_key.as_str()) {
                self.active_storage_scan_scope = None;
            }
        }
        if let Some(tree) = update.tree {
            // The tree may still carry the rules its scan started with. The Disk Map has it
            // reclassified off this thread and shows nothing derived from the old rules (S9).
            self.storage_tree_cache
                .insert(update.scope_key.clone(), Arc::clone(&tree));
            if scope_matches {
                self.disk_map.set_scan_progress(
                    still_scanning,
                    update.files,
                    update.folders,
                    update.bytes,
                );
                self.storage_analysis.set_scan_progress(
                    still_scanning,
                    update.files,
                    update.folders,
                    update.bytes,
                );
                self.disk_map.set_tree(Some(Arc::clone(&tree)));
                self.storage_analysis.set_tree(Some(tree));
            }
        } else if scope_matches {
            self.disk_map.set_scan_progress(
                still_scanning,
                update.files,
                update.folders,
                update.bytes,
            );
            self.storage_analysis.set_scan_progress(
                still_scanning,
                update.files,
                update.folders,
                update.bytes,
            );
        }
        if matches!(
            update.terminal,
            Some(ScanTerminalState::Failed | ScanTerminalState::Cancelled)
        ) {
            let status = if update.terminal == Some(ScanTerminalState::Failed) {
                ff_ui_core::storage::ScanCoverageStatus::Failed
            } else {
                ff_ui_core::storage::ScanCoverageStatus::Cancelled
            };
            self.mark_storage_scope_incomplete(&update.scope_key, status);
        } else if update.final_tree_dropped && update.terminal == Some(ScanTerminalState::Completed)
        {
            // Final wake failed and the abandoned final tree was dropped to stay within
            // memory bounds; label any previously displayed progressive tree incomplete (U4).
            let status = ff_ui_core::storage::ScanCoverageStatus::Partial;
            self.mark_storage_scope_incomplete(&update.scope_key, status);
            if scope_matches {
                self.set_transient_status(
                    "Storage scan finished; final update could not be delivered (partial results shown).",
                );
            }
        }
        if update.terminal == Some(ScanTerminalState::Failed) && scope_matches {
            self.set_transient_status("Storage scan failed.");
        }
        self.follow_storage_classification();
        self.request_repaint();
        true
    }

    fn start_storage_scan(&mut self, scope: &str) {
        // Close old delivery and retire any prior scan off the foreground thread BEFORE
        // starting the new revision (U4, U5).
        self.active_storage_scan_id = self.active_storage_scan_id.wrapping_add(1).max(1);
        let scan_id = self.active_storage_scan_id;
        self.storage_scan_delivery.begin_scan(scan_id);
        self.scanner.cancel_and_detach();
        // Release any previously cached drive tree & view buffers BEFORE starting a new scan
        // so peak RAM never stacks two multi-hundred-MB StorageTrees simultaneously.
        self.storage_tree_cache.clear();
        self.disk_map.release_backing_buffers();
        self.storage_analysis.release_backing_buffers();
        let target = if scope.is_empty() {
            default_system_drive_root()
        } else {
            normalize_folder_path(scope)
        };
        let scope_key = target.to_lowercase();
        self.active_storage_scan_scope = Some(scope_key.clone());
        self.displayed_storage_scope = scope_key.clone();

        self.disk_map.set_scope_path(&target);
        self.storage_analysis.set_scope_path(&target);
        self.disk_map.set_tree(None);
        self.storage_analysis.set_tree(None);
        self.disk_map.set_scan_progress(true, 0, 0, 0);
        self.storage_analysis.set_scan_progress(true, 0, 0, 0);

        let loc = location_of(self.workspace.active_context());
        let vk = location_to_view_kind(&loc);
        if vk == ExplorerViewKind::DiskMap || vk == ExplorerViewKind::StorageAnalysis {
            let prefix = if vk == ExplorerViewKind::DiskMap {
                K_SPECIAL_DISK_MAP_PREFIX
            } else {
                K_SPECIAL_STORAGE_ANALYSIS_PREFIX
            };
            let desired = format!("{prefix}{target}");
            if !windows_path_equal(loc.path(), &desired) {
                self.workspace.navigate_path(desired);
            }
        }

        let hwnd_val = self.hwnd.0 as usize;
        let delivery = Arc::clone(&self.storage_scan_delivery);
        let scan_opts = ScanOptions {
            use_allocated_for_order: self.storage_analysis.use_allocated(),
            ..ScanOptions::default()
        };
        let started = self.scanner.start_scan_events_with_categories(
            &target,
            Some(Box::new(move |event| {
                let _ = delivery.publish(scan_id, &scope_key, event, || {
                    // SAFETY: Posting wake-only notification (`LPARAM(0)`) to main window;
                    // coalesced payload lives in `StorageScanDeliverySlot`.
                    unsafe {
                        PostMessageW(
                            Some(HWND(hwnd_val as *mut c_void)),
                            K_WM_APP_STORAGE_SCAN_EVENT,
                            WPARAM(0),
                            LPARAM(0),
                        )
                        .is_ok()
                    }
                });
            })),
            scan_opts,
            Some(Arc::clone(&self.committed_category_ruleset)),
        );
        if started {
            self.start_storage_scan_poll_timer();
        } else {
            self.stop_storage_scan_poll_timer();
            self.active_storage_scan_id = self.active_storage_scan_id.wrapping_add(1).max(1);
            self.active_storage_scan_scope = None;
            self.storage_scan_delivery
                .invalidate(self.active_storage_scan_id);
            self.disk_map.set_scan_progress(false, 0, 0, 0);
            self.storage_analysis.set_scan_progress(false, 0, 0, 0);
            self.set_transient_status("Could not start storage scan.");
            self.request_repaint();
        }
    }

    fn any_visible_pane_is_storage_view(&self) -> bool {
        let pane_count = if self.workspace.is_dual_pane() { 2 } else { 1 };
        for pane_idx in 0..pane_count {
            if let Some(ctx) = self.workspace.pane_context(pane_idx) {
                let vk = location_to_view_kind(&location_of(ctx));
                if vk == ExplorerViewKind::DiskMap || vk == ExplorerViewKind::StorageAnalysis {
                    return true;
                }
            }
        }
        false
    }

    /// Evicts cached `StorageTree` snapshots and releases heavy treemap/pixel/leaderboard
    /// buffers once neither visible pane is showing Disk Map or Storage Analysis.
    fn release_inactive_storage_resources(&mut self) {
        if self.any_visible_pane_is_storage_view() {
            return;
        }
        if self.active_storage_scan_scope.is_some() {
            self.active_storage_scan_id = self.active_storage_scan_id.wrapping_add(1).max(1);
            self.active_storage_scan_scope = None;
            self.storage_scan_delivery
                .invalidate(self.active_storage_scan_id);
            self.stop_storage_scan_poll_timer();
            self.scanner.cancel_and_detach();
        }
        if !self.storage_tree_cache.is_empty()
            || self.disk_map.tree().is_some()
            || self.storage_analysis.tree().is_some()
            || !self.displayed_storage_scope.is_empty()
        {
            self.storage_tree_cache.clear();
            self.displayed_storage_scope.clear();
            self.disk_map.release_backing_buffers();
            self.storage_analysis.release_backing_buffers();
        }
    }

    fn invalidate_pane_async_work(&mut self, pane_idx: usize) {
        let idx = pane_idx.min(1);
        self.panes[idx].pane_epoch = self.panes[idx].pane_epoch.wrapping_add(1).max(1);
        self.panes[idx].shown_location = None;
        self.cancel_pane_search_work(idx);
        if let Some(worker) = self.folder_worker.as_ref() {
            worker.invalidate_pane(idx);
            self.panes[idx].latest_load_req_id = worker.latest_load_request_id(idx);
            self.panes[idx].latest_filter_req_id = worker.latest_filter_request_id(idx);
        } else {
            self.panes[idx].latest_load_req_id = self.panes[idx].latest_load_req_id.wrapping_add(1);
            self.panes[idx].latest_filter_req_id =
                self.panes[idx].latest_filter_req_id.wrapping_add(1);
        }
    }

    fn invalidate_all_pane_async_work(&mut self) {
        self.invalidate_pane_async_work(0);
        self.invalidate_pane_async_work(1);
    }

    fn sync_ui_to_active_context(&mut self, load_directory: bool) {
        self.sync_ui_to_active_context_with_mode(load_directory, false);
    }

    fn sync_ui_to_active_context_with_mode(
        &mut self,
        load_directory: bool,
        preserve_interaction: bool,
    ) {
        let pane_count = if self.workspace.is_dual_pane() { 2 } else { 1 };
        let active_pane = self.workspace.active_pane_index().min(1);
        let active_pane_shows_storage = matches!(
            location_to_view_kind(&location_of(self.workspace.active_context())),
            ExplorerViewKind::DiskMap | ExplorerViewKind::StorageAnalysis
        );
        for pane_idx in 0..pane_count {
            let Some(ctx) = self.workspace.pane_context(pane_idx).cloned() else {
                continue;
            };
            let loc = location_of(&ctx);
            let vk = location_to_view_kind(&loc);
            // Going somewhere in one pane leaves the search, selection and scroll position of
            // the other one alone.
            if !preserve_interaction
                && pane_idx != active_pane
                && self.panes[pane_idx].shown_location.as_ref() == Some(&loc)
            {
                if vk == ExplorerViewKind::Folder {
                    // The engine watches a limited number of folders and drops the one asked
                    // for longest ago.
                    self.engine
                        .request_directory(&normalize_folder_path(loc.path()));
                }
                continue;
            }
            if preserve_interaction && self.panes[pane_idx].search_state.active {
                let query = self.panes[pane_idx].search_state.query.clone();
                // An answer that was still coming in has no complete rows to hold on to.
                let rows = match &self.panes[pane_idx].active_search {
                    Some(ctx)
                        if self.panes[pane_idx].search_state.searching
                            && ctx.rows != SearchRows::Hold =>
                    {
                        SearchRows::Extend
                    }
                    _ => SearchRows::Hold,
                };
                self.start_pane_search(pane_idx, &query, rows);
                continue;
            }
            if vk != ExplorerViewKind::Folder && !self.panes[pane_idx].search_state.active {
                self.empty_hidden_file_list(pane_idx, vk);
            }
            match vk {
                ExplorerViewKind::Folder => {
                    if load_directory {
                        let path = loc.path().to_owned();
                        self.load_directory_into_pane(pane_idx, &path, preserve_interaction);
                    }
                }
                ExplorerViewKind::Home => {
                    self.invalidate_pane_async_work(pane_idx);
                    self.fill_home();
                }
                ExplorerViewKind::ThisPc => {
                    self.invalidate_pane_async_work(pane_idx);
                    self.this_pc_view.refresh_drives();
                }
                ExplorerViewKind::Gallery => {
                    self.invalidate_pane_async_work(pane_idx);
                    self.gallery_view.start_refresh();
                }
                ExplorerViewKind::DiskMap | ExplorerViewKind::StorageAnalysis => {
                    self.invalidate_pane_async_work(pane_idx);
                    // Both panes share these views, which show the place of the active one.
                    if pane_idx == active_pane || !active_pane_shows_storage {
                        self.sync_storage_views_for_scope(&display_path_for_location(&loc));
                    }
                }
                ExplorerViewKind::Search => {}
            }
            if load_directory || vk != ExplorerViewKind::Folder {
                self.panes[pane_idx].shown_location = Some(loc);
            }
        }
        self.release_inactive_storage_resources();

        let active_loc = location_of(self.workspace.active_context());
        let view_kind = location_to_view_kind(&active_loc);
        let display_p = display_path_for_location(&active_loc);
        self.sidebar.set_active_destination(view_kind, &display_p);
        self.update_inspector_selection();
        self.mark_or_refresh_uia_structure(true);
        self.notify_uia_event(UiaEventKind::StructureChanged);
        self.request_repaint();
    }

    /// Drops the rows of a pane that shows something else, so nothing can act on them.
    fn empty_hidden_file_list(&mut self, pane_idx: usize, view: ExplorerViewKind) {
        let (title, _) = folder_summary_of(view, "", false);
        let pane = &mut self.panes[pane_idx];
        pane.current_loaded_path.clear();
        pane.current_dir_identity = None;
        pane.current_dir_from_snapshot = false;
        pane.last_dir_signature = None;
        pane.cached_listing = None;
        pane.directory_status = DirectoryEnumerationStatus::Success;
        pane.is_partial_fallback = false;
        pane.file_list.set_loading(false);
        pane.file_list.set_empty_state(&title, "");
        pane.file_list
            .replace_items(Vec::new(), ListReplaceMode::Navigation);
    }

    fn effective_active_view_kind(&self) -> ExplorerViewKind {
        let pane_idx = self.workspace.active_pane_index().min(1);
        if self.panes[pane_idx].search_state.active {
            ExplorerViewKind::Search
        } else {
            let loc = location_of(self.workspace.active_context());
            location_to_view_kind(&loc)
        }
    }

    fn refresh_pane_from_snapshot(
        &mut self,
        pane_idx: usize,
        path: &str,
    ) -> Option<ListRefreshOutcome> {
        let norm = normalize_folder_path(path);
        if norm.is_empty() || self.panes[pane_idx].search_state.active {
            return None;
        }
        let show_hidden = self.settings.show_hidden_files;
        let show_ext = true;
        let snap = self.engine.read_snapshot_cached()?;
        let dir = snap.find_directory(&norm)?;
        if !self.engine_listing_is_final(dir.status) {
            // Unless the disk has already turned out to be no more readable.
            let pane = &self.panes[pane_idx];
            if pane.current_dir_from_snapshot
                || pane.directory_status == DirectoryEnumerationStatus::Success
            {
                self.apply_directory_error_to_pane(
                    pane_idx,
                    DirectoryErrorReason::EnumerationFailed,
                );
            }
            return None;
        }
        self.panes[pane_idx].current_dir_from_snapshot = true;
        self.panes[pane_idx].cached_listing = Some(FolderListingSource::Snapshot {
            snapshot: Arc::clone(&snap),
            path: norm.clone(),
        });
        let next_identity =
            if dir.status == DirectoryEnumerationStatus::Success && dir.volume_row_id != 0 {
                Some((
                    dir.volume_row_id,
                    dir.directory_id_low,
                    dir.directory_id_high,
                ))
            } else {
                None
            };
        // The engine has the listing again, so a disk read that is still going on is dropped.
        let was_loading = self.panes[pane_idx].file_list.is_loading();
        self.panes[pane_idx].file_list.set_loading(false);
        let identity_changed = self.panes[pane_idx].current_dir_identity != next_identity;
        self.panes[pane_idx].current_dir_identity = next_identity;

        let outcome = refresh_file_list_from_snapshot_if_changed(
            &mut self.panes[pane_idx].file_list,
            &mut self.panes[pane_idx].last_dir_signature,
            &mut self.panes[pane_idx].directory_status,
            &mut self.panes[pane_idx].is_partial_fallback,
            &norm,
            dir,
            show_ext,
            show_hidden,
        );
        if outcome.is_some() {
            return outcome;
        }
        if identity_changed || was_loading {
            return Some(ListRefreshOutcome::default());
        }
        None
    }

    fn load_directory_into_pane(
        &mut self,
        pane_idx: usize,
        path: &str,
        preserve_interaction: bool,
    ) {
        let norm = normalize_folder_path(path);
        if norm.is_empty() {
            return;
        }
        let same_path = windows_path_equal(&self.panes[pane_idx].current_loaded_path, &norm);
        let same_folder_refresh = preserve_interaction && same_path;
        if !same_folder_refresh {
            self.invalidate_pane_async_work(pane_idx);
            self.panes[pane_idx].explicit_search_scope = None;
            self.panes[pane_idx].last_dir_signature = None;
            self.panes[pane_idx].cached_listing = None;
        }
        self.panes[pane_idx].current_loaded_path = norm.clone();
        self.panes[pane_idx].current_dir_identity = None;
        self.panes[pane_idx].current_dir_from_snapshot = false;
        self.panes[pane_idx].search_state.active = false;
        self.panes[pane_idx].search_state.query.clear();
        self.panes[pane_idx]
            .file_list
            .set_search_mode(false, "", false);
        if !same_folder_refresh {
            self.panes[pane_idx].file_list.set_empty_state("", "");
        }

        let show_hidden = self.settings.show_hidden_files;
        let show_ext = true;
        if let Some(snap) = self.engine.read_snapshot_cached()
            && let Some(dir) = snap.find_directory(&norm)
            && self.engine_listing_is_final(dir.status)
        {
            self.panes[pane_idx].current_dir_from_snapshot = true;
            self.panes[pane_idx].cached_listing = Some(FolderListingSource::Snapshot {
                snapshot: Arc::clone(&snap),
                path: norm.clone(),
            });
            if dir.status == DirectoryEnumerationStatus::Success && dir.volume_row_id != 0 {
                self.panes[pane_idx].current_dir_identity = Some((
                    dir.volume_row_id,
                    dir.directory_id_low,
                    dir.directory_id_high,
                ));
            }
            self.panes[pane_idx].file_list.set_loading(false);
            if same_folder_refresh {
                let _ = refresh_file_list_from_snapshot_if_changed(
                    &mut self.panes[pane_idx].file_list,
                    &mut self.panes[pane_idx].last_dir_signature,
                    &mut self.panes[pane_idx].directory_status,
                    &mut self.panes[pane_idx].is_partial_fallback,
                    &norm,
                    dir,
                    show_ext,
                    show_hidden,
                );
            } else {
                let sig = compute_directory_render_signature(&norm, dir, show_ext, show_hidden);
                self.panes[pane_idx].last_dir_signature = Some(sig);
                self.apply_snapshot_directory(
                    pane_idx,
                    &norm,
                    dir,
                    show_ext,
                    show_hidden,
                    ListReplaceMode::Navigation,
                );
            }
        } else {
            // Cold / disconnected cache miss: NEVER enumerate synchronously on the UI thread (R2).
            if !same_folder_refresh {
                self.panes[pane_idx]
                    .file_list
                    .replace_items(Vec::new(), ListReplaceMode::Navigation);
            }
            self.panes[pane_idx].file_list.set_loading(true);
            self.submit_folder_load(pane_idx, &norm, same_folder_refresh, None);
        }

        self.engine.request_directory(&norm);
        self.panes[pane_idx].shown_location = self
            .workspace
            .pane_context(pane_idx)
            .map(location_of)
            .filter(|loc| windows_path_equal(&normalize_folder_path(loc.path()), &norm));
    }

    /// Tells a newly started engine which folders are on screen. It knows only those it was
    /// asked for, and would neither watch the others nor send their listings.
    fn request_visible_folders(&self) {
        let pane_count = if self.workspace.is_dual_pane() { 2 } else { 1 };
        for ctx in (0..pane_count).filter_map(|idx| self.workspace.pane_context(idx)) {
            let loc = location_of(ctx);
            if location_to_view_kind(&loc) == ExplorerViewKind::Folder {
                self.engine
                    .request_directory(&normalize_folder_path(loc.path()));
            }
        }
    }

    fn pane_sort_order(&self, pane_idx: usize) -> ListSortOrder {
        ListSortOrder {
            folders_first: self.settings.folders_first,
            natural_sort: self.settings.natural_sort,
            ..self.panes[pane_idx].file_list.sort_order()
        }
    }

    /// Prepares a folder listing off the UI thread, reading it from disk unless `listing`
    /// already holds it.
    fn submit_folder_load(
        &mut self,
        pane_idx: usize,
        path: &str,
        preserve_interaction: bool,
        listing: Option<Arc<SnapshotDirectory>>,
    ) {
        let request = FolderLoadRequest {
            pane_idx,
            pane_epoch: self.panes[pane_idx].pane_epoch,
            path: path.to_owned(),
            preserve_interaction,
            show_ext: true,
            show_hidden: self.settings.show_hidden_files,
            order: self.pane_sort_order(pane_idx),
            listing,
        };
        if let Some(worker) = self.folder_worker.as_ref() {
            self.panes[pane_idx].latest_load_req_id = worker.submit_load(request);
            self.sync_worker_delivery_poll_timer();
        }
    }

    fn submit_folder_filter(&mut self, request: FolderFilterRequest) {
        let pane_idx = request.pane_idx;
        if let Some(worker) = self.folder_worker.as_ref() {
            self.panes[pane_idx].latest_filter_req_id = worker.submit_filter(request);
            self.sync_worker_delivery_poll_timer();
        }
    }

    /// Applies the pane's settled folder load and filter, if any. Safe to call repeatedly:
    /// each outcome is handed out once, whether a wake message or the poll asks for it.
    fn drain_folder_delivery(&mut self, pane_idx: usize) {
        let idx = pane_idx.min(1);
        let Some(worker) = self.folder_worker.as_ref() else {
            return;
        };
        let load = worker.take_load(idx);
        let filter = worker.take_filter(idx);
        let mut changed = false;
        let reread_again = load.is_some() && self.panes[idx].reread_req_id.take().is_some() && {
            std::mem::take(&mut self.panes[idx].reread_again)
        };
        match load {
            Some(FolderOutcome::Ready(result)) => changed |= self.apply_folder_load(idx, result),
            Some(FolderOutcome::Failed) => changed |= self.apply_folder_load_failure(idx),
            None => {}
        }
        if reread_again {
            self.reread_folder_the_engine_cannot_show(idx, DirectoryErrorReason::PublishFailed);
        }
        match filter {
            Some(FolderOutcome::Ready(result)) => {
                changed |= self.apply_folder_filter(idx, result);
            }
            // The indexed search behind the same query still completes the page.
            Some(FolderOutcome::Failed) if self.panes[idx].search_state.searching => {
                self.set_transient_status(
                    "The quick folder filter could not run. Edit the search to try again.",
                );
            }
            Some(FolderOutcome::Failed) | None => {}
        }
        if changed {
            self.update_inspector_selection();
            self.mark_or_refresh_uia_structure(false);
            self.notify_uia_event(UiaEventKind::StructureChanged);
            self.request_repaint();
        }
    }

    fn pane_awaits_folder_load(&self, idx: usize) -> bool {
        let pane = &self.panes[idx];
        !pane.search_state.active
            && !pane.current_dir_from_snapshot
            && self
                .workspace
                .pane_context(idx)
                .map(location_of)
                .is_some_and(|loc| {
                    location_to_view_kind(&loc) == ExplorerViewKind::Folder
                        && windows_path_equal(
                            &normalize_folder_path(loc.path()),
                            &pane.current_loaded_path,
                        )
                })
    }

    fn apply_folder_load(&mut self, idx: usize, result: FolderLoadResult) -> bool {
        let request = &result.request;
        if request.pane_epoch != self.panes[idx].pane_epoch
            || result.request_id != self.panes[idx].latest_load_req_id
            || !windows_path_equal(&self.panes[idx].current_loaded_path, &request.path)
            || !self.pane_awaits_folder_load(idx)
        {
            return false;
        }
        let Some(dir) = result.directory else {
            return self.apply_folder_load_failure(idx);
        };
        if request.order != self.pane_sort_order(idx)
            || request.show_hidden != self.settings.show_hidden_files
        {
            // The rows were prepared under settings that no longer apply. Prepare the same
            // listing again instead of sorting it here (R7).
            let path = result.request.path;
            self.submit_folder_load(idx, &path, result.request.preserve_interaction, Some(dir));
            return false;
        }

        let pane = &mut self.panes[idx];
        pane.file_list.set_loading(false);
        pane.last_dir_signature = result.signature;
        pane.directory_status = dir.status;
        pane.is_partial_fallback = dir.status != DirectoryEnumerationStatus::Success;
        if dir.status == DirectoryEnumerationStatus::Success {
            pane.file_list.set_empty_state("", "");
            pane.cached_listing = Some(FolderListingSource::Local(dir));
            let mode = if result.request.preserve_interaction {
                ListReplaceMode::SameFolderRefresh
            } else {
                ListReplaceMode::Navigation
            };
            let _ = pane.file_list.replace_items(result.items, mode);
        } else {
            apply_terminal_directory_error(&mut pane.file_list, dir.status);
            pane.cached_listing = None;
        }
        true
    }

    /// The folder could not be read by any worker: leave the loading state and offer a
    /// retry. Rows that are already on screen stay.
    fn apply_folder_load_failure(&mut self, idx: usize) -> bool {
        if !self.pane_awaits_folder_load(idx) {
            return false;
        }
        let pane = &mut self.panes[idx];
        pane.file_list.set_loading(false);
        pane.last_dir_signature = None;
        if pane.file_list.items().is_empty() {
            pane.directory_status = DirectoryEnumerationStatus::IoError;
            pane.is_partial_fallback = true;
            pane.cached_listing = None;
            apply_terminal_directory_error(
                &mut pane.file_list,
                DirectoryEnumerationStatus::IoError,
            );
        } else {
            self.set_transient_status("This folder could not be refreshed.");
        }
        true
    }

    fn apply_folder_filter(&mut self, idx: usize, result: FolderFilterResult) -> bool {
        let pane = &self.panes[idx];
        if result.request.pane_epoch != pane.pane_epoch
            || result.request_id != pane.latest_filter_req_id
            || !pane.search_state.active
            || !pane.search_state.searching
            || pane.search_state.query != result.request.trimmed_query
        {
            return false;
        }
        let order = self.pane_sort_order(idx);
        let show_hidden = self.settings.show_hidden_files;
        let source = self.current_listing_source(idx, &result.request.path);
        let same_source = source
            .as_ref()
            .is_some_and(|source| source.is_same_listing(&result.request.source));
        let settings_changed =
            result.request.order != order || result.request.show_hidden != show_hidden;
        if settings_changed || (!same_source && !result.request.source_refreshed) {
            // Without a listing the folder is gone and the indexed search has the last word.
            if let Some(source) = source {
                self.submit_folder_filter(FolderFilterRequest {
                    source,
                    order,
                    show_hidden,
                    source_refreshed: true,
                    ..result.request
                });
            }
            return false;
        }
        let keep = self.panes[idx]
            .active_search
            .as_ref()
            .is_some_and(|ctx| ctx.rows.keeps_interaction());
        self.panes[idx].search_state.result_count = result.items.len();
        self.panes[idx].file_list.set_items(result.items, keep);
        self.panes[idx].search_rows_are_new = true;
        true
    }

    /// The newest complete listing known for `norm`, which must be the pane's folder.
    fn current_listing_source(&self, pane_idx: usize, norm: &str) -> Option<FolderListingSource> {
        self.engine
            .read_snapshot_cached()
            .filter(|snap| {
                snap.find_directory(norm)
                    .is_some_and(|dir| self.engine_listing_is_final(dir.status))
            })
            .map(|snap| FolderListingSource::Snapshot {
                snapshot: snap,
                path: norm.to_owned(),
            })
            .or_else(|| {
                windows_path_equal(&self.panes[pane_idx].current_loaded_path, norm)
                    .then(|| self.panes[pane_idx].cached_listing.clone())
                    .flatten()
            })
    }

    fn dispatch_folder_aggregate_request(&mut self, target: FolderAggregateTarget) {
        let hwnd_val = self.hwnd.0 as usize;
        let pane_idx = target.pane_idx;
        let vol_id = target.volume_row_id;
        let frn_lo = target.frn_low;
        let frn_hi = target.frn_high;
        let target_cb = target;
        let req_id = self.engine.request_folder_aggregate(
            vol_id,
            frn_lo,
            frn_hi,
            Box::new(move |delivery| {
                let msg = FolderAggregateResultMsg {
                    target: target_cb,
                    delivery,
                };
                let boxed = Box::into_raw(Box::new(msg));
                // SAFETY: Posting heap-owned aggregate response to shell window.
                if unsafe {
                    PostMessageW(
                        Some(HWND(hwnd_val as *mut c_void)),
                        K_WM_APP_ENGINE_FOLDER_AGGREGATE,
                        WPARAM(pane_idx),
                        LPARAM(boxed as isize),
                    )
                    .is_err()
                } {
                    // SAFETY: Reclaiming payload on post failure.
                    unsafe {
                        drop(Box::from_raw(boxed));
                    }
                }
            }),
        );
        self.aggregate_tracker.bind_request_id(req_id);
    }

    fn apply_snapshot_directory(
        &mut self,
        pane_idx: usize,
        dir_path: &str,
        dir: &SnapshotDirectory,
        show_ext: bool,
        show_hidden: bool,
        mode: ListReplaceMode,
    ) {
        let status = apply_directory_snapshot_to_file_list_with_mode(
            &mut self.panes[pane_idx].file_list,
            dir_path,
            dir,
            show_ext,
            show_hidden,
            mode,
        );
        self.panes[pane_idx].directory_status = status;
        self.panes[pane_idx].is_partial_fallback = status != DirectoryEnumerationStatus::Success;
    }

    /// The engine reports a folder that it cannot publish each time the folder changes. If the disk
    /// has been read in its place, that listing is out of date now.
    fn reread_folder_the_engine_cannot_show(&mut self, idx: usize, reason: DirectoryErrorReason) {
        let pane = &self.panes[idx];
        if self.folder_worker.is_some()
            && matches!(
                reason,
                DirectoryErrorReason::PublishFailed | DirectoryErrorReason::EnumerationFailed
            )
            && matches!(pane.cached_listing, Some(FolderListingSource::Local(_)))
            && !pane.file_list.is_loading()
            && self.pane_awaits_folder_load(idx)
        {
            // Starting over each time would never finish in a large folder that is written to.
            if pane.reread_req_id == Some(pane.latest_load_req_id) {
                self.panes[idx].reread_again = true;
                return;
            }
            let path = pane.current_loaded_path.clone();
            self.submit_folder_load(idx, &path, true, None);
            self.panes[idx].reread_req_id = Some(self.panes[idx].latest_load_req_id);
            self.panes[idx].reread_again = false;
        }
    }

    /// The engine publishes an empty listing for a folder that it could not read or publish. That
    /// does not say that the folder is unreadable, so the disk is asked, if there is a worker to.
    fn engine_listing_is_final(&self, status: DirectoryEnumerationStatus) -> bool {
        status != DirectoryEnumerationStatus::IoError || self.folder_worker.is_none()
    }

    fn apply_directory_error_to_pane(&mut self, pane_idx: usize, reason: DirectoryErrorReason) {
        // Neither reason says that the folder is unreadable; the disk itself decides that.
        if matches!(
            reason,
            DirectoryErrorReason::PublishFailed | DirectoryErrorReason::EnumerationFailed
        ) && self.folder_worker.is_some()
        {
            let pane = &mut self.panes[pane_idx];
            let has_disk_listing =
                matches!(pane.cached_listing, Some(FolderListingSource::Local(_)));
            if !has_disk_listing && !pane.file_list.is_loading() {
                pane.current_dir_from_snapshot = false;
                pane.file_list.set_loading(true);
                let path = pane.current_loaded_path.clone();
                self.submit_folder_load(pane_idx, &path, true, None);
            }
            return;
        }
        let status = directory_error_reason_to_status(reason);
        apply_terminal_directory_error(&mut self.panes[pane_idx].file_list, status);
        self.panes[pane_idx].directory_status = status;
        self.panes[pane_idx].is_partial_fallback = true;
        self.panes[pane_idx].last_dir_signature = None;
        self.panes[pane_idx].cached_listing = None;
    }

    fn on_search_query_changed(&mut self, query: &str) {
        if !query.trim().is_empty() {
            self.drop_path_lookup();
        }
        let pane_idx = self.workspace.active_pane_index().min(1);
        self.execute_pane_search(pane_idx, query);
    }

    fn execute_pane_search(&mut self, pane_idx: usize, query: &str) {
        self.start_pane_search(pane_idx, query, SearchRows::Replace);
    }

    fn start_pane_search(&mut self, pane_idx: usize, query: &str, rows: SearchRows) {
        let pane_idx = pane_idx.min(1);
        let trimmed = query.trim().to_owned();
        if trimmed.is_empty() {
            self.cancel_pane_search_work(pane_idx);
            self.panes[pane_idx].explicit_search_scope = None;
            self.panes[pane_idx].search_state.active = false;
            self.panes[pane_idx].search_state.searching = false;
            self.panes[pane_idx].search_state.result_count = 0;
            self.panes[pane_idx].search_state.truncated = false;
            self.panes[pane_idx].search_state.query.clear();
            self.panes[pane_idx].file_list.set_loading(false);
            let loc = self
                .workspace
                .pane_context(pane_idx)
                .map(location_of)
                .unwrap_or_else(|| location_of(self.workspace.active_context()));
            if location_to_view_kind(&loc) == ExplorerViewKind::Folder && !loc.path().is_empty() {
                self.load_directory_into_pane(pane_idx, loc.path(), false);
            } else {
                self.panes[pane_idx].file_list.set_items(Vec::new(), false);
            }
            self.recompute_layout();
            self.request_repaint();
            return;
        }

        // Capture originating pane context (NEVER assume focus stays on this pane) (Q1).
        let loc = self
            .workspace
            .pane_context(pane_idx)
            .map(location_of)
            .unwrap_or_else(|| location_of(self.workspace.active_context()));
        let in_folder =
            location_to_view_kind(&loc) == ExplorerViewKind::Folder && !loc.path().is_empty();
        let resolved_scope = resolve_search_scope(
            &self.settings.default_search_scope,
            self.panes[pane_idx].explicit_search_scope,
            in_folder,
            loc.path(),
        );
        let everywhere = resolved_scope.everywhere;
        self.panes[pane_idx].search_state.scope_everywhere = everywhere;
        self.panes[pane_idx].search_state.active = true;
        self.panes[pane_idx].search_state.searching = true;
        self.panes[pane_idx].search_state.query = trimmed.clone();

        let scope_path = resolved_scope.scope_path;
        self.panes[pane_idx]
            .file_list
            .set_search_mode(true, &trimmed, everywhere);
        let (headline, action) = search_empty_state(&trimmed, everywhere);
        self.panes[pane_idx]
            .file_list
            .set_empty_state(&headline, action);
        self.panes[pane_idx].file_list.set_loading(true);

        let mut chip_clauses = Vec::new();
        let ss = &self.panes[pane_idx].search_state;
        if !ss.type_chip.is_empty() {
            let filter_tok = match ss.type_chip.as_str() {
                "folders" => "is:folder",
                "images" => "kind:image",
                "videos" => "kind:video",
                "docs" => "kind:document",
                "code" => "kind:code",
                "archives" => "kind:archive",
                other => other,
            };
            chip_clauses.push(filter_tok.to_owned());
        }
        if !ss.size_chip.is_empty() {
            chip_clauses.push(format!("size:{}", ss.size_chip));
        }
        if !ss.date_chip.is_empty() {
            chip_clauses.push(format!("modified:{}", ss.date_chip));
        }
        let chip_clauses: Vec<&str> = chip_clauses.iter().map(String::as_str).collect();
        let effective_query =
            append_required_clauses(&trimmed, &chip_clauses, FilterRegistry::with_defaults());

        // Cancel ONLY this pane's prior engine and local search work (Q1).
        self.cancel_pane_search_work(pane_idx);
        self.panes[pane_idx].search_started_at = Instant::now();
        self.panes[pane_idx].search_rows_are_new = false;
        if rows == SearchRows::Replace {
            self.panes[pane_idx].replacements_before_query =
                Some(self.panes[pane_idx].file_list.replacement_count());
        }

        let show_hidden = self.settings.show_hidden_files;
        let sort_field = self.panes[pane_idx].file_list.sort_field();
        let sort_asc = self.panes[pane_idx].file_list.sort_ascending();
        let (wire_sort, wire_desc, sort_supported_by_engine) =
            map_explorer_sort_to_wire(sort_field, sort_asc);
        let used_hidden_filter_clause = !show_hidden;
        let engine_query = if used_hidden_filter_clause {
            append_required_clauses(
                &effective_query,
                &["-is:hidden"],
                FilterRegistry::with_defaults(),
            )
        } else {
            effective_query.clone()
        };

        // Instant borrowed in-memory filter of the current folder without cloning the
        // directory or constructing rejected display rows; large folders offload to the
        // bounded latest-request filter worker so typing never stalls (R2).
        if resolved_scope.instant_current_folder_filter {
            let norm = normalize_folder_path(loc.path());
            let source_opt = self.current_listing_source(pane_idx, &norm);

            if let Some(source) = source_opt {
                if source.entry_count() <= K_ASYNC_FOLDER_FILTER_THRESHOLD {
                    if let Some(worker) = self.folder_worker.as_ref() {
                        worker.invalidate_filter(pane_idx);
                        self.panes[pane_idx].latest_filter_req_id =
                            worker.latest_filter_request_id(pane_idx);
                    }
                    if let Some(dir) = source.directory()
                        && let Some((instant, _stats)) = filter_directory_borrowed(
                            dir,
                            &norm,
                            &effective_query,
                            true,
                            show_hidden,
                            self.pane_sort_order(pane_idx),
                            &|| false,
                        )
                    {
                        self.panes[pane_idx].search_state.result_count = instant.len();
                        self.panes[pane_idx]
                            .file_list
                            .set_items(instant, rows.keeps_interaction());
                        self.panes[pane_idx].search_rows_are_new = true;
                    }
                } else {
                    self.submit_folder_filter(FolderFilterRequest {
                        pane_idx,
                        pane_epoch: self.panes[pane_idx].pane_epoch,
                        path: norm,
                        source,
                        source_refreshed: false,
                        effective_query: effective_query.clone(),
                        trimmed_query: trimmed.clone(),
                        show_ext: true,
                        show_hidden,
                        order: self.pane_sort_order(pane_idx),
                    });
                }
            } else {
                if let Some(worker) = self.folder_worker.as_ref() {
                    worker.invalidate_filter(pane_idx);
                    self.panes[pane_idx].latest_filter_req_id =
                        worker.latest_filter_request_id(pane_idx);
                }
                if rows == SearchRows::Replace {
                    self.panes[pane_idx].search_state.result_count = 0;
                    self.panes[pane_idx].file_list.set_items(Vec::new(), false);
                }
            }
        } else {
            if let Some(worker) = self.folder_worker.as_ref() {
                worker.invalidate_filter(pane_idx);
                self.panes[pane_idx].latest_filter_req_id =
                    worker.latest_filter_request_id(pane_idx);
            }
            if rows == SearchRows::Replace {
                self.panes[pane_idx].search_state.result_count = 0;
                self.panes[pane_idx].file_list.set_items(Vec::new(), false);
            }
        }

        // Wire scope enum: 0=CurrentDirectory, 1=CurrentSubtree, 2=CurrentVolume, 3=AllIndexedLocations.
        let scope_code = resolved_scope.scope_code;
        let scope_coverage = self.engine.scope_coverage(scope_code, &scope_path);
        let pane_epoch = self.panes[pane_idx].pane_epoch;
        let hwnd_val = self.hwnd.0 as usize;

        let req_id = self.engine.request_indexed_search_for_pane(
            pane_idx,
            &engine_query,
            scope_code,
            &scope_path,
            wire_sort,
            wire_desc,
            500,
            Box::new(move |resp| {
                let boxed = Box::into_raw(Box::new((pane_idx, resp)));
                // SAFETY: Posting heap-owned `IndexedSearchResponse` to UI thread.
                if unsafe {
                    PostMessageW(
                        Some(HWND(hwnd_val as *mut c_void)),
                        K_WM_APP_ENGINE_SEARCH_READY,
                        WPARAM(0),
                        LPARAM(boxed as isize),
                    )
                    .is_err()
                } {
                    // SAFETY: Reclaiming payload on failed `PostMessageW`.
                    unsafe {
                        drop(Box::from_raw(boxed));
                    }
                }
            }),
        );
        self.panes[pane_idx].last_search_request_id = req_id;
        let ctx = ActiveSearchContext {
            pane_epoch,
            engine_request_id: req_id,
            local_gen: 0,
            effective_query,
            scope_code,
            scope_path,
            everywhere,
            show_hidden,
            sort_field,
            sort_ascending: sort_asc,
            sort_supported_by_engine,
            used_hidden_filter_clause,
            scope_coverage,
            rows,
        };
        self.panes[pane_idx].active_search = Some(ctx.clone());
        if req_id == 0 {
            self.submit_local_fallback_search(pane_idx, ctx);
        }
        self.recompute_layout();
        self.request_repaint();
    }

    fn submit_local_fallback_search(&mut self, pane_idx: usize, mut ctx: ActiveSearchContext) {
        let idx = pane_idx.min(1);
        let req = LocalSearchRequest {
            pane_idx: idx,
            pane_epoch: ctx.pane_epoch,
            effective_query: ctx.effective_query.clone(),
            scope_path: ctx.scope_path.clone(),
            everywhere: ctx.everywhere,
            recursive: ctx.scope_code != K_SCOPE_CURRENT_DIRECTORY,
            show_hidden: ctx.show_hidden,
            sort_field: ctx.sort_field,
            sort_ascending: ctx.sort_ascending,
            folders_first: self.settings.folders_first,
            natural_sort: self.settings.natural_sort,
            max_results: 500,
            snapshot: self.engine.read_snapshot_cached(),
            drive_roots: self.drives.iter().map(|d| d.root_path.clone()).collect(),
        };
        if let Some(coord) = self.local_search.as_ref() {
            let gen_id = coord.submit(req);
            ctx.local_gen = gen_id;
            self.panes[idx].active_search = Some(ctx);
            self.sync_worker_delivery_poll_timer();
        } else {
            self.panes[idx].active_search = Some(ctx);
            self.fail_pane_search(idx, "Local search worker unavailable.");
        }
    }

    /// Ends a search that has no answer. Rows of an earlier one must not pass for it.
    fn fail_pane_search(&mut self, idx: usize, status: &str) {
        let pane = &mut self.panes[idx];
        pane.search_state.searching = false;
        pane.file_list.set_loading(false);
        if pane
            .active_search
            .as_ref()
            .is_some_and(|ctx| ctx.rows == SearchRows::Hold && !pane.search_rows_are_new)
        {
            pane.search_state.result_count = 0;
            pane.file_list.set_items(Vec::new(), false);
            self.update_inspector_selection();
            self.mark_or_refresh_uia_structure(false);
            self.notify_uia_event(UiaEventKind::StructureChanged);
        }
        self.set_transient_status(status);
    }

    fn has_outstanding_worker_delivery(&self) -> bool {
        self.folder_worker
            .as_ref()
            .is_some_and(AsyncFolderWorker::has_outstanding)
            || self.panes.iter().any(|pane| {
                pane.search_state.searching
                    && pane
                        .active_search
                        .as_ref()
                        .is_some_and(|ctx| ctx.local_gen != 0)
            })
    }

    /// Collects results whose wake was lost and fails requests that every worker is too
    /// blocked to start.
    fn poll_worker_delivery_at(&mut self, now: Instant) {
        if let Some(worker) = self.folder_worker.as_ref() {
            worker.expire_unstarted(now);
        }
        if let Some(coord) = self.local_search.as_ref() {
            coord.expire_unstarted(now);
        }
        for idx in 0..2 {
            self.drain_folder_delivery(idx);
            self.drain_local_search_delivery(idx);
        }
        self.sync_worker_delivery_poll_timer();
    }

    /// Keeps the recovery poll running only while a worker result is outstanding.
    fn sync_worker_delivery_poll_timer(&mut self) {
        let wanted = self.has_outstanding_worker_delivery();
        if wanted == self.worker_delivery_poll_active || self.hwnd.0.is_null() {
            return;
        }
        // SAFETY: Starting or stopping a timer owned by this live window.
        unsafe {
            if wanted {
                self.worker_delivery_poll_active = SetTimer(
                    Some(self.hwnd),
                    K_TIMER_WORKER_DELIVERY_POLL,
                    K_WORKER_DELIVERY_POLL_MS,
                    None,
                ) != 0;
            } else {
                let _ = KillTimer(Some(self.hwnd), K_TIMER_WORKER_DELIVERY_POLL);
                self.worker_delivery_poll_active = false;
            }
        }
    }

    /// Applies the pane's queued local search update, if any. Safe to call repeatedly:
    /// each update is handed out once, whether a wake message or the poll asks for it.
    fn drain_local_search_delivery(&mut self, pane_idx: usize) {
        let idx = pane_idx.min(1);
        if let Some(msg) = self.local_search_delivery.take_pending(idx)
            && let Some(ctx) = self.panes[idx].active_search.as_ref()
            && msg.pane_epoch == self.panes[idx].pane_epoch
            && msg.generation == ctx.local_gen
            && msg.sort_field == ctx.sort_field
            && msg.sort_ascending == ctx.sort_ascending
            && msg.show_hidden == ctx.show_hidden
            && self.panes[idx].search_state.active
        {
            if msg.failed {
                self.fail_pane_search(idx, "Local search failed to start.");
                self.request_repaint();
            } else {
                // Results are already ordered by `LocalSearchCoordinator` using the
                // requested sort/direction and pre-cap visibility; never overwrite with
                // an implicit alphabetical sort (Q3/Q4).
                let rows = ctx.rows;
                if rows == SearchRows::Hold && !msg.final_batch {
                    return;
                }
                if let Some(ctx) = self.panes[idx].active_search.as_mut() {
                    ctx.rows = SearchRows::Extend;
                }
                self.panes[idx].search_state.searching = !msg.final_batch;
                self.panes[idx].file_list.set_loading(!msg.final_batch);
                self.panes[idx].search_state.result_count = msg.items.len();
                // Unexamined folders can hide matches just like the result cap, so both
                // show the count as a lower bound.
                self.panes[idx].search_state.truncated = msg.truncated || msg.coverage_limited;
                self.panes[idx].search_state.elapsed_ms = msg.elapsed_ms;
                self.panes[idx].is_partial_fallback = true;
                self.panes[idx]
                    .file_list
                    .set_items(msg.items, rows.keeps_interaction());
                self.update_inspector_selection();
                self.mark_or_refresh_uia_structure(false);
                self.notify_uia_event(UiaEventKind::StructureChanged);
                self.request_repaint();
            }
        }
    }

    fn on_search_submit(&mut self) {
        let pane_idx = self.workspace.active_pane_index().min(1);
        // Without a query the list holds the folder itself, where nothing was searched for.
        let pane = &self.panes[pane_idx];
        if !pane.search_state.active {
            return;
        }
        // Until the first answer arrives, the rows can be those from before this query.
        if pane.replacements_before_query == Some(pane.file_list.replacement_count()) {
            return;
        }
        if let Some(first) = self.panes[pane_idx]
            .file_list
            .selected_items()
            .into_iter()
            .next()
            .cloned()
        {
            self.execute_action(ShellAction::OpenItem(first));
        } else if let Some(first) = self.panes[pane_idx].file_list.items().first().cloned() {
            self.execute_action(ShellAction::OpenItem(first));
        }
    }

    fn handle_chrome_command(&mut self, cmd: ChromeCommandId) {
        match cmd {
            ChromeCommandId::Cut => self.copy_selection_to_clipboard(true),
            ChromeCommandId::Copy => self.copy_selection_to_clipboard(false),
            ChromeCommandId::Paste => self.paste_from_clipboard(),
            ChromeCommandId::Rename => self.begin_rename_or_batch(),
            ChromeCommandId::Share => self.copy_selected_paths_text(),
            ChromeCommandId::Delete => {
                // SAFETY: Querying Shift key to decide recycle vs permanent delete.
                let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) < 0 };
                let paths = self.active_selected_paths();
                if !paths.is_empty() {
                    self.delete_paths(paths, !shift);
                }
            }
        }
    }

    fn execute_command_id(&mut self, id: &str) {
        match id {
            "nav.back" | "navigation.back" => self.execute_action(ShellAction::Back),
            "nav.forward" | "navigation.forward" => self.execute_action(ShellAction::Forward),
            "nav.up" | "navigation.up" => self.execute_action(ShellAction::Up),
            "nav.refresh" | "navigation.refresh" => self.execute_action(ShellAction::Refresh),
            "nav.home" | "navigation.home" => {
                self.execute_action(ShellAction::NavigatePath("Home".to_owned()));
            }
            "nav.this_pc" => self.execute_action(ShellAction::NavigatePath("This PC".to_owned())),
            "nav.gallery" => self.execute_action(ShellAction::NavigatePath("Gallery".to_owned())),
            "nav.focus_address" | "navigation.focus-path" => {
                let loc = location_of(self.workspace.active_context());
                let p = display_path_for_location(&loc);
                self.chrome.focus_address_bar(&p);
            }
            "nav.focus_search" | "search.focus" => self.chrome.focus_search_box(true),
            "tabs.new" | "navigation.new-tab" => self.execute_action(ShellAction::NewTab(None)),
            "tabs.close" | "navigation.close-tab" => {
                let idx = self.workspace.active_tab_index();
                self.execute_action(ShellAction::CloseTab(idx));
            }
            "navigation.next-tab" => {
                let count = self.workspace.tab_count();
                if count > 1 {
                    let next = (self.workspace.active_tab_index() + 1) % count;
                    self.execute_action(ShellAction::SelectTab(next));
                }
            }
            "navigation.previous-tab" => {
                let count = self.workspace.tab_count();
                if count > 1 {
                    let prev = (self.workspace.active_tab_index() + count - 1) % count;
                    self.execute_action(ShellAction::SelectTab(prev));
                }
            }
            "navigation.add-bookmark" => {
                let dir = self.active_directory_or_fallback();
                if dir.is_empty() {
                    self.set_transient_status("Open a folder to pin it");
                } else if self
                    .pinned_paths()
                    .iter()
                    .any(|p| windows_path_equal(p, &dir))
                {
                    self.set_transient_status("This folder is already pinned");
                } else {
                    self.execute_action(ShellAction::TogglePin(dir, true));
                    self.set_transient_status("Pinned to the sidebar");
                }
            }
            "navigation.toggle-sidebar" => {
                let state = self.workspace.state_mut();
                state.sidebar_collapsed = !state.sidebar_collapsed;
                self.workspace.mark_state_dirty();
                if self.focus_region == FocusRegion::Sidebar {
                    self.focus_active_list();
                }
                self.recompute_layout();
                self.mark_or_refresh_uia_structure(true);
                self.request_repaint();
            }
            "view.mode.columns" => {
                self.execute_action(ShellAction::SetDisplayMode(FileDisplayMode::List));
            }
            "view.mode.details" => {
                self.execute_action(ShellAction::SetDisplayMode(FileDisplayMode::Details));
            }
            "view.mode.grid" => {
                self.execute_action(ShellAction::SetDisplayMode(FileDisplayMode::LargeIcons));
            }
            "view.sort-menu" => {
                let pt = self.chrome.sort_menu_point();
                self.show_sort_popup_menu(pt);
            }
            "view.quick-filter" => {
                let pane_idx = self.workspace.active_pane_index().min(1);
                self.panes[pane_idx].explicit_search_scope = Some(false);
                self.panes[pane_idx].search_state.scope_everywhere = false;
                self.chrome.focus_search_box(true);
            }
            "navigation.duplicate-tab" => {
                let idx = self.workspace.active_tab_index();
                if self.workspace.duplicate_tab(idx) {
                    self.clear_all_searches();
                    self.invalidate_all_pane_async_work();
                    self.sync_ui_to_active_context(true);
                }
            }
            "tabs.reopen" | "navigation.reopen-tab" => {
                if self.workspace.reopen_closed_tab() {
                    self.clear_all_searches();
                    self.invalidate_all_pane_async_work();
                    self.sync_ui_to_active_context(true);
                }
            }
            "view.split_pane"
            | "view.toggle_split"
            | "navigation.toggle-dual-pane"
            | "navigation.toggle-column-view" => {
                self.execute_action(ShellAction::ToggleSplitPane);
            }
            "view.details_pane" | "view.toggle_details_pane" | "view.toggle-details-pane" => {
                self.execute_action(ShellAction::InspectorSetMode(
                    if self.inspector_mode == InspectorPaneMode::Details {
                        InspectorPaneMode::None
                    } else {
                        InspectorPaneMode::Details
                    },
                ));
            }
            "view.preview_pane" | "view.toggle_preview_pane" => {
                self.execute_action(ShellAction::InspectorSetMode(
                    if self.inspector_mode == InspectorPaneMode::Preview {
                        InspectorPaneMode::None
                    } else {
                        InspectorPaneMode::Preview
                    },
                ));
            }
            "view.toggle-hidden" => {
                let next_hidden = !self.settings.show_hidden_files;
                let patch = SettingsPatch {
                    show_hidden_files: Some(next_hidden),
                    ..Default::default()
                };
                match commit_settings_patch(&patch) {
                    Ok(committed) => {
                        self.settings = committed;
                        broadcast_settings_changed_to_all_windows();
                        self.apply_settings_to_views();
                        self.execute_action(ShellAction::Refresh);
                    }
                    Err(_) => {
                        self.set_transient_status("Could not save hidden files setting.");
                    }
                }
            }
            "edit.copy" | "file.copy" => self.copy_selection_to_clipboard(false),
            "edit.cut" | "file.cut" => self.copy_selection_to_clipboard(true),
            "edit.paste" | "file.paste" => self.paste_from_clipboard(),
            "edit.rename" | "file.rename" => self.begin_rename_or_batch(),
            "file.batch-rename" => {
                let paths = self.active_selected_paths();
                if paths.len() > 1 {
                    let pairs = BatchRenameDialog::show(self.hwnd, &paths, self.dark_theme);
                    if !pairs.is_empty() {
                        self.file_ops.enqueue(BridgeFileOpRequest {
                            kind: BridgeFileOpKind::BatchRename,
                            sources: Vec::new(),
                            destination: String::new(),
                            new_name: String::new(),
                            recycle: true,
                            record_history: true,
                            clears_cut_clipboard: false,
                            cut_clipboard_sequence: 0,
                            undo_token: 0,
                            batch_rename_pairs: pairs,
                        });
                    }
                }
            }
            "edit.delete" | "file.delete" => self.handle_chrome_command(ChromeCommandId::Delete),
            "file.delete-permanently" => {
                let paths = self.active_selected_paths();
                if !paths.is_empty() {
                    self.delete_paths(paths, false);
                }
            }
            "edit.undo" | "file.undo" => {
                if !self.file_ops.execute_undo() {
                    self.set_transient_status("Nothing to undo");
                }
            }
            "edit.redo" | "file.redo" => {
                if !self.file_ops.execute_redo() {
                    self.set_transient_status("Nothing to redo");
                }
            }
            "edit.select_all" | "selection.select-all" => {
                let Some(pane_idx) = self.visible_list_pane() else {
                    return;
                };
                self.panes[pane_idx].file_list.select_all();
                self.update_inspector_selection();
                self.request_repaint();
            }
            "file.new_folder" | "file.new-folder" => self.create_new_folder_prompt(),
            "file.new-file" => self.create_new_text_document(),
            "file.duplicate" => self.duplicate_selection(),
            "file.compress-zip" => self.compress_selection(),
            "file.extract-here" => self.extract_selection(),
            "file.cancel-operations" => {
                if self.file_ops.has_outstanding_work() || self.archive_worker.is_busy() {
                    self.file_ops.cancel_current();
                    self.archive_worker.cancel_running();
                    self.set_transient_status("Cancelling\u{2026}");
                } else {
                    self.set_transient_status("No file operations are running");
                }
            }
            "app.last-operation-errors" => self.show_last_operation_errors(),
            "app.open-logs" => match logs_directory() {
                Some(dir) => self.navigate_to_input(&dir, false),
                None => self.set_transient_status("The logs folder is not available"),
            },
            "home.clear-recent" => {
                self.workspace.clear_recent_folders();
                self.refresh_places();
                self.save_session(SaveScope::RecentsCleared);
                self.set_transient_status("Recent folders cleared");
                self.mark_or_refresh_uia_structure(true);
            }
            "file.new_window" => {
                let loc = location_of(self.workspace.active_context());
                let opt = if loc.path().is_empty() {
                    None
                } else {
                    Some(loc.path())
                };
                let _ = Self::create(opt, SW_SHOW.0);
            }
            "file.properties" | "item.properties" => {
                let paths = self.active_selected_paths();
                if let Some(first) = paths.first() {
                    show_shell_properties(self.hwnd, first);
                }
            }
            "item.open" => {
                let Some(pane_idx) = self.visible_list_pane() else {
                    if let Some(item) = self.selected_item_outside_list() {
                        self.execute_action(ShellAction::OpenPath(
                            item.full_path,
                            item.is_directory,
                        ));
                    }
                    return;
                };
                if let Some(first) = self.panes[pane_idx]
                    .file_list
                    .selected_items()
                    .into_iter()
                    .next()
                    .cloned()
                {
                    self.execute_action(ShellAction::OpenItem(first));
                }
            }
            "item.open-with" => {
                if let Some(first) = self.active_selected_paths().first() {
                    let _ = QuickActions::show_open_with_picker(self.hwnd, first);
                }
            }
            "item.reveal-in-explorer" => {
                if let Some(first) = self.active_selected_paths().first()
                    && !QuickActions::reveal_in_explorer(self.hwnd, first)
                {
                    self.set_transient_status("File Explorer could not be opened");
                }
            }
            "item.open-containing-folder" => {
                if let Some(first) = self.active_selected_paths().into_iter().next() {
                    self.navigate_to_input(&parent_directory_of(&first), false);
                    let pane_idx = self.workspace.active_pane_index().min(1);
                    self.panes[pane_idx].file_list.select_when_listed(&first);
                }
            }
            "item.copy-relative-path" => {
                let paths = self.active_selected_paths();
                let base = self.active_directory_or_fallback();
                if !paths.is_empty() {
                    let (relative, _) = paths_relative_to(&paths, &base);
                    if QuickActions::copy_text_to_clipboard(self.hwnd, &relative.join("\r\n")) {
                        self.set_transient_status(&format!("Copied {} path(s)", relative.len()));
                    }
                }
            }
            "item.copy-path" => self.copy_selected_paths_text(),
            "file.quick_look" | "view.quick-look" => self.open_quick_look_for_path(None),
            "file.open_terminal" | "item.open-terminal" => {
                let hwnd = self.hwnd;
                let _ = self.dispatch_open_terminal_with(|dir, pref| {
                    !crate::features::quick_actions::refuse_name_windows_would_change(hwnd, dir)
                        && QuickActions::launch_terminal_here(hwnd, dir, pref)
                });
            }
            "tools.disk_map" => {
                let dir = self.active_directory_or_fallback();
                self.open_disk_map(&dir, 0);
            }
            "tools.storage_analysis" => {
                let dir = self.active_directory_or_fallback();
                self.open_storage_analysis(&dir);
            }
            "storage.analyze" => {
                let dir = self.active_directory_or_fallback();
                self.open_storage_analysis(&dir);
                // The command asks for an analysis, so start one unless it is already there.
                let scope = self.displayed_storage_scope.clone();
                if self.storage_tree_cache.get(&scope).is_none()
                    && self.active_storage_scan_scope.as_deref() != Some(scope.as_str())
                {
                    let target = self.storage_analysis_scope_or_default();
                    self.start_storage_scan(&target);
                }
            }
            "app.toggle-theme" => {
                let next_theme = if self.dark_theme {
                    ThemePreference::Light
                } else {
                    ThemePreference::Dark
                };
                let patch = SettingsPatch {
                    theme: Some(next_theme),
                    ..Default::default()
                };
                match commit_settings_patch(&patch) {
                    Ok(committed) => {
                        self.settings = committed;
                        broadcast_settings_changed_to_all_windows();
                        self.apply_settings_to_views();
                        self.request_repaint();
                    }
                    Err(_) => {
                        self.set_transient_status("Could not save theme preference.");
                    }
                }
            }
            "app.command-palette" => {
                let ctx = self.build_command_context();
                if let Some(pal) = self.command_palette.as_mut() {
                    if pal.is_visible() {
                        pal.hide();
                    } else {
                        pal.show(ctx);
                    }
                }
            }
            "tools.settings" | "app.settings" => self.open_settings(),
            _ => {}
        }
    }

    fn handle_global_shortcut(&mut self, vk: u16, is_edit_focused: bool) -> bool {
        // SAFETY: Querying modifier key state on the UI thread.
        let (ctrl, shift, alt) = unsafe {
            (
                GetKeyState(VK_CONTROL.0 as i32) < 0,
                GetKeyState(VK_SHIFT.0 as i32) < 0,
                GetKeyState(VK_MENU.0 as i32) < 0,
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
        let chord = KeyChord::new(vk, mods);
        let types_text = ctrl && alt && alt_gr_types_text(vk);
        if let Some(id) = self
            .shortcuts
            .command_for_key(chord, is_edit_focused, types_text)
            .map(ToOwned::to_owned)
        {
            if vk == VK_BACK.0
                && self.panes[self.workspace.active_pane_index().min(1)]
                    .file_list
                    .has_active_type_ahead()
            {
                return false;
            }
            self.execute_command_id(&id);
            return true;
        }
        if vk == VK_F6.0 && !ctrl && !alt {
            let prev_pane = self.workspace.active_pane_index().min(1);
            self.focus_region = match self.focus_region {
                FocusRegion::Sidebar => FocusRegion::CenterView,
                FocusRegion::CenterView => {
                    if self.workspace.is_dual_pane() {
                        FocusRegion::SplitRightView
                    } else if self.inspector_mode != InspectorPaneMode::None {
                        FocusRegion::Inspector
                    } else {
                        FocusRegion::Sidebar
                    }
                }
                FocusRegion::SplitRightView => {
                    if self.inspector_mode != InspectorPaneMode::None {
                        FocusRegion::Inspector
                    } else {
                        FocusRegion::Sidebar
                    }
                }
                FocusRegion::Inspector => FocusRegion::Sidebar,
            };
            if self.workspace.is_dual_pane() {
                match self.focus_region {
                    FocusRegion::CenterView => self.workspace.activate_pane(0),
                    FocusRegion::SplitRightView => self.workspace.activate_pane(1),
                    _ => {}
                }
            }
            if self.workspace.active_pane_index().min(1) != prev_pane {
                self.on_active_pane_changed();
                self.mark_or_refresh_uia_structure(false);
                self.notify_uia_event(UiaEventKind::StructureChanged);
            } else {
                self.sync_uia_selection_and_focus();
            }
            self.notify_uia_event(UiaEventKind::FocusChanged);
            self.request_repaint();
            return true;
        }

        false
    }

    fn copy_selection_to_clipboard(&mut self, cut: bool) {
        let paths = self.active_selected_paths();
        if paths.is_empty() {
            return;
        }
        if QuickActions::copy_files_to_clipboard(self.hwnd, &paths, cut) {
            let verb = if cut { "Cut" } else { "Copied" };
            self.set_transient_status(&format!("{verb} {} item(s)", paths.len()));
        }
    }

    fn copy_selected_paths_text(&mut self) {
        let paths = self.active_selected_paths();
        if !paths.is_empty() && QuickActions::copy_paths_to_clipboard(self.hwnd, &paths) {
            self.set_transient_status(&format!("Copied {} path(s)", paths.len()));
        }
    }

    fn create_new_text_document(&mut self) {
        let dir = self.active_directory_or_fallback();
        if dir.is_empty() {
            self.set_transient_status("Open a folder to create a file in it");
            return;
        }
        let new_name = (1u32..)
            .map(|n| match n {
                1 => "New Text Document.txt".to_owned(),
                _ => format!("New Text Document ({n}).txt"),
            })
            .find(|name| !path_exists_on_disk(&join_path(&dir, name)))
            .unwrap_or_default();
        self.file_ops.enqueue(BridgeFileOpRequest {
            kind: BridgeFileOpKind::CreateFile,
            sources: Vec::new(),
            destination: dir,
            new_name,
            recycle: true,
            record_history: true,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token: 0,
            batch_rename_pairs: Vec::new(),
        });
    }

    /// Copies each selected item next to itself under a new name.
    fn duplicate_selection(&mut self) {
        let mut by_folder: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for path in self.active_selected_paths() {
            by_folder
                .entry(parent_directory_of(&path))
                .or_default()
                .push(path);
        }
        for (destination, sources) in by_folder {
            if destination.is_empty() {
                continue;
            }
            self.file_ops.enqueue(BridgeFileOpRequest {
                kind: BridgeFileOpKind::Copy,
                sources,
                destination,
                new_name: String::new(),
                recycle: true,
                record_history: true,
                clears_cut_clipboard: false,
                cut_clipboard_sequence: 0,
                undo_token: 0,
                batch_rename_pairs: Vec::new(),
            });
        }
    }

    fn compress_selection(&mut self) {
        let sources = self.active_selected_paths();
        let Some(first) = sources.first() else {
            return;
        };
        let mut destination = self.active_directory_or_fallback();
        if destination.is_empty() || self.effective_active_view_kind() == ExplorerViewKind::Search {
            destination = parent_directory_of(first);
        }
        self.set_transient_status("Compressing\u{2026}");
        self.archive_worker.compress_to_zip_async(
            sources,
            destination,
            archive_done_notifier(self.hwnd),
        );
    }

    fn extract_selection(&mut self) {
        let Some(archive) = self.active_selected_paths().into_iter().next() else {
            return;
        };
        if !is_supported_archive_path(&archive) {
            self.set_transient_status("This file is not a supported archive");
            return;
        }
        let destination = parent_directory_of(&archive);
        self.set_transient_status("Extracting\u{2026}");
        self.archive_worker.extract_archive_async(
            archive,
            destination,
            archive_done_notifier(self.hwnd),
        );
    }

    fn show_last_operation_errors(&mut self) {
        const K_SHOWN: usize = 10;
        if self.last_operation_errors.is_empty() {
            self.set_transient_status("The last file operation had no errors");
            return;
        }
        let total = self.last_operation_errors.len();
        let shown = total.min(K_SHOWN);
        let mut text = self.last_operation_errors[..shown].join("\n\n");
        if total > shown {
            text.push_str(&format!("\n\n\u{2026}and {} more", total - shown));
        }
        // SAFETY: Both strings are NUL-terminated and outlive this modal call.
        unsafe {
            MessageBoxW(
                Some(self.hwnd),
                &HSTRING::from(text),
                w!("Last operation errors"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }

    fn paste_from_clipboard(&mut self) {
        let dest_dir = self.active_directory_or_fallback();
        if dest_dir.is_empty() {
            return;
        }
        let (sources, is_cut) = QuickActions::read_files_from_clipboard(self.hwnd);
        if sources.is_empty() {
            return;
        }
        // SAFETY: Querying Win32 clipboard sequence number on UI thread.
        let seq = unsafe { GetClipboardSequenceNumber() };
        self.file_ops.enqueue(BridgeFileOpRequest {
            kind: if is_cut {
                BridgeFileOpKind::Move
            } else {
                BridgeFileOpKind::Copy
            },
            sources,
            destination: dest_dir,
            new_name: String::new(),
            recycle: true,
            record_history: true,
            clears_cut_clipboard: is_cut,
            cut_clipboard_sequence: seq,
            undo_token: 0,
            batch_rename_pairs: Vec::new(),
        });
    }

    fn delete_paths(&mut self, paths: Vec<String>, recycle: bool) {
        if paths.is_empty() {
            return;
        }
        self.file_ops.enqueue(BridgeFileOpRequest {
            kind: BridgeFileOpKind::Delete,
            sources: paths,
            destination: String::new(),
            new_name: String::new(),
            recycle,
            record_history: true,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token: 0,
            batch_rename_pairs: Vec::new(),
        });
    }

    fn begin_rename_or_batch(&mut self) {
        // The other views have no place to type a new name.
        let Some(pane_idx) = self.visible_list_pane() else {
            return;
        };
        let paths = self.panes[pane_idx].file_list.selected_paths();
        if paths.len() > 1 {
            let pairs = BatchRenameDialog::show(self.hwnd, &paths, self.dark_theme);
            if !pairs.is_empty() {
                self.file_ops.enqueue_batch_rename(pairs, true, 0);
            }
            return;
        }
        if paths.len() == 1 {
            let rect = self.active_pane_rect(pane_idx);
            let dpi_scale = self.renderer.dpi_scale();
            let _ = self.panes[pane_idx].file_list.begin_inline_rename(
                self.hwnd,
                rect,
                dpi_scale,
                self.dark_theme,
            );
        }
    }

    fn create_new_folder_prompt(&mut self) {
        let dir = self.active_directory_or_fallback();
        if dir.is_empty() {
            return;
        }
        if let Some(name) =
            QuickActions::prompt_for_leaf_name(self.hwnd, "New folder", "New folder")
            && !name.trim().is_empty()
        {
            self.file_ops.enqueue(BridgeFileOpRequest {
                kind: BridgeFileOpKind::CreateFolder,
                sources: Vec::new(),
                destination: dir,
                new_name: name.trim().to_owned(),
                recycle: true,
                record_history: true,
                clears_cut_clipboard: false,
                cut_clipboard_sequence: 0,
                undo_token: 0,
                batch_rename_pairs: Vec::new(),
            });
        }
    }

    fn open_quick_look_for_path(&mut self, override_path: Option<&str>) {
        let target = match override_path {
            Some(p) => p.to_owned(),
            None => self
                .active_selected_paths()
                .into_iter()
                .next()
                .unwrap_or_default(),
        };
        if target.is_empty() {
            return;
        }
        let limit = self.settings.max_auto_preview_bytes.max(1024 * 1024);
        let visible_list = self.visible_list_pane();
        let pane_idx = visible_list.unwrap_or(0);
        let file_list = &self.panes[pane_idx].file_list;
        let siblings: &[ExplorerFileItem] = if visible_list.is_some() {
            file_list.items()
        } else {
            &[]
        };
        match resolve_quick_look_target(siblings, &target) {
            QuickLookTargetResolution::Empty => {}
            QuickLookTargetResolution::ExplicitStandalone(entry) => {
                // Explicit target is absent from non-directory siblings: never substitute index 0 (H5).
                self.quick_look
                    .show_single(self.hwnd, entry, self.dark_theme, limit);
            }
            QuickLookTargetResolution::InSiblings { sibling_index } => {
                let rev = file_list.replacement_count();
                let sort_field = file_list.sort_field();
                let sort_asc = file_list.sort_ascending();
                let shared = {
                    let (cached_rev, cached_field, cached_asc, ref weak) =
                        self.quick_look_sibling_cache[pane_idx];
                    if cached_rev == rev
                        && cached_field == sort_field
                        && cached_asc == sort_asc
                        && let Some(existing) = weak.upgrade()
                    {
                        existing
                    } else {
                        let built =
                            Arc::new(QuickLookSiblingView::from_explorer_items(file_list.items()));
                        self.quick_look_sibling_cache[pane_idx] =
                            (rev, sort_field, sort_asc, Arc::downgrade(&built));
                        built
                    }
                };
                self.quick_look.show_shared(
                    self.hwnd,
                    shared,
                    sibling_index,
                    self.dark_theme,
                    limit,
                );
            }
        }
    }

    fn open_settings(&mut self) {
        if let Some(sd) = self.settings_dialog.as_mut() {
            sd.set_dark_theme(self.dark_theme);
            sd.set_engine_active(self.engine_state == EngineConnectionState::Connected);
            sd.show();
        }
    }

    fn update_inspector_selection(&mut self) {
        let loc = location_of(self.workspace.active_context());
        let vk = self.effective_active_view_kind();
        let pane_idx = self.workspace.active_pane_index().min(1);
        let mut single_selected: Option<ExplorerFileItem> = None;
        let mut multi_selected: Option<InspectorMultiSelectionSummary> = None;
        let mut preview_candidate: Option<ExplorerFileItem> = None;

        match vk {
            ExplorerViewKind::Home | ExplorerViewKind::Gallery => {
                single_selected = self.selected_item_outside_list();
                preview_candidate.clone_from(&single_selected);
            }
            ExplorerViewKind::ThisPc
            | ExplorerViewKind::DiskMap
            | ExplorerViewKind::StorageAnalysis => {
                single_selected = self.selected_item_outside_list();
            }
            ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                let summary = self.panes[pane_idx].file_list.summary();
                if summary.selected_count == 1 {
                    if let Some(item) = self.panes[pane_idx].file_list.single_selected_item() {
                        let cloned = item.clone();
                        preview_candidate = Some(cloned.clone());
                        single_selected = Some(cloned);
                    }
                } else if summary.selected_count > 1 {
                    multi_selected = Some(InspectorMultiSelectionSummary {
                        total_count: summary.selected_count,
                        file_count: summary.selected_files,
                        folder_count: summary.selected_folders,
                        total_file_bytes: summary.selected_file_bytes,
                    });
                }
            }
        }

        // The other views sum up nothing; the list behind them is not what the user sees.
        let summary = self
            .visible_list_pane()
            .map(|idx| self.panes[idx].file_list.summary())
            .unwrap_or_default();
        let total_items = summary.total_items;
        let total_bytes = summary
            .total_file_bytes
            .saturating_add(summary.total_known_folder_bytes);
        let total_bytes_known = summary.total_unknown_folder_count == 0;
        let is_searching = self.panes[pane_idx].search_state.active;
        let (title, summary_path) = folder_summary_of(vk, loc.path(), is_searching);

        // Determine the current folder aggregate target (selected child folder OR open folder)
        // for both warm and cold paths.
        let agg_target = if matches!(vk, ExplorerViewKind::Folder | ExplorerViewKind::Search)
            && multi_selected.is_none()
            && single_selected.as_ref().is_some_and(|i| i.is_directory)
        {
            let dir_item = single_selected.as_ref().expect("checked is_some");
            Some(FolderAggregateTarget {
                pane_idx,
                pane_epoch: self.panes[pane_idx].pane_epoch,
                folder_path: normalize_folder_path(&dir_item.full_path),
                volume_row_id: dir_item.volume_row_id,
                frn_low: dir_item.frn,
                frn_high: dir_item.frn_high,
                is_selected_child: true,
            })
        } else if vk == ExplorerViewKind::Folder
            && multi_selected.is_none()
            && single_selected.is_none()
            && !loc.path().is_empty()
        {
            let (vol_id, frn_lo, frn_hi) = self.panes[pane_idx]
                .current_dir_identity
                .unwrap_or((0, 0, 0));
            Some(FolderAggregateTarget {
                pane_idx,
                pane_epoch: self.panes[pane_idx].pane_epoch,
                folder_path: normalize_folder_path(loc.path()),
                volume_row_id: vol_id,
                frn_low: frn_lo,
                frn_high: frn_hi,
                is_selected_child: false,
            })
        } else {
            None
        };

        let can_await_cold = self.engine_state != EngineConnectionState::Unavailable
            && !self.panes[pane_idx].current_dir_from_snapshot
            && self.panes[pane_idx].directory_status == DirectoryEnumerationStatus::Success;

        self.inspector.set_selection_summary(
            single_selected,
            multi_selected,
            &title,
            total_items,
            total_bytes,
            total_bytes_known,
            &summary_path,
        );

        match self
            .aggregate_tracker
            .reconcile(agg_target.clone(), can_await_cold)
        {
            AggregateTargetDecision::RequestNew => {
                if let Some(target) = agg_target {
                    self.inspector.reset_folder_aggregate_pending();
                    self.dispatch_folder_aggregate_request(target);
                }
            }
            AggregateTargetDecision::WaitColdIdentity => {
                self.inspector.reset_folder_aggregate_pending();
            }
            AggregateTargetDecision::MarkUnavailable => {
                if let Some(target) = agg_target {
                    self.inspector
                        .set_folder_aggregate_unavailable(&target.folder_path);
                }
            }
            AggregateTargetDecision::NoChange | AggregateTargetDecision::Cleared => {}
        }

        if !self.settings.preview_enabled
            || self.inspector_mode != InspectorPaneMode::Preview
            || preview_candidate.is_none()
        {
            if !self.active_preview_path.is_empty()
                || self.active_preview_req_id != 0
                || self.active_preview_revision.is_some()
            {
                self.active_preview_path.clear();
                self.active_preview_req_id = 0;
                self.active_preview_revision = None;
                self.preview_delivery.invalidate_request();
                self.preview_host.clear();
                self.inspector.clear_preview_bitmap();
            }
        } else if let Some(item) = preview_candidate {
            let next_rev = ContentRevision::from_item(&item);
            let target_changed = !windows_path_equal(&item.full_path, &self.active_preview_path)
                || self.active_preview_revision != Some(next_rev);
            if target_changed {
                self.active_preview_path = item.full_path.clone();
                self.active_preview_revision = Some(next_rev);
                let limit = self.settings.max_auto_preview_bytes.max(1024 * 1024);
                self.active_preview_req_id = self.preview_host.request(BridgePreviewDescriptor {
                    path: item.full_path,
                    size_bytes: item.size_bytes,
                    allocated_size_bytes: item.allocated_size_bytes,
                    allocated_size_known: item.allocated_size_known,
                    max_bytes: limit,
                    enforce_max_bytes: false,
                    attributes: item.attributes,
                    is_directory: item.is_directory,
                    file_id_low: item.frn,
                    file_id_high: item.frn_high,
                    volume_row_id: item.volume_row_id,
                    content_revision: next_rev.fingerprint(),
                });
            }
        }
    }

    /// The active pane, if its file list is what the user sees there.
    fn visible_list_pane(&self) -> Option<usize> {
        matches!(
            self.effective_active_view_kind(),
            ExplorerViewKind::Folder | ExplorerViewKind::Search
        )
        .then(|| self.workspace.active_pane_index().min(1))
    }

    /// The selected item of the view on screen, when that view is not a file list.
    fn selected_item_outside_list(&self) -> Option<ExplorerFileItem> {
        let item = match self.effective_active_view_kind() {
            ExplorerViewKind::Home => self.home_view.selected_item(),
            ExplorerViewKind::ThisPc => self.this_pc_view.selected_item(),
            ExplorerViewKind::Gallery => self.gallery_view.selected_item(),
            // The map marks the scanned folder itself until something is picked in it, and keeps
            // a folder marked after opening it. Commands are for what is in the folder on screen.
            ExplorerViewKind::DiskMap => self
                .disk_map
                .selected_item()
                .filter(|_| !self.disk_map.selection_holds_view())
                .map(explorer_item_from_storage),
            ExplorerViewKind::StorageAnalysis => self
                .storage_analysis
                .selected_item()
                .map(explorer_item_from_storage),
            ExplorerViewKind::Folder | ExplorerViewKind::Search => None,
        };
        item.filter(|item| !item.full_path.is_empty())
    }

    fn has_active_selection(&self) -> bool {
        match self.visible_list_pane() {
            Some(pane_idx) => self.panes[pane_idx].file_list.selected_count() > 0,
            None => self.selected_item_outside_list().is_some(),
        }
    }

    /// Paths selected in the view on screen, never those of a list hidden behind it.
    fn active_selected_paths(&self) -> Vec<String> {
        match self.visible_list_pane() {
            Some(pane_idx) => self.panes[pane_idx].file_list.selected_paths(),
            None => self
                .selected_item_outside_list()
                .map(|item| item.full_path)
                .into_iter()
                .collect(),
        }
    }

    fn active_directory_or_fallback(&self) -> String {
        let loc = location_of(self.workspace.active_context());
        if location_to_view_kind(&loc) == ExplorerViewKind::Folder && !loc.path().is_empty() {
            return loc.path().to_owned();
        }
        String::new()
    }

    /// The pane under a client point whose file list is on screen and can take a drop.
    fn drop_pane_at(&self, x: f32, y: f32) -> Option<(usize, RectF)> {
        // Any other view covers both panes.
        self.visible_list_pane()?;
        if self.workspace.is_dual_pane() && point_in_rect(self.right_pane_rect, x, y) {
            Some((1, self.right_pane_rect))
        } else if point_in_rect(self.left_pane_rect, x, y) {
            Some((0, self.left_pane_rect))
        } else {
            None
        }
    }

    fn stop_marquee_timer(&mut self) {
        if self.marquee_timer_active {
            // SAFETY: Stopping a timer of this live window.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), K_TIMER_MARQUEE_SCROLL);
            }
            self.marquee_timer_active = false;
        }
    }

    /// Ends every drag and press in progress as if it had not been finished.
    fn cancel_pointer_gestures(&mut self) {
        self.stop_marquee_timer();
        self.splitter_dragging = None;
        let _ = self.chrome.on_mouse_leave();
        for pane in &mut self.panes {
            pane.file_list.cancel_pointer_gesture();
        }
        // A release outside every control ends a drag without clicking anything.
        let outside = -1.0e6;
        let _ = self.sidebar.on_lbutton_up(outside, outside);
        let _ = self.home_view.on_lbutton_up(outside, outside);
        let _ = self.this_pc_view.on_lbutton_up(outside, outside);
        let _ = self.gallery_view.on_lbutton_up(outside, outside);
        let _ = self.disk_map.on_lbutton_up(outside, outside);
        let _ = self.storage_analysis.on_lbutton_up(outside, outside);
        let _ = self.inspector.on_lbutton_up(outside, outside);
        self.request_repaint();
    }

    fn active_pane_rect(&self, pane_idx: usize) -> RectF {
        if self.workspace.is_dual_pane() && pane_idx == 1 {
            self.right_pane_rect
        } else {
            self.left_pane_rect
        }
    }

    fn build_command_context(&self) -> BridgeCommandContext {
        let pane_idx = self.workspace.active_pane_index().min(1);
        let (selection_count, is_directory) = match self.visible_list_pane() {
            Some(idx) => {
                let list = &self.panes[idx].file_list;
                let single = list.single_selected_item();
                (
                    list.selected_count(),
                    single.is_some_and(|item| item.is_directory),
                )
            }
            None => self
                .selected_item_outside_list()
                .map_or((0, false), |item| (1, item.is_directory)),
        };
        let loc = location_of(self.workspace.active_context());
        let vk = location_to_view_kind(&loc);
        BridgeCommandContext {
            has_selection: selection_count > 0,
            selection_count,
            is_directory,
            in_folder_view: vk == ExplorerViewKind::Folder,
            in_search_view: self.panes[pane_idx].search_state.active,
            can_go_back: self.workspace.can_go_back(),
            can_go_forward: self.workspace.can_go_forward(),
            can_go_up: parent_navigation_path(loc.path()).is_some() || !loc.is_home(),
            can_undo: self.file_ops.can_undo(),
            can_redo: self.file_ops.can_redo(),
            can_paste: QuickActions::has_files_on_clipboard(self.hwnd),
            split_pane_active: self.workspace.is_dual_pane(),
            file_operations_outstanding: self.file_ops.has_outstanding_work()
                || self.archive_worker.is_busy(),
            current_path: loc.path().to_owned(),
        }
    }

    fn dispatch_open_terminal_with<F: FnMut(&str, &str) -> bool>(&self, mut launch: F) -> bool {
        let dir = self.active_directory_or_fallback();
        launch(&dir, &self.settings.preferred_terminal)
    }

    fn apply_settings_to_views(&mut self) {
        self.dark_theme = resolve_dark_theme(&self.settings);
        let profile = match self.settings.density {
            DensityPreference::Compact => UiDensityProfile::Compact,
            DensityPreference::Comfortable => UiDensityProfile::Comfortable,
        };

        apply_immersive_dark_title_bar(self.hwnd, self.dark_theme);
        let mica_ok = apply_mica_alt_backdrop(self.hwnd, self.dark_theme);
        self.renderer.set_mica_active(mica_ok);
        enable_native_dark_popup_menus(self.dark_theme);
        set_conflict_dialog_dark_theme(self.dark_theme);
        set_quick_actions_dark_theme(self.dark_theme);
        self.reload_shortcuts_from_disk();

        self.chrome.apply_theme(self.dark_theme);
        if let Some(pal) = self.command_palette.as_mut() {
            pal.set_dark_theme(self.dark_theme);
        }
        if let Some(sd) = self.settings_dialog.as_mut() {
            sd.set_dark_theme(self.dark_theme);
        }
        self.quick_look.apply_theme(self.dark_theme);

        if let Some(ic) = self.icon_cache.as_mut() {
            ic.set_density_profile(profile);
        }

        if !self.settings.preview_enabled {
            self.active_preview_path.clear();
            self.active_preview_req_id = 0;
            self.active_preview_revision = None;
            self.preview_delivery.invalidate_request();
            self.preview_host.clear();
            self.inspector.clear_preview_bitmap();
        }

        let compact = profile == UiDensityProfile::Compact;
        let folders_first = self.settings.folders_first;
        let natural_sort = self.settings.natural_sort;
        let mut sort_changed = false;
        for p in &mut self.panes {
            p.file_list.set_compact_mode(compact);
            p.file_list.set_show_folder_size_bars(true);
            if p.file_list.set_sort_options(folders_first, natural_sort) {
                let sf = p.file_list.sort_field();
                let sa = p.file_list.sort_ascending();
                if sf != ExplorerSortField::Relevance {
                    p.file_list.sort_in_place(sf, sa);
                    sort_changed = true;
                }
            }
        }
        if sort_changed {
            self.mark_or_refresh_uia_structure(false);
        }
        self.sync_committed_storage_categories();
    }

    /// Shows both panes in the default view, replacing the one chosen in this window.
    fn apply_default_view_mode(&mut self) {
        let display_mode = match self.settings.default_view_mode {
            BrowseViewMode::Columns | BrowseViewMode::Details => FileDisplayMode::Details,
            BrowseViewMode::Grid => FileDisplayMode::LargeIcons,
        };
        for p in &mut self.panes {
            p.file_list.set_display_mode(display_mode);
        }
    }

    fn sync_committed_storage_categories(&mut self) {
        let candidate = StorageCategoryRuleset::from_settings(
            &self.settings.storage_categories,
            settings_commit_generation(),
        );
        if self.committed_category_ruleset.same_rules_as(&candidate) {
            return;
        }
        // Trees and rankings are matched to rules by revision, so it must never repeat.
        let newer = self
            .committed_category_ruleset
            .revision()
            .wrapping_add(1)
            .max(1);
        let revision = candidate.revision().max(newer);
        let next = Arc::new(candidate.with_revision(revision));
        self.committed_category_ruleset = Arc::clone(&next);
        // Cached trees of other scopes keep their old classification until they are shown;
        // the Disk Map never accepts a tree whose rules are not current (S9).
        self.storage_analysis
            .set_category_ruleset(Arc::clone(&next));
        self.disk_map.set_category_ruleset(next);
        self.follow_storage_classification();
    }

    fn reload_shortcuts_from_disk(&mut self) {
        let mut registry = CommandRegistry::new();
        let _ = register_baseline_commands(&mut registry, &|_| noop_handler());
        let mut map = ShortcutMap::new();
        load_shortcuts_from_disk(&registry, &mut map);
        self.shortcuts = map;
    }

    fn reload_settings_from_disk(&mut self) {
        let next = load_settings(false);
        self.apply_reloaded_settings(next);
    }

    fn apply_reloaded_settings(&mut self, next: Settings) {
        let hidden_changed = self.settings.show_hidden_files != next.show_hidden_files;
        let order_changed = self.settings.folders_first != next.folders_first
            || self.settings.natural_sort != next.natural_sort;
        let view_mode_changed = self.settings.default_view_mode != next.default_view_mode;
        self.settings = next;
        self.apply_settings_to_views();
        if view_mode_changed {
            self.apply_default_view_mode();
        }
        let pane_count = if self.workspace.is_dual_pane() { 2 } else { 1 };
        for idx in 0..pane_count {
            if self.panes[idx].search_state.active {
                // A capped fallback page was selected under the old ordering, so
                // re-sorting it cannot bring back rows that now belong on it.
                let page_ordering_changed = order_changed
                    && self.panes[idx]
                        .active_search
                        .as_ref()
                        .is_some_and(|ctx| ctx.local_gen != 0);
                if hidden_changed || page_ordering_changed {
                    let q = self.panes[idx].search_state.query.clone();
                    if !q.is_empty() {
                        self.execute_pane_search(idx, &q);
                    }
                }
            } else if let Some(ctx) = self.workspace.pane_context(idx) {
                let loc = location_of(ctx);
                if location_to_view_kind(&loc) == ExplorerViewKind::Folder && !loc.path().is_empty()
                {
                    let path = loc.path().to_owned();
                    self.load_directory_into_pane(idx, &path, true);
                }
            }
        }
        self.recompute_layout();
        self.request_repaint();
    }

    fn recompute_layout(&mut self) {
        if self.hwnd.0.is_null() {
            return;
        }
        let mut cr = RECT::default();
        // SAFETY: Reading client rect of live window.
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut cr);
        }
        self.renderer.apply_dpi();
        let dpi_scale = self.renderer.dpi_scale().max(1.0);

        let dip_w = ((cr.right - cr.left) as f32 / dpi_scale).max(320.0);
        let dip_h = ((cr.bottom - cr.top) as f32 / dpi_scale).max(240.0);

        let tab_h = 40.0;
        let nav_h = 44.0;
        let cmd_h = 42.0;
        let pane_idx = self.workspace.active_pane_index().min(1);
        let search_active = self.panes[pane_idx].search_state.active;
        let strip_h = if search_active { 36.0 } else { 0.0 };
        let status_h = 26.0;

        let top_chrome_h = tab_h + nav_h + cmd_h + strip_h;
        let mid_top = top_chrome_h;
        let mid_bot = (dip_h - status_h).max(mid_top + 60.0);

        let sidebar_w = if self.workspace.state().sidebar_collapsed {
            0.0
        } else {
            self.sidebar_width_dip
                .clamp(160.0, (dip_w * 0.35).max(160.0))
        };
        let inspector_w = if self.inspector_mode != InspectorPaneMode::None {
            self.inspector_width_dip
                .clamp(240.0, (dip_w * 0.40).max(240.0))
        } else {
            0.0
        };

        let sidebar_rect = RectF::new(0.0, mid_top, sidebar_w, mid_bot);
        self.sidebar_splitter_rect = if sidebar_w > 0.5 {
            RectF::new(sidebar_w - 3.0, mid_top, sidebar_w + 3.0, mid_bot)
        } else {
            RectF::default()
        };

        let inspector_rect = if inspector_w > 0.5 {
            RectF::new(
                (dip_w - inspector_w).max(sidebar_w + 180.0),
                mid_top,
                dip_w,
                mid_bot,
            )
        } else {
            RectF::default()
        };
        self.inspector_splitter_rect = if inspector_w > 0.5 {
            RectF::new(
                inspector_rect.left - 3.0,
                mid_top,
                inspector_rect.left + 3.0,
                mid_bot,
            )
        } else {
            RectF::default()
        };

        let center_right = if inspector_w > 0.5 {
            inspector_rect.left
        } else {
            dip_w
        };
        self.content_rect = RectF::new(
            sidebar_w,
            mid_top,
            center_right.max(sidebar_w + 120.0),
            mid_bot,
        );

        if self.workspace.is_dual_pane() {
            let mid_x = (self.content_rect.left + self.content_rect.right) * 0.5;
            self.left_pane_rect = RectF::new(
                self.content_rect.left,
                self.content_rect.top,
                (mid_x - 2.0).max(self.content_rect.left + 40.0),
                self.content_rect.bottom,
            );
            self.right_pane_rect = RectF::new(
                (mid_x + 2.0).min(self.content_rect.right - 40.0),
                self.content_rect.top,
                self.content_rect.right,
                self.content_rect.bottom,
            );
        } else {
            self.left_pane_rect = self.content_rect;
            self.right_pane_rect = RectF::default();
        }

        self.current_rects = ExplorerShellRects {
            window: RectF::new(0.0, 0.0, dip_w, dip_h),
            tab_bar: RectF::new(0.0, 0.0, dip_w, tab_h),
            nav_bar: RectF::new(0.0, tab_h, dip_w, tab_h + nav_h),
            command_bar: RectF::new(0.0, tab_h + nav_h, dip_w, tab_h + nav_h + cmd_h),
            search_strip: if strip_h > 0.0 {
                RectF::new(0.0, tab_h + nav_h + cmd_h, dip_w, top_chrome_h)
            } else {
                RectF::default()
            },
            sidebar: sidebar_rect,
            sidebar_splitter: self.sidebar_splitter_rect,
            content: self.content_rect,
            inspector_splitter: self.inspector_splitter_rect,
            inspector: inspector_rect,
            status_bar: RectF::new(0.0, mid_bot, dip_w, dip_h),
        };

        self.chrome.update_layout(&self.current_rects, dpi_scale);
        self.home_view.set_bounds(self.content_rect);
        self.this_pc_view.set_bounds(self.content_rect);
        self.gallery_view.set_bounds(self.content_rect);
        self.disk_map.set_bounds(BridgeRectF {
            left: self.content_rect.left,
            top: self.content_rect.top,
            right: self.content_rect.right,
            bottom: self.content_rect.bottom,
        });
        self.storage_analysis.set_bounds(BridgeRectF {
            left: self.content_rect.left,
            top: self.content_rect.top,
            right: self.content_rect.right,
            bottom: self.content_rect.bottom,
        });
        if self.panes[0].file_list.is_renaming() {
            self.panes[0]
                .file_list
                .update_inline_rename_bounds(self.left_pane_rect, dpi_scale);
        }
        if self.panes[1].file_list.is_renaming() {
            self.panes[1]
                .file_list
                .update_inline_rename_bounds(self.right_pane_rect, dpi_scale);
        }
    }

    fn build_tab_infos(&self) -> Vec<ExplorerTabInfo> {
        let count = self.workspace.tab_count();
        let active = self.workspace.active_tab_index();
        (0..count)
            .map(|i| {
                let loc = self.workspace.tab_location(i);
                let vk = location_to_view_kind(&loc);
                let path = display_path_for_location(&loc);
                let title = match vk {
                    ExplorerViewKind::Home => "Home".to_owned(),
                    ExplorerViewKind::ThisPc => "This PC".to_owned(),
                    ExplorerViewKind::Gallery => "Gallery".to_owned(),
                    ExplorerViewKind::DiskMap => "Disk Map".to_owned(),
                    ExplorerViewKind::StorageAnalysis => "Storage Analysis".to_owned(),
                    _ => {
                        let name = file_name_of(&path);
                        if name.is_empty() { path.clone() } else { name }
                    }
                };
                ExplorerTabInfo {
                    id: (i as u64) + 1,
                    view_kind: vk,
                    title,
                    path,
                    active: i == active,
                    loading: false,
                }
            })
            .collect()
    }

    fn build_status_info(&self) -> ExplorerStatusInfo {
        let pane_idx = self.workspace.active_pane_index().min(1);
        let vk = self.effective_active_view_kind();
        let summary = self.panes[pane_idx].file_list.summary();
        let item_count = match vk {
            ExplorerViewKind::Home => Some(self.home_view.total_item_count()),
            ExplorerViewKind::ThisPc => Some(self.this_pc_view.drives().len()),
            ExplorerViewKind::Gallery => Some(self.gallery_view.item_count()),
            ExplorerViewKind::DiskMap | ExplorerViewKind::StorageAnalysis => None,
            ExplorerViewKind::Folder | ExplorerViewKind::Search => Some(summary.total_items),
        };
        let (selected_count, selected_bytes, selected_bytes_known) = match vk {
            ExplorerViewKind::Folder | ExplorerViewKind::Search => (
                summary.selected_count,
                summary.selected_file_bytes,
                summary.selected_count > 0,
            ),
            _ => (0, 0, false),
        };
        let _presentation =
            get_engine_status_presentation(self.engine_state, self.engine_has_coverage);
        let badge_label = match (
            self.engine_state,
            self.engine_has_coverage,
            self.engine_privileged_active,
        ) {
            (EngineConnectionState::Connected, true, true) => "Live index",
            (EngineConnectionState::Connected, true, false) => "Indexed",
            (EngineConnectionState::Connected, false, _) => "Folder watch",
            (EngineConnectionState::Starting, _, _) => "Connecting...",
            _ => "Local mode",
        };
        ExplorerStatusInfo {
            item_count,
            selected_count,
            selected_bytes,
            selected_bytes_known,
            engine_connected: self.engine_state == EngineConnectionState::Connected,
            privileged_live_index: self.engine_privileged_active,
            background_index_ready: self.engine_has_coverage,
            index_badge_text: badge_label.to_owned(),
            transient_notice: self.transient_status.clone(),
        }
    }

    fn render_frame(&mut self) {
        let tabs = self.build_tab_infos();
        let status = self.build_status_info();
        let loc = location_of(self.workspace.active_context());
        let view_kind = location_to_view_kind(&loc);
        let display_p = display_path_for_location(&loc);
        let pane_idx = self.workspace.active_pane_index().min(1);
        let search_state = self.panes[pane_idx].search_state.clone();
        let effective_view_kind = if search_state.active {
            ExplorerViewKind::Search
        } else {
            view_kind
        };
        let theme = resolve_effective_theme(&get_ui_theme(self.dark_theme));
        // SAFETY: Querying maximized state of live `hwnd`.
        let is_zoomed = unsafe { IsZoomed(self.hwnd).as_bool() };
        let can_back = self.workspace.can_go_back();
        let can_fwd = self.workspace.can_go_forward();
        let can_up = parent_navigation_path(loc.path()).is_some() || !loc.is_home();
        let has_sel = self.has_active_selection();
        let can_paste = QuickActions::has_files_on_clipboard(self.hwnd);
        let split_active = self.workspace.is_dual_pane();

        let Some(ctx_ref) = self.renderer.begin_frame() else {
            // The graphics device is not back yet, and nothing else asks for a new frame.
            // SAFETY: Starting a timer of this live window on its thread.
            unsafe {
                let _ = SetTimer(Some(self.hwnd), K_TIMER_RENDER_RETRY, 500, None);
            }
            return;
        };
        let ctx: ID2D1DeviceContext = ctx_ref.clone();

        // Clear transparent over DWMSBT_TABBEDWINDOW Mica Alt when active;
        // otherwise paint solid fallback / High Contrast COLOR_WINDOW.
        let clear_color = if system_high_contrast() {
            sys_color_d2d(COLOR_WINDOW)
        } else if !self.renderer.mica_active() {
            to_d2d_color(theme.mica_fallback)
        } else {
            D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }
        };
        // SAFETY: Clearing DirectComposition target before composing Fluent layers.
        unsafe {
            ctx.Clear(Some(&clear_color));
        }

        // Step 2: Paint main content layer backdrop (Rung 2) so active view is crisp and legible.
        let content_bg = if self.renderer.mica_active() && !system_high_contrast() {
            to_d2d_color(theme.content_layer)
        } else {
            to_d2d_color(theme.content_layer_opaque)
        };
        if self.current_rects.content.width() > 0.0
            && self.current_rects.content.height() > 0.0
            && let Some(cb) = self.renderer.solid_brush(content_bg)
            && let Ok(br) = cb.cast::<ID2D1Brush>()
        {
            // SAFETY: Drawing content layer surface fill.
            unsafe {
                ctx.FillRectangle(&to_d2d_rect(self.current_rects.content), &br);
            }
        }

        let mut icon_cache = self.icon_cache.take();
        let mut thumb_cache = self.thumbnail_cache.take();
        if let Some(tc) = thumb_cache.as_ref() {
            tc.begin_frame();
        }
        // Step 3: Left Navigation Sidebar (directly over translucent Mica Alt) + right hairline divider.
        if self.current_rects.sidebar.width() > 0.0 {
            self.sidebar.render(
                &ctx,
                &mut self.renderer,
                &theme,
                self.current_rects.sidebar,
                icon_cache.as_mut(),
            );
            if let Some(div) = self
                .renderer
                .solid_brush(to_d2d_color(theme.divider_subtle))
                && let Ok(br) = div.cast::<ID2D1Brush>()
            {
                let sb_div = D2D_RECT_F {
                    left: self.current_rects.sidebar.right - 1.0,
                    top: self.current_rects.sidebar.top,
                    right: self.current_rects.sidebar.right,
                    bottom: self.current_rects.sidebar.bottom,
                };
                // SAFETY: Drawing sidebar right-edge hairline divider.
                unsafe {
                    ctx.FillRectangle(&sb_div, &br);
                }
            }
        }

        match effective_view_kind {
            ExplorerViewKind::Home => {
                self.home_view
                    .render(&ctx, &mut self.renderer, &theme, icon_cache.as_mut());
            }
            ExplorerViewKind::ThisPc => {
                self.this_pc_view
                    .render(&ctx, &mut self.renderer, &theme, icon_cache.as_mut());
            }
            ExplorerViewKind::Gallery => {
                self.gallery_view.render(
                    &ctx,
                    &mut self.renderer,
                    &theme,
                    thumb_cache.as_mut(),
                    icon_cache.as_mut(),
                );
            }
            ExplorerViewKind::DiskMap => {
                if self.storage_scan_delivery.has_pending_update() {
                    let _ = self.drain_storage_scan_delivery();
                }
                self.disk_map
                    .render(&mut self.renderer, &theme, self.dark_theme);
            }
            ExplorerViewKind::StorageAnalysis => {
                if self.storage_scan_delivery.has_pending_update() {
                    let _ = self.drain_storage_scan_delivery();
                }
                self.storage_analysis
                    .render(&mut self.renderer, &theme, self.dark_theme);
            }
            ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                if split_active {
                    self.panes[0].file_list.set_focused(pane_idx == 0);
                    self.panes[1].file_list.set_focused(pane_idx == 1);
                    self.panes[0].file_list.render(
                        &mut self.renderer,
                        &ctx,
                        self.left_pane_rect,
                        &theme,
                        icon_cache.as_mut(),
                        thumb_cache.as_mut(),
                        self.dark_theme,
                    );
                    if let Some(div) = self
                        .renderer
                        .solid_brush(to_d2d_color(theme.divider_subtle))
                        && let Ok(br) = div.cast::<ID2D1Brush>()
                    {
                        let mid_x = (self.left_pane_rect.right + self.right_pane_rect.left) * 0.5;
                        let div_r = D2D_RECT_F {
                            left: mid_x - 0.5,
                            top: self.content_rect.top,
                            right: mid_x + 1.0,
                            bottom: self.content_rect.bottom,
                        };
                        // SAFETY: Drawing split-pane divider.
                        unsafe {
                            ctx.FillRectangle(&div_r, &br);
                        }
                    }
                    self.panes[1].file_list.render(
                        &mut self.renderer,
                        &ctx,
                        self.right_pane_rect,
                        &theme,
                        icon_cache.as_mut(),
                        thumb_cache.as_mut(),
                        self.dark_theme,
                    );
                } else {
                    self.panes[0]
                        .file_list
                        .set_focused(self.focus_region == FocusRegion::CenterView);
                    self.panes[0].file_list.render(
                        &mut self.renderer,
                        &ctx,
                        self.left_pane_rect,
                        &theme,
                        icon_cache.as_mut(),
                        thumb_cache.as_mut(),
                        self.dark_theme,
                    );
                }
            }
        }

        if self.inspector_mode != InspectorPaneMode::None {
            self.inspector.render(
                &ctx,
                &mut self.renderer,
                &theme,
                self.current_rects.inspector,
                self.inspector_mode,
                icon_cache.as_mut(),
                thumb_cache.as_mut(),
            );
        }

        let active_p = self.workspace.active_pane_index().min(1);
        let disp_mode = self.panes[active_p].file_list.display_mode();
        self.chrome.render(
            &mut self.renderer,
            &ctx,
            &theme,
            &self.current_rects,
            &tabs,
            &display_p,
            effective_view_kind,
            &search_state,
            &status,
            can_back,
            can_fwd,
            can_up,
            has_sel,
            can_paste,
            split_active,
            self.inspector_mode,
            disp_mode,
            is_zoomed,
            self.window_active,
        );
        // Drawing is when the toolbar learns which buttons are enabled.
        if self.uia_client_active() {
            self.mark_or_refresh_uia_structure(false);
        }

        self.icon_cache = icon_cache;
        self.thumbnail_cache = thumb_cache;

        self.renderer.end_frame();
        if !self.renderer.has_device() {
            // Nothing was shown, so this frame has to be drawn again.
            self.request_repaint();
        }
        if self.renderer.consume_device_recreated() {
            if let Some(ic) = self.icon_cache.as_ref() {
                ic.flush();
            }
            if let Some(tc) = self.thumbnail_cache.as_ref() {
                tc.flush();
            }
            self.panes[0].file_list.on_device_lost();
            self.panes[1].file_list.on_device_lost();
            self.inspector.clear_preview_bitmap();
            self.disk_map.clear_device_resources();
            self.storage_analysis.clear_device_resources();
            self.request_repaint();
        }
    }

    #[must_use]
    fn uia_client_active(&self) -> bool {
        self.uia_client_requested || self.uia_advised.has_any_listeners()
    }

    #[must_use]
    fn pane_location_path(&self, pane_idx: usize) -> String {
        if let Some(ctx) = self.workspace.pane_context(pane_idx) {
            location_of(ctx).path().to_owned()
        } else {
            location_of(self.workspace.active_context())
                .path()
                .to_owned()
        }
    }

    #[must_use]
    fn compute_active_file_list_focus_key(
        &self,
        pane_idx: usize,
        container_path: &str,
    ) -> Option<UiaNodeKey> {
        let list_focused = match self.focus_region {
            FocusRegion::CenterView => pane_idx == 0 || !self.workspace.is_dual_pane(),
            FocusRegion::SplitRightView => self.workspace.is_dual_pane() && pane_idx == 1,
            FocusRegion::Sidebar | FocusRegion::Inspector => false,
        };
        if !list_focused {
            return None;
        }
        self.panes[pane_idx]
            .file_list
            .uia_focused_key(pane_idx as i32, container_path)
    }

    #[must_use]
    fn current_uia_signature(&self) -> UiaPublishedSignature {
        let view_kind = self.effective_active_view_kind();
        let pane_idx = self.workspace.active_pane_index().min(1);
        let loc_path = self.pane_location_path(pane_idx);
        let scope_hash = self.panes[pane_idx]
            .file_list
            .uia_scope_hash(pane_idx as i32, &loc_path);
        let view_code = match view_kind {
            ExplorerViewKind::Home => 0,
            ExplorerViewKind::ThisPc => 1,
            ExplorerViewKind::Folder => 2,
            ExplorerViewKind::Search => 3,
            ExplorerViewKind::Gallery => 4,
            ExplorerViewKind::DiskMap => 5,
            ExplorerViewKind::StorageAnalysis => 6,
        };
        let insp_code = match self.inspector_mode {
            InspectorPaneMode::None => 0,
            InspectorPaneMode::Details => 1,
            InspectorPaneMode::Preview => 2,
        };
        UiaPublishedSignature {
            view_kind: view_code,
            pane_idx,
            pane_epoch: self.panes[pane_idx].pane_epoch,
            list_revision: self.panes[pane_idx].file_list.uia_structure_revision(),
            search_mode: self.panes[pane_idx].search_state.active,
            scope_hash,
            inspector_mode: insp_code,
            tab_count: self.workspace.tab_count(),
            active_tab: self.workspace.active_tab_index(),
            enabled_buttons: self.chrome.uia_enabled_buttons(),
            window_w_tenths: (self.current_rects.window.width() * 10.0).round() as i32,
            window_h_tenths: (self.current_rects.window.height() * 10.0).round() as i32,
            content_tenths: [
                self.current_rects.content.left,
                self.current_rects.content.top,
                self.current_rects.content.right,
                self.current_rects.content.bottom,
            ]
            .map(|edge| (edge * 10.0).round() as i32),
            dpi: (dpi_scale_for_window(self.hwnd) * 96.0).round() as u32,
        }
    }

    fn mark_or_refresh_uia_structure(&mut self, force: bool) {
        if !self.uia_client_active() {
            self.uia_tree_dirty = true;
            return;
        }
        let sig = self.current_uia_signature();
        if !force && !self.uia_tree_dirty && self.uia_last_published == Some(sig) {
            return;
        }
        self.refresh_uia_tree();
    }

    fn sync_uia_selection_and_focus(&mut self) {
        if !self.uia_client_active() {
            self.uia_tree_dirty = true;
            return;
        }
        let view_kind = self.effective_active_view_kind();
        if matches!(
            view_kind,
            ExplorerViewKind::Folder | ExplorerViewKind::Search
        ) {
            let sig = self.current_uia_signature();
            if !self.uia_tree_dirty && self.uia_last_published == Some(sig) {
                let pane_idx = self.workspace.active_pane_index().min(1);
                let loc_path = self.pane_location_path(pane_idx);
                let list_key = self.panes[pane_idx]
                    .file_list
                    .uia_list_key(pane_idx as i32, &loc_path);
                let selected_keys = self.panes[pane_idx]
                    .file_list
                    .uia_selected_keys(pane_idx as i32, &loc_path);
                let focus_key = self.compute_active_file_list_focus_key(pane_idx, &loc_path);
                if self
                    .uia_snapshot
                    .update_selection_and_focus(list_key, &selected_keys, focus_key)
                {
                    return;
                }
            }
        }
        self.refresh_uia_tree();
    }

    fn refresh_uia_tree(&mut self) {
        let dpi_scale = dpi_scale_for_window(self.hwnd);
        let root_key = UiaNodeKey::root();
        let mut nodes = Vec::new();
        let tabs = self.build_tab_infos();
        let status = self.build_status_info();

        let chrome_key = self
            .chrome
            .collect_uia_nodes(root_key, &tabs, &status, &mut nodes);
        let sidebar_key = (!self.workspace.state().sidebar_collapsed)
            .then(|| self.sidebar.collect_uia_nodes(root_key, &mut nodes));

        let view_kind = self.effective_active_view_kind();
        let pane_idx = self.workspace.active_pane_index().min(1);
        let loc_path = self.pane_location_path(pane_idx);
        let mut root_children = vec![chrome_key];
        root_children.extend(sidebar_key);
        let mut focus_key = None;

        match view_kind {
            ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                let list_key = self.panes[pane_idx].file_list.collect_uia_nodes(
                    root_key,
                    pane_idx as i32,
                    &loc_path,
                    &mut nodes,
                );
                root_children.push(list_key);
                focus_key = self.compute_active_file_list_focus_key(pane_idx, &loc_path);
            }
            ExplorerViewKind::Home | ExplorerViewKind::ThisPc | ExplorerViewKind::Gallery => {
                let mut surf_nodes = Vec::new();
                let mut fk = None;
                match view_kind {
                    ExplorerViewKind::Home => {
                        self.home_view.collect_uia_nodes(&mut surf_nodes, &mut fk)
                    }
                    ExplorerViewKind::ThisPc => {
                        self.this_pc_view
                            .collect_uia_nodes(&mut surf_nodes, &mut fk);
                    }
                    ExplorerViewKind::Gallery => {
                        self.gallery_view
                            .collect_uia_nodes(&mut surf_nodes, &mut fk);
                    }
                    _ => {}
                }
                convert_surface_nodes(
                    UiaSurfaceNamespace::Home,
                    root_key,
                    &surf_nodes,
                    fk.as_deref(),
                    &mut nodes,
                    &mut root_children,
                    &mut focus_key,
                );
            }
            ExplorerViewKind::DiskMap | ExplorerViewKind::StorageAnalysis => {
                let k = UiaNodeKey::new(
                    UiaSurfaceNamespace::Treemap,
                    uia_hash_str("storage:view"),
                    0,
                );
                root_children.push(k);
                nodes.push(UiaNodeDescriptor {
                    key: k,
                    control_type: 50033,
                    name: if view_kind == ExplorerViewKind::DiskMap {
                        "Disk Map".to_owned()
                    } else {
                        "Storage Analysis".to_owned()
                    },
                    automation_id: "StorageView".to_owned(),
                    bounds_dip: self.content_rect,
                    parent: Some(root_key),
                    ..Default::default()
                });
            }
        }

        if self.inspector_mode != InspectorPaneMode::None {
            let mut surf = Vec::new();
            self.inspector
                .collect_uia_nodes(&mut surf, self.inspector_mode);
            let mut ignored = None;
            convert_surface_nodes(
                UiaSurfaceNamespace::Inspector,
                root_key,
                &surf,
                None,
                &mut nodes,
                &mut root_children,
                &mut ignored,
            );
        }

        let root_desc = UiaNodeDescriptor {
            key: root_key,
            control_type: 50032,
            name: "FastFiles".to_owned(),
            automation_id: "FastFiles.Root".to_owned(),
            bounds_dip: self.current_rects.window,
            is_keyboard_focusable: true,
            children: root_children,
            ..Default::default()
        };

        self.uia_snapshot
            .replace_tree(dpi_scale, root_desc, nodes, focus_key);
        self.uia_tree_dirty = false;
        self.uia_last_published = Some(self.current_uia_signature());
    }

    fn notify_uia_event(&self, kind: UiaEventKind) {
        if !self.uia_client_active() || !self.uia_router.has_sink() {
            return;
        }
        let loc = location_of(self.workspace.active_context());
        let vk = location_to_view_kind(&loc);
        let pane_idx = self.workspace.active_pane_index().min(1);
        let row = self.panes[pane_idx]
            .file_list
            .focused_index()
            .map_or(-1, |i| i as i32);
        self.uia_router.notify(&UiaEventNotification {
            kind,
            pane: pane_idx as i32,
            row,
            home: vk == ExplorerViewKind::Home,
            search: self.panes[pane_idx].search_state.active,
            treemap: matches!(
                vk,
                ExplorerViewKind::DiskMap | ExplorerViewKind::StorageAnalysis
            ),
            ..Default::default()
        });
    }

    fn process_uia_mutations(&mut self) {
        let muts = self.uia_channel.drain_posted();
        if muts.is_empty() {
            return;
        }
        let prev_pane = self.workspace.active_pane_index().min(1);
        let tabs = self.build_tab_infos();
        let mut any_changed = false;
        let mut structure_changed = false;
        let mut last_event: Option<UiaEventKind> = None;

        for posted in muts {
            if posted
                .source
                .is_some_and(|(key, generation)| !self.uia_snapshot.is_same_since(key, generation))
            {
                continue;
            }
            match posted.mutation {
                UiaQueuedMutation::Browse(req) => {
                    if req.owner_lifetime.as_ref().is_some_and(|l| !l.is_alive())
                        || req
                            .fragment_lifetime
                            .as_ref()
                            .is_some_and(|l| !l.is_alive())
                    {
                        continue;
                    }
                    let pane = (req.pane.max(0) as usize).min(1);
                    let pane_path = self.pane_location_path(pane);
                    let expected_scope = self.panes[pane]
                        .file_list
                        .uia_scope_hash(pane as i32, &pane_path);
                    if req.path_hash != expected_scope {
                        continue;
                    }
                    // Never fall back to raw row index: a deleted row must never mutate its replacement.
                    let target_idx = self.panes[pane]
                        .file_list
                        .index_for_uia_identity(req.item_hash);
                    if let Some(idx) = target_idx {
                        match req.kind {
                            ff_ui_core::uia::UiaBrowseActionKind::Select => {
                                self.panes[pane].file_list.select_index(idx, true);
                                last_event = Some(UiaEventKind::SelectionInvalidated);
                            }
                            ff_ui_core::uia::UiaBrowseActionKind::AddSelection => {
                                self.panes[pane].file_list.add_to_selection(idx);
                                last_event = Some(UiaEventKind::ElementAddedToSelection);
                            }
                            ff_ui_core::uia::UiaBrowseActionKind::RemoveSelection => {
                                self.panes[pane].file_list.remove_from_selection(idx);
                                last_event = Some(UiaEventKind::ElementRemovedFromSelection);
                            }
                            ff_ui_core::uia::UiaBrowseActionKind::FocusItem => {
                                if self.workspace.is_dual_pane()
                                    && self.workspace.active_pane_index().min(1) != pane
                                {
                                    self.workspace.activate_pane(pane);
                                    structure_changed = true;
                                }
                                self.focus_region = if pane == 1 {
                                    FocusRegion::SplitRightView
                                } else {
                                    FocusRegion::CenterView
                                };
                                self.panes[pane].file_list.set_focus_index(idx);
                                last_event = Some(UiaEventKind::FocusChanged);
                            }
                            ff_ui_core::uia::UiaBrowseActionKind::ScrollItem => {
                                self.panes[pane].file_list.ensure_index_visible(idx);
                                structure_changed = true;
                            }
                            ff_ui_core::uia::UiaBrowseActionKind::Invoke => {
                                self.panes[pane].file_list.invoke_index(idx);
                                last_event = Some(UiaEventKind::Invoked);
                                structure_changed = true;
                            }
                            ff_ui_core::uia::UiaBrowseActionKind::FocusRoot
                            | ff_ui_core::uia::UiaBrowseActionKind::FocusColumn
                            | ff_ui_core::uia::UiaBrowseActionKind::FocusPane => {
                                if self.workspace.is_dual_pane()
                                    && self.workspace.active_pane_index().min(1) != pane
                                {
                                    self.workspace.activate_pane(pane);
                                    structure_changed = true;
                                }
                                self.focus_region = if pane == 1 {
                                    FocusRegion::SplitRightView
                                } else {
                                    FocusRegion::CenterView
                                };
                                last_event = Some(UiaEventKind::FocusChanged);
                            }
                        }
                        any_changed = true;
                    }
                }
                UiaQueuedMutation::Home(req) => match req.kind {
                    ff_ui_core::uia::UiaHomeActionKind::InvokeItem => {
                        if self
                            .home_view
                            .invoke_uia_item(req.section_kind, req.index_in_section)
                        {
                            last_event = Some(UiaEventKind::Invoked);
                            structure_changed = true;
                            any_changed = true;
                        }
                    }
                    ff_ui_core::uia::UiaHomeActionKind::ClearSection => {
                        structure_changed = true;
                        any_changed = true;
                    }
                },
                UiaQueuedMutation::List {
                    pane,
                    scope_hash,
                    index: _,
                    identity,
                    action,
                } => {
                    let pane_idx = (pane.max(0) as usize).min(1);
                    let pane_path = self.pane_location_path(pane_idx);
                    let expected_scope = self.panes[pane_idx]
                        .file_list
                        .uia_scope_hash(pane_idx as i32, &pane_path);
                    if scope_hash != expected_scope
                        || self.workspace.active_pane_index().min(1) != pane_idx
                    {
                        continue;
                    }
                    // Never fall back to raw index: stale search actions must fail safely.
                    let target = self.panes[pane_idx]
                        .file_list
                        .index_for_uia_identity(identity);
                    if let Some(idx) = target {
                        match action {
                            0 => {
                                self.panes[pane_idx].file_list.select_index(idx, true);
                                last_event = Some(UiaEventKind::SelectionInvalidated);
                            }
                            1 => {
                                self.panes[pane_idx].file_list.remove_from_selection(idx);
                                last_event = Some(UiaEventKind::ElementRemovedFromSelection);
                            }
                            2 => {
                                self.panes[pane_idx].file_list.set_focus_index(idx);
                                last_event = Some(UiaEventKind::FocusChanged);
                            }
                            3 => {
                                self.panes[pane_idx].file_list.ensure_index_visible(idx);
                                structure_changed = true;
                            }
                            _ => {
                                self.panes[pane_idx].file_list.invoke_index(idx);
                                last_event = Some(UiaEventKind::Invoked);
                                structure_changed = true;
                            }
                        }
                        any_changed = true;
                    }
                }
                UiaQueuedMutation::ListHeader { index, .. } => {
                    let pane_idx = self.workspace.active_pane_index().min(1);
                    self.panes[pane_idx].file_list.sort_by_column_index(index);
                    last_event = Some(UiaEventKind::Invoked);
                    structure_changed = true;
                    any_changed = true;
                }
                UiaQueuedMutation::Node { key, kind } => match key.namespace {
                    UiaSurfaceNamespace::Root => {
                        if kind == UiaNodeMutationKind::SetFocus && !self.hwnd.0.is_null() {
                            // SAFETY: Focusing root window on UIA SetFocus.
                            unsafe {
                                let _ = SetFocus(Some(self.hwnd));
                            }
                            last_event = Some(UiaEventKind::FocusChanged);
                            any_changed = true;
                        }
                    }
                    UiaSurfaceNamespace::Chrome => {
                        if self.chrome.handle_uia_action(key.item_hash, &tabs, kind) {
                            last_event = Some(UiaEventKind::Invoked);
                            structure_changed = true;
                            any_changed = true;
                        }
                    }
                    UiaSurfaceNamespace::Sidebar => {
                        if kind == UiaNodeMutationKind::SetFocus {
                            self.focus_region = FocusRegion::Sidebar;
                        }
                        if self.sidebar.handle_uia_action(key.item_hash, kind) {
                            last_event = Some(match kind {
                                UiaNodeMutationKind::Expand | UiaNodeMutationKind::Collapse => {
                                    UiaEventKind::StructureChanged
                                }
                                UiaNodeMutationKind::SetFocus => UiaEventKind::FocusChanged,
                                UiaNodeMutationKind::Select => UiaEventKind::SelectionInvalidated,
                                _ => UiaEventKind::Invoked,
                            });
                            structure_changed = true;
                            any_changed = true;
                        }
                    }
                    UiaSurfaceNamespace::Browse => {
                        let pane_idx = self.workspace.active_pane_index().min(1);
                        let pane_path = self.pane_location_path(pane_idx);
                        let expected_scope = self.panes[pane_idx]
                            .file_list
                            .uia_scope_hash(pane_idx as i32, &pane_path);
                        if key.scope_hash != expected_scope {
                            continue;
                        }
                        if let Some(idx) = self.panes[pane_idx]
                            .file_list
                            .index_for_uia_identity(key.item_hash)
                        {
                            match kind {
                                UiaNodeMutationKind::Select => {
                                    self.panes[pane_idx].file_list.select_index(idx, true);
                                    last_event = Some(UiaEventKind::SelectionInvalidated);
                                }
                                UiaNodeMutationKind::AddToSelection => {
                                    self.panes[pane_idx].file_list.add_to_selection(idx);
                                    last_event = Some(UiaEventKind::ElementAddedToSelection);
                                }
                                UiaNodeMutationKind::RemoveFromSelection => {
                                    self.panes[pane_idx].file_list.remove_from_selection(idx);
                                    last_event = Some(UiaEventKind::ElementRemovedFromSelection);
                                }
                                UiaNodeMutationKind::ScrollIntoView => {
                                    self.panes[pane_idx].file_list.ensure_index_visible(idx);
                                    structure_changed = true;
                                }
                                UiaNodeMutationKind::SetFocus => {
                                    self.panes[pane_idx].file_list.set_focus_index(idx);
                                    last_event = Some(UiaEventKind::FocusChanged);
                                }
                                UiaNodeMutationKind::Invoke | UiaNodeMutationKind::Expand => {
                                    self.panes[pane_idx].file_list.invoke_index(idx);
                                    last_event = Some(UiaEventKind::Invoked);
                                    structure_changed = true;
                                }
                                UiaNodeMutationKind::Collapse => {}
                            }
                            any_changed = true;
                        }
                    }
                    UiaSurfaceNamespace::Home => {
                        let handled = self.home_view.handle_uia_action(key.scope_hash, kind)
                            || self.this_pc_view.handle_uia_action(key.scope_hash, kind)
                            || self.gallery_view.handle_uia_action(key.scope_hash, kind);
                        if handled {
                            last_event = Some(UiaEventKind::Invoked);
                            structure_changed = true;
                            any_changed = true;
                        }
                    }
                    UiaSurfaceNamespace::Inspector => {
                        if self.inspector.handle_uia_action(key.scope_hash, kind) {
                            last_event = Some(UiaEventKind::Invoked);
                            structure_changed = true;
                            any_changed = true;
                        }
                    }
                    UiaSurfaceNamespace::Treemap => {
                        if kind == UiaNodeMutationKind::SetFocus {
                            self.focus_region = FocusRegion::CenterView;
                            last_event = Some(UiaEventKind::FocusChanged);
                            any_changed = true;
                        }
                    }
                },
            }
        }
        if self.workspace.active_pane_index().min(1) != prev_pane {
            self.on_active_pane_changed();
        }
        self.drain_actions();
        if any_changed {
            if structure_changed {
                self.mark_or_refresh_uia_structure(true);
            } else {
                self.sync_uia_selection_and_focus();
            }
            if let Some(ev) = last_event {
                self.notify_uia_event(ev);
            }
            self.request_repaint();
        }
    }

    fn request_repaint(&mut self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: Invalidating client area to schedule `WM_PAINT`.
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    fn set_transient_status(&mut self, msg: &str) {
        self.transient_status = msg.to_owned();
        if !self.hwnd.0.is_null() {
            // SAFETY: Scheduling transient status banner clear after 3.5 seconds.
            unsafe {
                let _ = SetTimer(Some(self.hwnd), K_TIMER_NOTICE_CLEAR, 3500, None);
            }
        }
        self.request_repaint();
    }

    fn pinned_paths(&self) -> Vec<String> {
        let bookmarks = &self.workspace.state().bookmarks;
        bookmarks.iter().map(|b| b.path.clone()).collect()
    }

    fn refresh_drives(&mut self) {
        self.drives = query_all_drive_metadata();
        self.sidebar.set_drives(self.drives.clone());
        self.this_pc_view.set_drives(self.drives.clone());
    }

    /// Shows the current pinned and recent folders in the sidebar and on Home.
    fn refresh_places(&mut self) {
        self.sidebar.refresh(&self.pinned_paths());
        self.fill_home();
    }

    fn fill_home(&mut self) {
        self.home_view.populate_defaults(
            &self.pinned_paths(),
            &self.workspace.recent_folders_for_home(12),
            &[],
        );
    }

    fn save_session(&mut self, scope: SaveScope) {
        let Some(path) = session_store::session_file() else {
            return;
        };
        if scope == SaveScope::Closing {
            if self.settings.restore_previous_session {
                self.workspace.capture_open_tabs_for_persistence();
            } else {
                self.workspace.state_mut().open_tabs.clear();
            }
            if let Some((rect, maximized)) = window_placement(self.hwnd) {
                self.workspace.set_window_geometry(
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    maximized,
                );
            }
        }
        if session_store::save(path, &mut self.workspace, scope) {
            if scope != SaveScope::Closing {
                announce_session_change(self.hwnd, scope == SaveScope::RecentsCleared);
            }
        } else if scope != SaveScope::Closing {
            self.set_transient_status("Could not save your pinned and recent folders.");
        }
    }

    fn close_window(&mut self) {
        // With other windows still open, theirs is the session to come back to.
        let is_last = ACTIVE_WINDOW_COUNT.load(Ordering::Acquire) <= 1;
        self.save_session(if is_last {
            SaveScope::Closing
        } else {
            SaveScope::Shared
        });
        if !self.hwnd.0.is_null() {
            // SAFETY: Closing top-level shell window.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    fn on_destroy(&mut self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: Revoking OLE drop target and timers on `WM_DESTROY`.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), K_TIMER_NOTICE_CLEAR);
                let _ = KillTimer(Some(self.hwnd), K_TIMER_DRIVES_CHANGED);
                let _ = KillTimer(Some(self.hwnd), K_TIMER_RENDER_RETRY);
                let _ = KillTimer(Some(self.hwnd), K_TIMER_MARQUEE_SCROLL);
                let _ = KillTimer(Some(self.hwnd), K_TIMER_STORAGE_SCAN_POLL);
                let _ = KillTimer(Some(self.hwnd), K_TIMER_WORKER_DELIVERY_POLL);
                let _ = RevokeDragDrop(self.hwnd);
            }
        }
        self.marquee_timer_active = false;
        self.drop_target = None;
        self.preview_delivery.close();
        self.active_preview_req_id = 0;
        self.active_preview_path.clear();
        self.active_preview_revision = None;
        self.preview_host.clear();
        self.quick_look.close();
        self.storage_scan_delivery.destroy();
        self.scanner.cancel_and_detach();
        self.archive_worker.cancel_and_join();
        self.gallery_view.stop_scan();
        if let Some(ic) = self.icon_cache.as_ref() {
            ic.flush();
        }
        if let Some(tc) = self.thumbnail_cache.as_ref() {
            tc.flush();
        }
        self.icon_cache = None;
        self.thumbnail_cache = None;
        self.command_palette = None;
        self.settings_dialog = None;
        self.inspector.clear_preview_bitmap();
        self.disk_map.clear_device_resources();
        self.storage_analysis.clear_device_resources();
        if let Some(ctx) = self.renderer.device_context() {
            // SAFETY: Detaching D2D target bitmap and flushing GPU commands before renderer drop.
            unsafe {
                ctx.SetTarget(None);
                let _ = ctx.Flush(None, None);
            }
        }
        self.renderer.trim_memory();
        self.renderer = D2DRenderer::new();
        self.cancel_pane_search_work(0);
        self.cancel_pane_search_work(1);
        self.local_search_delivery.destroy();
        if let Some(coord) = self.local_search.take() {
            coord.shutdown();
        }
        if let Some(worker) = self.folder_worker.take() {
            worker.shutdown();
        }
        self.chrome.shutdown();
        self.file_ops.stop();
        self.engine.stop();

        disconnect_uia_provider(&self.uia_owner_state, self.uia_root_simple.as_ref());
        self.uia_channel.clear();

        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_PREVIEW_READY, |_| {});
        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_FILE_OPERATION_EVENT, |m| {
            if m.lParam.0 != 0 {
                // SAFETY: `FileOperations` boxed `FileOpPostedEvent` into `LPARAM`.
                unsafe {
                    drop(Box::from_raw(m.lParam.0 as *mut FileOpPostedEvent));
                }
            }
        });
        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_FILE_OPERATION_CONFLICT, |m| {
            if m.lParam.0 != 0 {
                // SAFETY: `FileOperations` boxed `Arc<FileOperationConflictQuestion>` into `LPARAM`.
                unsafe {
                    drop(Box::from_raw(
                        m.lParam.0 as *mut Arc<FileOperationConflictQuestion>,
                    ));
                }
            }
        });
        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_STORAGE_SCAN_EVENT, |_| {});
        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_ARCHIVE_DONE, |m| {
            if m.lParam.0 != 0 {
                // SAFETY: `ArchiveWorker` callback boxed `ArchiveOperationResult` into `LPARAM`.
                unsafe {
                    drop(Box::from_raw(m.lParam.0 as *mut ArchiveOperationResult));
                }
            }
        });
        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_ENGINE_SEARCH_READY, |m| {
            if m.lParam.0 != 0 {
                // SAFETY: Search callback boxed `(usize, IndexedSearchResponse)` into `LPARAM`.
                unsafe {
                    drop(Box::from_raw(
                        m.lParam.0 as *mut (usize, IndexedSearchResponse),
                    ));
                }
            }
        });
        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_LOCAL_SEARCH_READY, |_| {});
        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_ENGINE_FOLDER_AGGREGATE, |m| {
            if m.lParam.0 != 0 {
                // SAFETY: Aggregate callback boxed `FolderAggregateResultMsg` into `LPARAM`.
                unsafe {
                    drop(Box::from_raw(m.lParam.0 as *mut FolderAggregateResultMsg));
                }
            }
        });
        drain_owned_messages_on_destroy(self.hwnd, K_WM_APP_ENGINE_DIRECTORY_ERROR, |m| {
            if m.lParam.0 != 0 {
                // SAFETY: DirectoryError callback boxed `DirectoryErrorMsg` into `LPARAM`.
                unsafe {
                    drop(Box::from_raw(m.lParam.0 as *mut DirectoryErrorMsg));
                }
            }
        });
        // Never perform an unconditional close-time full save of `self.settings`:
        // settings mutations commit deliberately via serialized field-level patches (E1).
        unregister_global_shell_hwnd(self.hwnd);

        let remaining = ACTIVE_WINDOW_COUNT
            .fetch_sub(1, Ordering::AcqRel)
            .saturating_sub(1);
        if remaining == 0 {
            // SAFETY: Last main shell window destroyed; terminate message loop.
            unsafe {
                PostQuitMessage(0);
            }
        }

        // Code that was running when the window went away finds nothing left to act on.
        if let Ok(mut actions) = self.actions.lock() {
            actions.clear();
        }
        self.hwnd = HWND::default();
    }

    fn dip_from_lparam(&self, lparam: LPARAM) -> (f32, f32) {
        let px_x = ((lparam.0 as usize & 0xFFFF) as u16) as i16 as f32;
        let px_y = (((lparam.0 as usize >> 16) & 0xFFFF) as u16) as i16 as f32;
        let scale = self.renderer.dpi_scale().max(1.0);
        (px_x / scale, px_y / scale)
    }

    fn screen_point_from_lparam(&self, lparam: LPARAM) -> ScreenPoint {
        let px_x = ((lparam.0 as usize & 0xFFFF) as u16) as i16 as i32;
        let px_y = (((lparam.0 as usize >> 16) & 0xFFFF) as u16) as i16 as i32;
        let mut pt = POINT { x: px_x, y: px_y };
        // SAFETY: Translating client mouse coordinates to screen coordinates for popup menus.
        unsafe {
            let _ = ClientToScreen(self.hwnd, &mut pt);
        }
        ScreenPoint { x: pt.x, y: pt.y }
    }

    fn show_new_popup_menu(&mut self, pt: ScreenPoint) {
        self.show_simple_menu(
            pt,
            &[
                (1, "New folder"),
                (2, "New text document"),
                (3, "Open terminal here"),
            ],
            |shell, id| match id {
                1 => shell.create_new_folder_prompt(),
                2 => shell.create_new_text_document(),
                3 => shell.execute_command_id("file.open_terminal"),
                _ => {}
            },
        );
    }

    fn show_sort_popup_menu(&mut self, pt: ScreenPoint) {
        self.show_simple_menu(
            pt,
            &[(1, "Name"), (2, "Date modified"), (3, "Type"), (4, "Size")],
            |shell, id| {
                let field = match id {
                    1 => ExplorerSortField::Name,
                    2 => ExplorerSortField::DateModified,
                    3 => ExplorerSortField::Type,
                    4 => ExplorerSortField::Size,
                    _ => return,
                };
                let pane_idx = shell.workspace.active_pane_index().min(1);
                let cur_field = shell.panes[pane_idx].file_list.sort_field();
                let asc = if cur_field == field {
                    !shell.panes[pane_idx].file_list.sort_ascending()
                } else {
                    true
                };
                shell.execute_action(ShellAction::SortChanged(field, asc));
            },
        );
    }

    fn show_view_popup_menu(&mut self, pt: ScreenPoint) {
        self.show_simple_menu(
            pt,
            &[
                (1, "Extra large icons"),
                (2, "Large icons"),
                (3, "Medium icons"),
                (4, "Small icons"),
                (5, "List"),
                (6, "Details"),
                (7, "Tiles"),
            ],
            |shell, id| {
                let mode = match id {
                    1 => FileDisplayMode::ExtraLargeIcons,
                    2 => FileDisplayMode::LargeIcons,
                    3 => FileDisplayMode::MediumIcons,
                    4 => FileDisplayMode::SmallIcons,
                    5 => FileDisplayMode::List,
                    6 => FileDisplayMode::Details,
                    7 => FileDisplayMode::Tiles,
                    _ => return,
                };
                shell.execute_action(ShellAction::SetDisplayMode(mode));
            },
        );
    }

    fn show_more_popup_menu(&mut self, pt: ScreenPoint) {
        let selected = self.active_selected_paths();
        let mut items = vec![(1, "Select all")];
        if !selected.is_empty() {
            items.push((5, "Compress to ZIP"));
        }
        if let [only] = selected.as_slice()
            && is_supported_archive_path(only)
        {
            items.push((6, "Extract here"));
        }
        if self.effective_active_view_kind() == ExplorerViewKind::Home {
            items.push((7, "Clear recent folders"));
        }
        items.extend([
            (0, "-"),
            (2, "Disk Map"),
            (3, "Storage Analysis"),
            (8, "Command palette"),
            (4, "Settings"),
        ]);
        self.show_simple_menu(pt, &items, |shell, id| match id {
            5 => shell.compress_selection(),
            6 => shell.extract_selection(),
            7 => shell.execute_command_id("home.clear-recent"),
            8 => shell.execute_command_id("app.command-palette"),
            1 => shell.execute_command_id("edit.select_all"),
            2 => shell.execute_command_id("tools.disk_map"),
            3 => shell.execute_command_id("tools.storage_analysis"),
            4 => shell.open_settings(),
            _ => {}
        });
    }

    fn show_tab_context_menu(&mut self, idx: usize, pt: ScreenPoint) {
        self.show_simple_menu(
            pt,
            &[
                (1, "Duplicate tab"),
                (2, "Close tab"),
                (3, "Close other tabs"),
            ],
            |shell, id| match id {
                1 => {
                    if shell.workspace.duplicate_tab(idx) {
                        shell.clear_all_searches();
                        shell.invalidate_all_pane_async_work();
                        shell.sync_ui_to_active_context(true);
                    }
                }
                2 => shell.execute_action(ShellAction::CloseTab(idx)),
                3 if shell.workspace.close_other_tabs(idx) => {
                    shell.clear_all_searches();
                    shell.invalidate_all_pane_async_work();
                    shell.sync_ui_to_active_context(true);
                }
                _ => {}
            },
        );
    }

    fn show_breadcrumb_popup(&mut self, path: &str, pt: ScreenPoint) {
        if path == "This PC" {
            let drives = self
                .drives
                .iter()
                .map(|drive| (drive.display_name(), drive.root_path.clone()))
                .collect();
            self.show_navigation_menu(drives, pt);
            return;
        }
        let wide_pat = extended_length_path_wide(&join_path(path, "*"));
        let mut ffd = windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW::default();
        let mut subdirs: Vec<(String, String)> = Vec::new();
        // SAFETY: Reading immediate subdirectories for breadcrumb chevron menu.
        if let Ok(h) = unsafe {
            windows::Win32::Storage::FileSystem::FindFirstFileExW(
                PCWSTR(wide_pat.as_ptr()),
                windows::Win32::Storage::FileSystem::FindExInfoBasic,
                (&raw mut ffd).cast(),
                windows::Win32::Storage::FileSystem::FindExSearchLimitToDirectories,
                None,
                Default::default(),
            )
        } {
            loop {
                let name = ff_ui_win32::util::from_wide_null(&ffd.cFileName);
                if name != "."
                    && name != ".."
                    && (ffd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
                    && (ffd.dwFileAttributes & FILE_ATTRIBUTE_HIDDEN.0) == 0
                {
                    subdirs.push((name.clone(), join_path(path, &name)));
                    if subdirs.len() >= 40 {
                        break;
                    }
                }
                // SAFETY: Advancing valid directory search handle.
                if unsafe { windows::Win32::Storage::FileSystem::FindNextFileW(h, &mut ffd) }
                    .is_err()
                {
                    break;
                }
            }
            // SAFETY: Closing valid directory search handle.
            unsafe {
                let _ = windows::Win32::Storage::FileSystem::FindClose(h);
            }
        }
        self.show_navigation_menu(subdirs, pt);
    }

    /// Shows a menu of `(label, path)` entries and opens the one picked.
    fn show_navigation_menu(&mut self, folders: Vec<(String, String)>, pt: ScreenPoint) {
        if folders.is_empty() {
            return;
        }
        let (labels, targets): (Vec<String>, Vec<String>) = folders.into_iter().unzip();
        let entries: Vec<(u32, &str)> = labels
            .iter()
            .enumerate()
            .map(|(i, name)| ((i + 1) as u32, name.as_str()))
            .collect();
        self.show_simple_menu(pt, &entries, |shell, id| {
            if let Some(target) = targets.get((id as usize).saturating_sub(1)) {
                shell.execute_action(ShellAction::NavigatePath(target.clone()));
            }
        });
    }

    fn show_storage_scope_menu(&mut self, pt: ScreenPoint) {
        let entries: Vec<(u32, String)> = self
            .drives
            .iter()
            .enumerate()
            .map(|(i, d)| ((i + 1) as u32, d.display_name()))
            .collect();
        let borrowed: Vec<(u32, &str)> = entries.iter().map(|(id, s)| (*id, s.as_str())).collect();
        let roots: Vec<String> = self.drives.iter().map(|d| d.root_path.clone()).collect();
        self.show_simple_menu(pt, &borrowed, |shell, id| {
            if let Some(root) = roots.get((id as usize).saturating_sub(1)) {
                let loc = location_of(shell.workspace.active_context());
                let vk = location_to_view_kind(&loc);
                let prefix = if vk == ExplorerViewKind::DiskMap {
                    K_SPECIAL_DISK_MAP_PREFIX
                } else {
                    K_SPECIAL_STORAGE_ANALYSIS_PREFIX
                };
                let norm = normalize_folder_path(root);
                shell.workspace.navigate_path(format!("{prefix}{norm}"));
                shell.sync_storage_views_for_scope(&norm);
                shell.sync_ui_to_active_context(false);
            }
        });
    }

    fn show_simple_menu<F>(&mut self, pt: ScreenPoint, items: &[(u32, &str)], on_pick: F)
    where
        F: FnOnce(&mut Self, u32),
    {
        // SAFETY: Creating a transient Win32 popup menu destroyed immediately after `TrackPopupMenu`.
        let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        for &(id, label) in items {
            if label == "-" {
                // SAFETY: Valid popup menu separator.
                unsafe {
                    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
                }
            } else {
                let w = to_wide_null(label);
                // SAFETY: `w` is NUL-terminated UTF-16.
                unsafe {
                    let _ = AppendMenuW(hmenu, MF_STRING, id as usize, PCWSTR(w.as_ptr()));
                }
            }
        }
        // SAFETY: `TrackPopupMenu` blocks synchronously until user chooses or dismisses.
        let picked = unsafe {
            let _ = SetForegroundWindow(self.hwnd);
            TrackPopupMenu(
                hmenu,
                TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
                pt.x,
                pt.y,
                Some(0),
                self.hwnd,
                None,
            )
            .0 as u32
        };
        // SAFETY: Destroying transient popup menu.
        unsafe {
            let _ = DestroyMenu(hmenu);
        }
        if picked != 0 {
            on_pick(self, picked);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCCREATE {
            let cs = lparam.0 as *const CREATESTRUCTW;
            let raw_ptr = if !cs.is_null() {
                // SAFETY: `lpCreateParams` holds `Box<WindowShell>` raw pointer passed from `CreateWindowExW`.
                unsafe { (*cs).lpCreateParams as isize }
            } else {
                0
            };
            if raw_ptr != 0 {
                UNADOPTED_SHELL_PTRS.with(|set| {
                    set.borrow_mut().remove(&(raw_ptr as usize));
                });
                LIVE_SHELL_HWNDS.with(|set| {
                    set.borrow_mut().insert(hwnd.0 as isize);
                });
                // SAFETY: Storing `WindowShell` pointer on the window instance.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr);
                }
            }
            // SAFETY: Forwarding `WM_NCCREATE` to default proc.
            let res = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            if res.0 == 0 && raw_ptr != 0 {
                LIVE_SHELL_HWNDS.with(|set| {
                    set.borrow_mut().remove(&(hwnd.0 as isize));
                });
                // SAFETY: `WM_NCCREATE` failed before `WM_NCDESTROY` will ever fire; reclaim `Box`.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(raw_ptr as *mut WindowShell));
                }
            }
            return res;
        }

        let in_live = LIVE_SHELL_HWNDS.with(|set| set.borrow().contains(&(hwnd.0 as isize)));
        if !in_live {
            // SAFETY: Window is not in `LIVE_SHELL_HWNDS` (already torn down or unowned).
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }

        // SAFETY: Retrieving `WindowShell` pointer stored during `WM_NCCREATE`.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowShell;
        if ptr.is_null() {
            // SAFETY: No shell instance attached yet or already torn down.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }

        let frame = ShellFrame::enter(ptr);

        if msg == WM_NCDESTROY {
            LIVE_SHELL_HWNDS.with(|set| {
                set.borrow_mut().remove(&(hwnd.0 as isize));
            });
            frame.retire();
            // SAFETY: Detaching the shell so no later message can reach it through the window.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
        }

        // SAFETY: Used only on the UI thread, and `frame` keeps the shell allocated even if
        // the message destroys the window.
        let shell = unsafe { &mut *ptr };
        shell.handle_message(hwnd, msg, wparam, lparam)
    }

    fn handle_message(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if is_wm_getobject_uia_root(msg, lparam)
            && self.uia_owner_state.is_alive()
            && let Some(root) = self.uia_root_simple.clone()
        {
            let first_attach = !self.uia_client_requested;
            self.uia_client_requested = true;
            if first_attach
                || self.uia_tree_dirty
                || self.uia_last_published != Some(self.current_uia_signature())
            {
                self.refresh_uia_tree();
            }
            if let Some(res) =
                handle_wm_getobject(hwnd, msg, wparam, lparam, &self.uia_owner_state, &root)
            {
                return res;
            }
        }

        match msg {
            WM_CREATE => {
                self.on_create(hwnd);
                LRESULT(0)
            }
            WM_NCCALCSIZE => {
                if let Some(res) = handle_wm_nccalcsize(hwnd, wparam, lparam) {
                    res
                } else {
                    // SAFETY: Forwarding standard non-client size calc.
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
            }
            WM_NCHITTEST => {
                let dpi_scale = self.renderer.dpi_scale();
                let dip_w = self.current_rects.window.width();
                let chrome = &self.chrome;
                let rects = &self.current_rects;
                handle_wm_nchittest(hwnd, lparam, dpi_scale, dip_w, |x, y, is_max| {
                    chrome.hit_test_non_client(x, y, rects, is_max)
                })
            }
            WM_NCMOUSEMOVE => {
                let out = handle_wm_ncmousemove(hwnd, wparam, lparam, &mut self.nc_max_state);
                if out.needs_repaint {
                    self.chrome.set_maximize_hovered(self.nc_max_state.hovered);
                    self.chrome.set_maximize_pressed(self.nc_max_state.pressed);
                    self.request_repaint();
                }
                out.lresult
            }
            WM_NCMOUSELEAVE => {
                let out = handle_wm_ncmouseleave(&mut self.nc_max_state);
                if out.needs_repaint {
                    self.chrome.set_maximize_hovered(false);
                    self.chrome.set_maximize_pressed(false);
                    self.request_repaint();
                }
                out.lresult
            }
            WM_NCLBUTTONDOWN => {
                let out = handle_wm_nclbuttondown(hwnd, wparam, lparam, &mut self.nc_max_state);
                if out.needs_repaint {
                    self.chrome.set_maximize_pressed(self.nc_max_state.pressed);
                    self.request_repaint();
                }
                out.lresult
            }
            WM_NCLBUTTONUP => {
                let out = handle_wm_nclbuttonup(hwnd, wparam, lparam, &mut self.nc_max_state);
                if out.needs_repaint {
                    self.chrome.set_maximize_pressed(self.nc_max_state.pressed);
                    self.request_repaint();
                }
                out.lresult
            }
            WM_ERASEBKGND => {
                if self.renderer.mica_active() && !system_high_contrast() && wparam.0 != 0 {
                    let mut rc = RECT::default();
                    // SAFETY: Painting GDI redirection surface black (alpha=0) for DWM Mica Alt.
                    unsafe {
                        let _ = GetClientRect(hwnd, &mut rc);
                        let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                        let _ = FillRect(HDC(wparam.0 as *mut c_void), &rc, brush);
                    }
                }
                LRESULT(1)
            }
            WM_SIZE => {
                let px_w = (lparam.0 as usize & 0xFFFF) as u32;
                let px_h = ((lparam.0 as usize >> 16) & 0xFFFF) as u32;
                if px_w > 0 && px_h > 0 {
                    self.renderer.resize(px_w, px_h);
                    self.recompute_layout();
                    self.mark_or_refresh_uia_structure(false);
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                self.renderer.apply_dpi();
                if lparam.0 != 0 {
                    // SAFETY: `lparam` points to the Windows-suggested DPI rect.
                    let suggested = unsafe { &*(lparam.0 as *const RECT) };
                    // SAFETY: Applying Windows-suggested DPI bounds.
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            suggested.left,
                            suggested.top,
                            suggested.right - suggested.left,
                            suggested.bottom - suggested.top,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                if let Some(ic) = self.icon_cache.as_ref() {
                    ic.flush();
                }
                if let Some(tc) = self.thumbnail_cache.as_ref() {
                    tc.flush();
                }
                if let Some(pal) = self.command_palette.as_mut() {
                    pal.on_dpi_changed();
                }
                if let Some(sd) = self.settings_dialog.as_mut() {
                    sd.on_dpi_changed();
                }
                self.recompute_layout();
                self.mark_or_refresh_uia_structure(false);
                self.request_repaint();
                LRESULT(0)
            }
            WM_DEVICECHANGE => {
                if matches!(
                    wparam.0 as u32,
                    DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE
                ) {
                    // One disk may announce several volumes, so wait for the last of them.
                    // SAFETY: Starting or restarting a timer of this live window.
                    unsafe {
                        let _ = SetTimer(Some(hwnd), K_TIMER_DRIVES_CHANGED, 500, None);
                    }
                }
                // SAFETY: Default handling allows every device event.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_THEMECHANGED | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
                ff_ui_win32::ui_style::invalidate_system_high_contrast_cache();
                self.apply_settings_to_views();
                self.request_repaint();
                LRESULT(0)
            }
            WM_ACTIVATE => {
                let active = (wparam.0 & 0xFFFF) != 0;
                self.window_active = active;
                if !active {
                    self.nc_max_state.hovered = false;
                    self.nc_max_state.pressed = false;
                    self.chrome.set_maximize_hovered(false);
                    self.chrome.set_maximize_pressed(false);
                } else if let Some(sd) = self.settings_dialog.as_ref()
                    && !sd.is_visible()
                {
                    self.reload_settings_from_disk();
                }
                self.request_repaint();
                // Return 0 directly (matching C++ WindowShell): forwarding WM_ACTIVATE to
                // DefWindowProcW causes Windows to paint native caption buttons over our custom frame.
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                // SAFETY: Painting GDI redirection surface black for Mica Alt and committing DirectComposition frame.
                unsafe {
                    let hdc = BeginPaint(hwnd, &mut ps);
                    if self.renderer.mica_active() && !system_high_contrast() && !hdc.0.is_null() {
                        let brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                        let _ = FillRect(hdc, &ps.rcPaint, brush);
                    }
                    self.render_frame();
                    let _ = EndPaint(hwnd, &ps);
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let handled_chrome = self.chrome.handle_command(wparam, lparam);
                self.chrome.process_pending_edit_actions();
                self.panes[0].file_list.process_pending_rename_actions();
                self.panes[1].file_list.process_pending_rename_actions();
                self.drain_actions();
                if handled_chrome {
                    LRESULT(0)
                } else {
                    // SAFETY: Forwarding unhandled `WM_COMMAND`.
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
            }
            WM_CTLCOLOREDIT => {
                let ctrl = HWND(lparam.0 as *mut c_void);
                let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut c_void);
                if let Some(br) = self.chrome.handle_ctl_color_edit(hdc, ctrl) {
                    return LRESULT(br);
                }
                if let Some(br) =
                    self.panes[0]
                        .file_list
                        .handle_ctl_color_edit(hdc, ctrl, self.dark_theme)
                {
                    return LRESULT(br);
                }
                if let Some(br) =
                    self.panes[1]
                        .file_list
                        .handle_ctl_color_edit(hdc, ctrl, self.dark_theme)
                {
                    return LRESULT(br);
                }
                // SAFETY: Forwarding default `WM_CTLCOLOREDIT`.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_MOUSEMOVE => {
                if !self.tracking_mouse_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    // SAFETY: Registering mouse-leave tracking on `hwnd`.
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.tracking_mouse_leave = true;
                }
                let (x, y) = self.dip_from_lparam(lparam);
                let mut repaint = false;
                if let Some(sp) = self.splitter_dragging {
                    if sp == 1 {
                        self.sidebar_width_dip =
                            x.clamp(160.0, (self.current_rects.window.width() * 0.35).max(160.0));
                    } else if sp == 2 {
                        self.inspector_width_dip = (self.current_rects.window.right - x)
                            .clamp(240.0, (self.current_rects.window.width() * 0.40).max(240.0));
                    }
                    self.recompute_layout();
                    repaint = true;
                } else {
                    repaint |= self.chrome.on_mouse_move(x, y);
                    repaint |= self.sidebar.on_mouse_move(x, y, self.current_rects.sidebar);
                    match self.effective_active_view_kind() {
                        ExplorerViewKind::Home => repaint |= self.home_view.on_mouse_move(x, y),
                        ExplorerViewKind::ThisPc => {
                            repaint |= self.this_pc_view.on_mouse_move(x, y);
                        }
                        ExplorerViewKind::Gallery => {
                            repaint |= self.gallery_view.on_mouse_move(x, y);
                        }
                        ExplorerViewKind::DiskMap => repaint |= self.disk_map.on_mouse_move(x, y),
                        ExplorerViewKind::StorageAnalysis => {
                            repaint |= self.storage_analysis.on_mouse_move(x, y);
                        }
                        ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                            if self.workspace.is_dual_pane() {
                                repaint |= self.panes[0].file_list.on_mouse_move(
                                    x,
                                    y,
                                    self.left_pane_rect,
                                    wparam.0,
                                );
                                repaint |= self.panes[1].file_list.on_mouse_move(
                                    x,
                                    y,
                                    self.right_pane_rect,
                                    wparam.0,
                                );
                            } else {
                                repaint |= self.panes[0].file_list.on_mouse_move(
                                    x,
                                    y,
                                    self.left_pane_rect,
                                    wparam.0,
                                );
                            }
                        }
                    }
                    if self.inspector_mode != InspectorPaneMode::None {
                        repaint |= self
                            .inspector
                            .on_mouse_move(x, y, self.current_rects.inspector);
                    }
                }
                let marquee_active = self.panes[0].file_list.is_marquee_or_scrollbar_dragging()
                    || self.panes[1].file_list.is_marquee_or_scrollbar_dragging();
                if marquee_active && !self.marquee_timer_active {
                    // SAFETY: Starting periodic marquee auto-scroll timer while dragging.
                    unsafe {
                        let _ = SetTimer(Some(hwnd), K_TIMER_MARQUEE_SCROLL, 30, None);
                    }
                    self.marquee_timer_active = true;
                }
                self.drain_actions();
                if repaint {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            K_WM_MOUSELEAVE => {
                self.tracking_mouse_leave = false;
                let mut repaint = self.chrome.on_mouse_leave();
                self.sidebar.on_mouse_leave();
                repaint |= self.home_view.on_mouse_leave();
                repaint |= self.this_pc_view.on_mouse_leave();
                repaint |= self.gallery_view.on_mouse_leave();
                repaint |= self.disk_map.on_mouse_leave();
                repaint |= self.storage_analysis.on_mouse_leave();
                self.panes[0].file_list.on_mouse_leave();
                self.panes[1].file_list.on_mouse_leave();
                self.inspector.on_mouse_leave();
                if repaint {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = self.dip_from_lparam(lparam);
                if self.chrome.is_edge_of_address_edit(x, y) {
                    return LRESULT(0);
                }
                // SAFETY: Capturing focus on shell window on click outside edit controls.
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
                let ctrl = (wparam.0 & K_MK_CONTROL) != 0;
                let shift = (wparam.0 & K_MK_SHIFT) != 0;
                let prev_pane = self.workspace.active_pane_index().min(1);
                let prev_focus_region = self.focus_region;
                let handled: bool;
                if point_in_rect(self.sidebar_splitter_rect, x, y) {
                    self.splitter_dragging = Some(1);
                    handled = true;
                } else if self.inspector_mode != InspectorPaneMode::None
                    && point_in_rect(self.inspector_splitter_rect, x, y)
                {
                    self.splitter_dragging = Some(2);
                    handled = true;
                } else if self.chrome.on_lbutton_down(x, y) {
                    handled = true;
                } else if point_in_rect(self.current_rects.sidebar, x, y) {
                    // The sidebar handles no keys, so they keep acting on the list.
                    self.focus_active_list();
                    handled = self
                        .sidebar
                        .on_lbutton_down(x, y, self.current_rects.sidebar);
                } else if self.inspector_mode != InspectorPaneMode::None
                    && point_in_rect(self.current_rects.inspector, x, y)
                {
                    self.focus_region = FocusRegion::Inspector;
                    handled = self
                        .inspector
                        .on_lbutton_down(x, y, self.current_rects.inspector);
                } else {
                    match self.effective_active_view_kind() {
                        ExplorerViewKind::Home => {
                            self.focus_region = FocusRegion::CenterView;
                            handled = self.home_view.on_lbutton_down(x, y, ctrl, shift);
                        }
                        ExplorerViewKind::ThisPc => {
                            self.focus_region = FocusRegion::CenterView;
                            handled = self.this_pc_view.on_lbutton_down(x, y, ctrl, shift);
                        }
                        ExplorerViewKind::Gallery => {
                            self.focus_region = FocusRegion::CenterView;
                            handled = self.gallery_view.on_lbutton_down(x, y, ctrl, shift);
                        }
                        ExplorerViewKind::DiskMap => {
                            self.focus_region = FocusRegion::CenterView;
                            handled = self.disk_map.on_lbutton_down(x, y);
                        }
                        ExplorerViewKind::StorageAnalysis => {
                            self.focus_region = FocusRegion::CenterView;
                            handled = self.storage_analysis.on_lbutton_down(x, y);
                        }
                        ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                            if self.workspace.is_dual_pane()
                                && point_in_rect(self.right_pane_rect, x, y)
                            {
                                self.workspace.activate_pane(1);
                                self.focus_region = FocusRegion::SplitRightView;
                                handled = self.panes[1].file_list.on_lbutton_down(
                                    x,
                                    y,
                                    self.right_pane_rect,
                                    ctrl,
                                    shift,
                                );
                            } else if !point_in_rect(self.left_pane_rect, x, y) {
                                // The status bar and the edges between the panes.
                                handled = false;
                            } else {
                                if self.workspace.is_dual_pane() {
                                    self.workspace.activate_pane(0);
                                }
                                self.focus_region = FocusRegion::CenterView;
                                handled = self.panes[0].file_list.on_lbutton_down(
                                    x,
                                    y,
                                    self.left_pane_rect,
                                    ctrl,
                                    shift,
                                );
                            }
                        }
                    }
                }
                if self.splitter_dragging.is_some()
                    || self.chrome.is_tab_pressed()
                    || self.sidebar.is_dragging_scrollbar()
                    || self.disk_map.is_capturing_pointer()
                    || self.storage_analysis.is_capturing_pointer()
                    || self
                        .panes
                        .iter()
                        .any(|p| p.file_list.is_capturing_pointer())
                    || self.inspector.is_dragging_scrollbar()
                {
                    // SAFETY: Capturing pointer during active drag operation.
                    unsafe {
                        let _ = SetCapture(hwnd);
                    }
                }
                self.drain_actions();
                if self.workspace.active_pane_index().min(1) != prev_pane {
                    self.on_active_pane_changed();
                    self.mark_or_refresh_uia_structure(false);
                    self.notify_uia_event(UiaEventKind::StructureChanged);
                    self.notify_uia_event(UiaEventKind::FocusChanged);
                } else if self.focus_region != prev_focus_region {
                    self.sync_uia_selection_and_focus();
                    self.notify_uia_event(UiaEventKind::FocusChanged);
                }
                if handled {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                // The button release goes to the window that took the mouse.
                if lparam.0 != hwnd.0 as isize {
                    self.cancel_pointer_gestures();
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                self.stop_marquee_timer();
                if self.splitter_dragging.take().is_some() {
                    self.mark_or_refresh_uia_structure(false);
                }
                let (x, y) = self.dip_from_lparam(lparam);
                let ctrl = (wparam.0 & K_MK_CONTROL) != 0;
                let shift = (wparam.0 & K_MK_SHIFT) != 0;
                let mut repaint = false;
                repaint |= self.chrome.on_lbutton_up(x, y);
                repaint |= self.sidebar.on_lbutton_up(x, y);
                repaint |= self.home_view.on_lbutton_up(x, y);
                repaint |= self.this_pc_view.on_lbutton_up(x, y);
                repaint |= self.gallery_view.on_lbutton_up(x, y);
                repaint |= self.disk_map.on_lbutton_up(x, y);
                repaint |= self.storage_analysis.on_lbutton_up(x, y);
                repaint |=
                    self.panes[0]
                        .file_list
                        .on_lbutton_up(x, y, self.left_pane_rect, ctrl, shift);
                repaint |=
                    self.panes[1]
                        .file_list
                        .on_lbutton_up(x, y, self.right_pane_rect, ctrl, shift);
                repaint |= self.inspector.on_lbutton_up(x, y);
                // Only now: losing the capture cancels whatever is still pressed.
                // SAFETY: Releasing pointer capture on mouse button release.
                unsafe {
                    let _ = ReleaseCapture();
                }
                self.drain_actions();
                if repaint {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = self.dip_from_lparam(lparam);
                let rects = self.current_rects;
                if !point_in_rect(rects.sidebar, x, y) && !point_in_rect(rects.content, x, y) {
                    // The controls around the content have no double-click of their own, so
                    // this is the second of two quick presses.
                    return self.handle_message(hwnd, WM_LBUTTONDOWN, wparam, lparam);
                }
                let mut repaint = self
                    .sidebar
                    .on_lbutton_dblclk(x, y, self.current_rects.sidebar);
                match self.effective_active_view_kind() {
                    ExplorerViewKind::Home => repaint |= self.home_view.on_lbutton_dblclk(x, y),
                    ExplorerViewKind::ThisPc => {
                        repaint |= self.this_pc_view.on_lbutton_dblclk(x, y);
                    }
                    ExplorerViewKind::Gallery => {
                        repaint |= self.gallery_view.on_lbutton_dblclk(x, y);
                    }
                    ExplorerViewKind::DiskMap => repaint |= self.disk_map.on_lbutton_dblclk(x, y),
                    ExplorerViewKind::StorageAnalysis => {
                        repaint |= self.storage_analysis.on_lbutton_dblclk(x, y);
                    }
                    ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                        if self.workspace.is_dual_pane()
                            && point_in_rect(self.right_pane_rect, x, y)
                        {
                            repaint |= self.panes[1].file_list.on_lbutton_dblclk(
                                x,
                                y,
                                self.right_pane_rect,
                            );
                        } else {
                            repaint |= self.panes[0].file_list.on_lbutton_dblclk(
                                x,
                                y,
                                self.left_pane_rect,
                            );
                        }
                    }
                }
                if !repaint && point_in_rect(rects.content, x, y) {
                    // The view had no use for a double-click there, so it was a second press.
                    return self.handle_message(hwnd, WM_LBUTTONDOWN, wparam, lparam);
                }
                self.drain_actions();
                if repaint {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_MBUTTONUP => {
                let (x, y) = self.dip_from_lparam(lparam);
                let mut repaint = self.chrome.on_mbutton_up(x, y);
                repaint |= self.sidebar.on_mbutton_up(x, y, self.current_rects.sidebar);
                self.drain_actions();
                if repaint {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                let (x, y) = self.dip_from_lparam(lparam);
                match self.effective_active_view_kind() {
                    ExplorerViewKind::DiskMap => {
                        let _ = self.disk_map.on_rbutton_down(x, y);
                    }
                    ExplorerViewKind::StorageAnalysis => {
                        let _ = self.storage_analysis.on_rbutton_down(x, y);
                    }
                    ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                        let prev_pane = self.workspace.active_pane_index().min(1);
                        let prev_focus = self.focus_region;
                        if self.workspace.is_dual_pane()
                            && point_in_rect(self.right_pane_rect, x, y)
                        {
                            self.workspace.activate_pane(1);
                            self.focus_region = FocusRegion::SplitRightView;
                            let _ =
                                self.panes[1]
                                    .file_list
                                    .on_rbutton_down(x, y, self.right_pane_rect);
                        } else if point_in_rect(self.left_pane_rect, x, y) {
                            if self.workspace.is_dual_pane() {
                                self.workspace.activate_pane(0);
                            }
                            self.focus_region = FocusRegion::CenterView;
                            let _ =
                                self.panes[0]
                                    .file_list
                                    .on_rbutton_down(x, y, self.left_pane_rect);
                        }
                        if self.workspace.active_pane_index().min(1) != prev_pane {
                            self.on_active_pane_changed();
                            self.mark_or_refresh_uia_structure(false);
                            self.notify_uia_event(UiaEventKind::StructureChanged);
                            self.notify_uia_event(UiaEventKind::FocusChanged);
                        } else if self.focus_region != prev_focus {
                            self.sync_uia_selection_and_focus();
                            self.notify_uia_event(UiaEventKind::FocusChanged);
                        }
                    }
                    _ => {}
                }
                self.request_repaint();
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                let (x, y) = self.dip_from_lparam(lparam);
                let sp = self.screen_point_from_lparam(lparam);
                let raw_pt = POINT { x: sp.x, y: sp.y };
                if self.chrome.on_rbutton_up(x, y) {
                    self.drain_actions();
                    return LRESULT(0);
                }
                if point_in_rect(self.current_rects.sidebar, x, y) {
                    let _ = self
                        .sidebar
                        .on_rbutton_up(x, y, self.current_rects.sidebar, sp);
                    self.drain_actions();
                    return LRESULT(0);
                }
                match self.effective_active_view_kind() {
                    ExplorerViewKind::Home => {
                        let _ = self.home_view.on_rbutton_up(x, y, raw_pt);
                    }
                    ExplorerViewKind::ThisPc => {
                        let _ = self.this_pc_view.on_rbutton_up(x, y, raw_pt);
                    }
                    ExplorerViewKind::Gallery => {
                        let _ = self.gallery_view.on_rbutton_up(x, y, raw_pt);
                    }
                    ExplorerViewKind::DiskMap => {
                        let _ = self
                            .disk_map
                            .on_rbutton_up(x, y, BridgePoint { x: sp.x, y: sp.y });
                    }
                    ExplorerViewKind::StorageAnalysis => {
                        let _ = self.storage_analysis.on_rbutton_up(
                            x,
                            y,
                            BridgePoint { x: sp.x, y: sp.y },
                        );
                    }
                    ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                        if self.workspace.is_dual_pane()
                            && point_in_rect(self.right_pane_rect, x, y)
                        {
                            let _ = self.panes[1].file_list.on_rbutton_up(
                                x,
                                y,
                                self.right_pane_rect,
                                sp,
                            );
                        } else if point_in_rect(self.left_pane_rect, x, y) {
                            let _ = self.panes[0].file_list.on_rbutton_up(
                                x,
                                y,
                                self.left_pane_rect,
                                sp,
                            );
                        }
                    }
                }
                self.drain_actions();
                LRESULT(0)
            }
            // The menu key or Shift+F10; the mouse has its menus above.
            WM_CONTEXTMENU if lparam.0 as i32 == -1 => {
                if let Some(action) = self.keyboard_menu_action() {
                    self.execute_action(action);
                }
                // The menu can swallow the message that announces an action queued meanwhile.
                self.drain_actions();
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = (((wparam.0 >> 16) & 0xFFFF) as u16) as i16 as i32;
                let mut pt = POINT::default();
                // SAFETY: Reading cursor screen position for hit-testing hovered scrollable pane.
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                    let _ = ScreenToClient(hwnd, &mut pt);
                }
                let scale = self.renderer.dpi_scale().max(1.0);
                let x = pt.x as f32 / scale;
                let y = pt.y as f32 / scale;
                let repaint: bool;
                if point_in_rect(self.current_rects.sidebar, x, y) {
                    repaint =
                        self.sidebar
                            .on_mouse_wheel(x, y, delta as f32, self.current_rects.sidebar);
                } else if self.inspector_mode != InspectorPaneMode::None
                    && point_in_rect(self.current_rects.inspector, x, y)
                {
                    repaint =
                        self.inspector
                            .on_mouse_wheel(x, y, delta, self.current_rects.inspector);
                } else {
                    match self.effective_active_view_kind() {
                        ExplorerViewKind::Home => {
                            repaint = self.home_view.on_mouse_wheel(x, y, delta);
                        }
                        ExplorerViewKind::ThisPc => {
                            repaint = self.this_pc_view.on_mouse_wheel(x, y, delta);
                        }
                        ExplorerViewKind::Gallery => {
                            repaint = self.gallery_view.on_mouse_wheel(x, y, delta);
                        }
                        ExplorerViewKind::DiskMap => {
                            repaint = self.disk_map.on_mouse_wheel(x, y, delta);
                        }
                        ExplorerViewKind::StorageAnalysis => {
                            repaint = self.storage_analysis.on_mouse_wheel(x, y, delta);
                        }
                        ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                            if self.workspace.is_dual_pane()
                                && point_in_rect(self.right_pane_rect, x, y)
                            {
                                repaint = self.panes[1].file_list.on_mouse_wheel(
                                    delta,
                                    x,
                                    y,
                                    self.right_pane_rect,
                                );
                            } else {
                                repaint = self.panes[0].file_list.on_mouse_wheel(
                                    delta,
                                    x,
                                    y,
                                    self.left_pane_rect,
                                );
                            }
                        }
                    }
                }
                if repaint {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                // AltGr holds Ctrl and Alt down, yet it types.
                // SAFETY: Querying modifier key state on UI thread.
                let ctrl = unsafe {
                    GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_MENU.0 as i32) >= 0
                };
                // SAFETY: Querying shift key state on UI thread.
                let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) < 0 };
                let mut repaint = false;
                if self.focus_region != FocusRegion::Sidebar {
                    match self.effective_active_view_kind() {
                        ExplorerViewKind::Home => repaint = self.home_view.on_key_down(vk),
                        ExplorerViewKind::ThisPc => repaint = self.this_pc_view.on_key_down(vk),
                        ExplorerViewKind::Gallery => repaint = self.gallery_view.on_key_down(vk),
                        ExplorerViewKind::DiskMap => {
                            repaint = self.disk_map.on_key_down(vk, ctrl, shift);
                        }
                        ExplorerViewKind::StorageAnalysis => {
                            repaint = self.storage_analysis.on_key_down(vk, ctrl, shift);
                        }
                        ExplorerViewKind::Folder | ExplorerViewKind::Search => {
                            let pane_idx = self.workspace.active_pane_index().min(1);
                            repaint = self.panes[pane_idx].file_list.on_key_down(vk, ctrl, shift);
                        }
                    }
                }
                self.drain_actions();
                if repaint {
                    self.update_inspector_selection();
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_CHAR => {
                let vk = self.effective_active_view_kind();
                if self.focus_region != FocusRegion::Sidebar
                    && (vk == ExplorerViewKind::Folder || vk == ExplorerViewKind::Search)
                    && let Some(ch) = char::from_u32(wparam.0 as u32)
                {
                    let pane_idx = self.workspace.active_pane_index().min(1);
                    if self.panes[pane_idx].file_list.on_char(ch) {
                        self.update_inspector_selection();
                        self.request_repaint();
                    }
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == K_TIMER_NOTICE_CLEAR {
                    // SAFETY: Stopping a timer of this live window; the next notice restarts it.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), K_TIMER_NOTICE_CLEAR);
                    }
                    self.transient_status.clear();
                    self.request_repaint();
                } else if wparam.0 == K_TIMER_RENDER_RETRY {
                    // SAFETY: Stopping a timer of this live window; a failed frame restarts it.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), K_TIMER_RENDER_RETRY);
                    }
                    self.request_repaint();
                } else if wparam.0 == K_TIMER_DRIVES_CHANGED {
                    // SAFETY: Stopping a timer of this live window.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), K_TIMER_DRIVES_CHANGED);
                    }
                    self.refresh_drives();
                    self.mark_or_refresh_uia_structure(false);
                    self.notify_uia_event(UiaEventKind::StructureChanged);
                    self.request_repaint();
                } else if wparam.0 == K_TIMER_MARQUEE_SCROLL {
                    let pane_idx = self.workspace.active_pane_index().min(1);
                    let bounds = self.active_pane_rect(pane_idx);
                    if self.panes[pane_idx]
                        .file_list
                        .tick_marquee_auto_scroll(bounds)
                    {
                        self.update_inspector_selection();
                        self.request_repaint();
                    }
                } else if wparam.0 == K_TIMER_STORAGE_SCAN_POLL {
                    let _ = self.drain_storage_scan_delivery();
                    self.follow_storage_classification();
                    if self.active_storage_scan_scope.is_none()
                        && !self.disk_map.is_classification_pending()
                    {
                        self.stop_storage_scan_poll_timer();
                    }
                } else if wparam.0 == K_TIMER_TYPE_AHEAD {
                    // SAFETY: `GetTickCount64` takes no pointers.
                    let now =
                        unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
                    let mut active = false;
                    for pane in &mut self.panes {
                        let _ = pane.file_list.clear_expired_type_ahead(now);
                        active |= pane.file_list.has_active_type_ahead();
                    }
                    if !active {
                        // SAFETY: Stopping a timer of the live shell window on its thread.
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), K_TIMER_TYPE_AHEAD);
                        }
                    }
                    self.request_repaint();
                } else if wparam.0 == K_TIMER_WORKER_DELIVERY_POLL {
                    self.poll_worker_delivery_at(Instant::now());
                }
                LRESULT(0)
            }
            WM_APP_ICON_READY => {
                if self
                    .icon_cache
                    .as_ref()
                    .is_some_and(IconCache::acknowledge_ready_signal)
                {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_APP_THUMBNAIL_READY => {
                if self
                    .thumbnail_cache
                    .as_ref()
                    .is_some_and(ThumbnailCache::acknowledge_ready_signal)
                {
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_APP_GALLERY_ITEMS_READY => {
                if self.gallery_view.consume_pending_results() {
                    self.update_inspector_selection();
                    self.request_repaint();
                }
                LRESULT(0)
            }
            K_WM_APP_ENGINE_STATUS_CHANGED => {
                let state = match wparam.0 {
                    1 => EngineConnectionState::Connected,
                    2 => EngineConnectionState::Unavailable,
                    _ => EngineConnectionState::Starting,
                };
                let state_changed = std::mem::replace(&mut self.engine_state, state) != state;
                self.engine_privileged_active = lparam.0 != 0;
                self.engine_has_coverage = self.engine.has_persistent_coverage();
                if let Some(sd) = self.settings_dialog.as_mut() {
                    sd.set_engine_active(self.engine_state == EngineConnectionState::Connected);
                }
                if state_changed {
                    if state == EngineConnectionState::Connected {
                        self.request_visible_folders();
                        if !matches!(
                            self.inspector.folder_aggregate_state(),
                            InspectorFolderAggregateState::Resolved { .. }
                        ) {
                            // The answer that did not come counts as asked for.
                            self.aggregate_tracker = FolderAggregateTracker::default();
                        }
                    }
                    // A folder size that was waited for may now never come, or be there to ask for.
                    self.update_inspector_selection();
                }
                self.request_repaint();
                LRESULT(0)
            }
            K_WM_APP_ENGINE_SNAPSHOT_CHANGED => {
                self.engine_has_coverage = self.engine.has_persistent_coverage();
                let split_active = self.workspace.is_dual_pane();
                let pane_count = if split_active { 2 } else { 1 };
                let mut any_changed = false;
                let mut any_selection_changed = false;
                for idx in 0..pane_count {
                    let Some(ctx) = self.workspace.pane_context(idx) else {
                        continue;
                    };
                    let loc = location_of(ctx);
                    if location_to_view_kind(&loc) == ExplorerViewKind::Folder
                        && let Some(outcome) = self.refresh_pane_from_snapshot(idx, loc.path())
                    {
                        any_changed = true;
                        any_selection_changed |= outcome.selection_changed;
                    }
                }
                if any_changed {
                    self.update_inspector_selection();
                    self.mark_or_refresh_uia_structure(false);
                    self.notify_uia_event(UiaEventKind::StructureChanged);
                    if any_selection_changed {
                        self.notify_uia_event(UiaEventKind::SelectionInvalidated);
                    }
                    self.request_repaint();
                }
                LRESULT(0)
            }
            K_WM_APP_FOLDER_WORKER_READY => {
                self.drain_folder_delivery(wparam.0);
                self.sync_worker_delivery_poll_timer();
                LRESULT(0)
            }
            K_WM_APP_ENGINE_DIRECTORY_ERROR => {
                if lparam.0 != 0 {
                    // SAFETY: Reclaiming boxed `DirectoryErrorMsg` from engine directory error callback.
                    let msg = unsafe { Box::from_raw(lparam.0 as *mut DirectoryErrorMsg) };
                    let err_norm = normalize_folder_path(&msg.path);
                    let split_active = self.workspace.is_dual_pane();
                    let pane_count = if split_active { 2 } else { 1 };
                    let mut affected = false;
                    for idx in 0..pane_count {
                        if self.panes[idx].search_state.active {
                            continue;
                        }
                        let Some(ctx) = self.workspace.pane_context(idx) else {
                            continue;
                        };
                        let loc = location_of(ctx);
                        if location_to_view_kind(&loc) == ExplorerViewKind::Folder {
                            let pane_norm = normalize_folder_path(loc.path());
                            if windows_path_equal(&pane_norm, &err_norm) {
                                self.reread_folder_the_engine_cannot_show(idx, msg.reason);
                                self.apply_directory_error_to_pane(idx, msg.reason);
                                affected = true;
                            }
                        }
                    }
                    if affected {
                        self.update_inspector_selection();
                        self.mark_or_refresh_uia_structure(false);
                        self.request_repaint();
                    }
                }
                LRESULT(0)
            }
            K_WM_APP_ENGINE_SEARCH_READY => {
                if lparam.0 != 0 {
                    // SAFETY: Reclaiming boxed `(usize, IndexedSearchResponse)` from search callback.
                    let boxed =
                        unsafe { Box::from_raw(lparam.0 as *mut (usize, IndexedSearchResponse)) };
                    let (pane_idx, resp) = *boxed;
                    let idx = pane_idx.min(1);
                    let matched_ctx = self.panes[idx].active_search.as_ref().and_then(|ctx| {
                        (resp.request_id == ctx.engine_request_id
                            && ctx.pane_epoch == self.panes[idx].pane_epoch
                            && self.panes[idx].search_state.active)
                            .then(|| ctx.clone())
                    });
                    if let Some(ctx) = matched_ctx {
                        if resp.status == IndexedSearchStatus::Cancelled {
                            return LRESULT(0);
                        }
                        // Legacy peer compatibility: if an older peer rejects `-is:hidden` with
                        // `InvalidRequest`, fall back to complete local search when folder-scoped,
                        // or re-submit without `-is:hidden` and label limited visibility.
                        if resp.status == IndexedSearchStatus::InvalidRequest
                            && ctx.used_hidden_filter_clause
                        {
                            if !ctx.everywhere && !ctx.scope_path.is_empty() {
                                self.submit_local_fallback_search(idx, ctx);
                            } else {
                                let (wire_sort, wire_desc, _) =
                                    map_explorer_sort_to_wire(ctx.sort_field, ctx.sort_ascending);
                                let hwnd_val = self.hwnd.0 as usize;
                                let retry_id = self.engine.request_indexed_search_for_pane(
                                    idx,
                                    &ctx.effective_query,
                                    ctx.scope_code,
                                    &ctx.scope_path,
                                    wire_sort,
                                    wire_desc,
                                    500,
                                    Box::new(move |retry_resp| {
                                        let boxed = Box::into_raw(Box::new((idx, retry_resp)));
                                        // SAFETY: Posting retry response to UI window.
                                        if unsafe {
                                            PostMessageW(
                                                Some(HWND(hwnd_val as *mut c_void)),
                                                K_WM_APP_ENGINE_SEARCH_READY,
                                                WPARAM(0),
                                                LPARAM(boxed as isize),
                                            )
                                            .is_err()
                                        } {
                                            // SAFETY: Reclaiming payload on failed `PostMessageW`.
                                            unsafe {
                                                drop(Box::from_raw(boxed));
                                            }
                                        }
                                    }),
                                );
                                self.panes[idx].last_search_request_id = retry_id;
                                let mut retry_ctx = ctx;
                                retry_ctx.engine_request_id = retry_id;
                                retry_ctx.used_hidden_filter_clause = false;
                                retry_ctx.scope_coverage = ScopeCoverage::Uncertain;
                                self.panes[idx].active_search = Some(retry_ctx);
                            }
                            return LRESULT(0);
                        }

                        if should_run_local_fallback_for_search_response(
                            resp.status,
                            resp.candidates.len(),
                            &ctx,
                        ) {
                            self.submit_local_fallback_search(idx, ctx);
                            return LRESULT(0);
                        }

                        let persistent = resp.status == IndexedSearchStatus::Completed;
                        let parsed =
                            parse_query(&ctx.effective_query, FilterRegistry::with_defaults());
                        let primary = AsciiFoldNeedle::new(&parsed.primary_term);
                        let mut items = Vec::with_capacity(resp.candidates.len());
                        for m in resp.candidates {
                            let name = ff_ui_win32::util::from_wide(&m.name);
                            let folder = ff_ui_win32::util::from_wide(&m.folder);
                            let full_path = join_path(&folder, &name);
                            let ext = if m.is_directory {
                                String::new()
                            } else {
                                extract_extension_lower(&name)
                            };
                            let match_tier = search_match_tier(&m.name, &primary);
                            items.push(ExplorerFileItem {
                                name: format_display_name(&name, m.is_directory, &ext, true),
                                full_path,
                                parent_path: folder,
                                type_label: describe_type_label(m.is_directory, &ext),
                                extension: ext,
                                size_bytes: m.size_bytes,
                                allocated_size_bytes: m.allocated_size_bytes,
                                allocated_size_known: m.allocated_size_known,
                                modified_time: m.modified_time,
                                created_time: m.created_time,
                                attributes: 0,
                                is_directory: m.is_directory,
                                is_cloud_placeholder: false,
                                is_hidden: false,
                                folder_size_known: m.is_directory && m.size_bytes > 0,
                                persistent_indexed: m.persistent_indexed,
                                match_tier,
                                volume_row_id: m.volume_id,
                                frn: m.id,
                                ..Default::default()
                            });
                        }
                        // Preserve engine order for Relevance and all engine-supported sorts;
                        // sort locally ONLY for unsupported wire sorts (e.g. Type).
                        if !ctx.sort_supported_by_engine {
                            FileListView::sort_items_with_options(
                                &mut items,
                                ctx.sort_field,
                                ctx.sort_ascending,
                                self.settings.folders_first,
                                self.settings.natural_sort,
                            );
                        }
                        self.panes[idx].search_state.searching = false;
                        self.panes[idx].file_list.set_loading(false);
                        self.panes[idx].search_state.result_count = items.len();
                        self.panes[idx].search_state.truncated = resp.truncated;
                        self.panes[idx].search_state.elapsed_ms =
                            self.panes[idx].search_started_at.elapsed().as_secs_f64() * 1000.0;
                        let coverage_limited = ctx.scope_coverage != ScopeCoverage::Covered;
                        let sort_limited = !ctx.sort_supported_by_engine && resp.truncated;
                        self.panes[idx].is_partial_fallback =
                            !persistent || resp.truncated || coverage_limited || sort_limited;
                        self.panes[idx]
                            .file_list
                            .set_items(items, ctx.rows.keeps_interaction());
                        self.update_inspector_selection();
                        self.mark_or_refresh_uia_structure(false);
                        self.notify_uia_event(UiaEventKind::StructureChanged);
                        self.request_repaint();
                    }
                }
                LRESULT(0)
            }
            K_WM_APP_LOCAL_SEARCH_READY => {
                self.drain_local_search_delivery(wparam.0);
                self.sync_worker_delivery_poll_timer();
                LRESULT(0)
            }
            K_WM_APP_ENGINE_FOLDER_AGGREGATE => {
                if lparam.0 != 0 {
                    // SAFETY: Reclaiming boxed `FolderAggregateResultMsg` from callback.
                    let agg = unsafe { Box::from_raw(lparam.0 as *mut FolderAggregateResultMsg) };
                    let idx = wparam.0.min(1);
                    let mut changed = false;

                    // Update the file list row ONLY when pane lifetime and folder identity match.
                    if agg.target.is_selected_child
                        && agg.target.pane_idx == idx
                        && agg.target.pane_epoch == self.panes[idx].pane_epoch
                        && agg.delivery.status != FolderAggregateStatus::NotFound
                    {
                        changed |= self.panes[idx].file_list.update_folder_size_for_identity(
                            &agg.target.folder_path,
                            agg.target.volume_row_id,
                            agg.target.frn_low,
                            agg.target.frn_high,
                            agg.delivery.logical_size_bytes,
                            agg.delivery.item_count,
                        );
                    }

                    // Gate inspector delivery on active pane, request id, path, and identity,
                    // ending the pending state on every terminal status (Resolved/Incomplete/NotFound).
                    let active_pane = self.workspace.active_pane_index().min(1);
                    if self.aggregate_tracker.matches_inspector_delivery(
                        active_pane,
                        &agg.target,
                        agg.delivery.request_id,
                    ) {
                        changed |= self
                            .inspector
                            .apply_folder_aggregate(&agg.target.folder_path, agg.delivery);
                    }

                    if changed {
                        self.request_repaint();
                    }
                }
                LRESULT(0)
            }
            K_WM_APP_PREVIEW_READY => {
                let expected_rev = self
                    .active_preview_revision
                    .map_or(0, ContentRevision::fingerprint);
                let taken = self.preview_delivery.take_ready_with_revision(
                    self.preview_window_gen,
                    self.active_preview_req_id,
                    &self.active_preview_path,
                    expected_rev,
                );
                if self.settings.preview_enabled
                    && let Some(delivery) = taken
                {
                    self.inspector.set_preview_result(delivery.result);
                    self.request_repaint();
                }
                LRESULT(0)
            }
            K_WM_APP_FILE_OPERATION_EVENT => {
                if lparam.0 != 0 {
                    // SAFETY: Reclaiming boxed `FileOpPostedEvent` from `FileOperations`.
                    let ev = unsafe { Box::from_raw(lparam.0 as *mut FileOpPostedEvent) };
                    let reconcile = self.file_ops.record_completed_event(&ev);
                    if let Some(tc) = self.thumbnail_cache.as_ref()
                        && !ev.bridge.affected_paths.is_empty()
                    {
                        tc.release_matching_paths(&ev.bridge.affected_paths, 150);
                    }
                    if matches!(
                        ev.bridge.kind,
                        BridgeFileOpEventKind::Completed | BridgeFileOpEventKind::Cancelled
                    ) {
                        self.last_operation_errors = ev
                            .bridge
                            .failures
                            .iter()
                            .map(|failure| {
                                let reason = if failure.details.is_empty() {
                                    HRESULT(failure.hresult).message()
                                } else {
                                    failure.details.clone()
                                };
                                format!("{}\n{}", failure.path, reason.trim())
                            })
                            .collect();
                        if let [created] = ev.bridge.created_paths.as_slice() {
                            self.select_new_item(created);
                        }
                    }
                    if let Some(sequence) = finished_cut_sequence(&ev.bridge) {
                        let _ = QuickActions::empty_clipboard_if_unchanged(self.hwnd, sequence);
                    }
                    match ev.bridge.kind {
                        BridgeFileOpEventKind::Completed => {
                            if ev.bridge.completed > 0 || ev.bridge.failures.is_empty() {
                                self.execute_action(ShellAction::Refresh);
                            }
                            let caption = format_file_op_terminal_status(&ev.bridge, &reconcile);
                            self.set_transient_status(&caption);
                        }
                        BridgeFileOpEventKind::Cancelled => {
                            if ev.bridge.completed > 0 {
                                self.execute_action(ShellAction::Refresh);
                            }
                            let caption = format_file_op_terminal_status(&ev.bridge, &reconcile);
                            self.set_transient_status(&caption);
                        }
                        BridgeFileOpEventKind::Queued
                        | BridgeFileOpEventKind::Started
                        | BridgeFileOpEventKind::Progress => {
                            if !ev.bridge.current_item.is_empty() {
                                self.set_transient_status(&format!(
                                    "{} ({}%)",
                                    ev.bridge.current_item, ev.bridge.percent
                                ));
                            }
                        }
                    }
                }
                LRESULT(0)
            }
            K_WM_APP_FILE_OPERATION_CONFLICT => {
                if lparam.0 != 0 {
                    // SAFETY: Reclaiming boxed `Arc<FileOperationConflictQuestion>`.
                    let question = unsafe {
                        Box::from_raw(lparam.0 as *mut Arc<FileOperationConflictQuestion>)
                    };
                    let decision =
                        ConflictDialog::show(hwnd, &question.source, &question.destination);
                    question.answer(decision);
                }
                LRESULT(0)
            }
            K_WM_APP_FILE_OPERATION_AVAILABILITY => {
                self.request_repaint();
                LRESULT(0)
            }
            K_WM_APP_STORAGE_SCAN_EVENT => {
                let _ = self.drain_storage_scan_delivery();
                self.follow_storage_classification();
                LRESULT(0)
            }
            K_WM_APP_ARCHIVE_DONE => {
                if lparam.0 != 0 {
                    // SAFETY: Reclaiming boxed `ArchiveOperationResult`.
                    let res = unsafe { Box::from_raw(lparam.0 as *mut ArchiveOperationResult) };
                    self.set_transient_status(&res.summary);
                    if res.succeeded {
                        self.select_new_item(&res.output_path);
                        self.execute_action(ShellAction::Refresh);
                    }
                }
                LRESULT(0)
            }
            K_WM_APP_UIA_MUTATION => {
                self.process_uia_mutations();
                LRESULT(0)
            }
            K_WM_APP_SHELL_ACTION => {
                self.drain_actions();
                LRESULT(0)
            }
            K_WM_APP_CHROME_EDIT_ACTION => {
                self.chrome.process_pending_edit_actions();
                self.drain_actions();
                LRESULT(0)
            }
            K_WM_APP_RENAME_EDIT_ACTION => {
                self.panes[0].file_list.process_pending_rename_actions();
                self.panes[1].file_list.process_pending_rename_actions();
                self.drain_actions();
                LRESULT(0)
            }
            K_WM_APP_QUERY_DROP_TARGET => {
                if lparam.0 != 0 {
                    // SAFETY: Synchronous UI-thread pointer to `DropQueryPayload` on caller's stack.
                    let payload = unsafe { &mut *(lparam.0 as *mut DropQueryPayload) };
                    let mut pt = POINT {
                        x: payload.pt.x,
                        y: payload.pt.y,
                    };
                    // SAFETY: Translating screen drag point into client coordinates.
                    unsafe {
                        let _ = ScreenToClient(hwnd, &mut pt);
                    }
                    let scale = self.renderer.dpi_scale().max(1.0);
                    let x = pt.x as f32 / scale;
                    let y = pt.y as f32 / scale;
                    if point_in_rect(self.current_rects.sidebar, x, y) {
                        payload.destination =
                            self.sidebar
                                .hit_test_drop_path(x, y, self.current_rects.sidebar);
                    } else if let Some((pane_idx, rect)) = self.drop_pane_at(x, y) {
                        let pane = &self.panes[pane_idx];
                        payload.destination = pane
                            .file_list
                            .hit_test_drop_folder(x, y, rect)
                            .and_then(|idx| pane.file_list.items().get(idx))
                            .map_or_else(
                                || pane.current_loaded_path.clone(),
                                |item| item.full_path.clone(),
                            );
                    }
                }
                LRESULT(0)
            }
            K_WM_APP_SETTINGS_CHANGED => {
                self.reload_settings_from_disk();
                LRESULT(0)
            }
            K_WM_APP_SESSION_CHANGED => {
                if let Some(path) = session_store::session_file() {
                    session_store::adopt_shared(path, &mut self.workspace, wparam.0 == 1);
                    self.refresh_places();
                    self.request_repaint();
                }
                LRESULT(0)
            }
            K_WM_APP_UPDATE_DROP_FEEDBACK => {
                if lparam.0 != 0 {
                    // SAFETY: Synchronous UI-thread pointer to `DropFeedbackPayload` on caller's stack.
                    let fb = unsafe { &*(lparam.0 as *const DropFeedbackPayload) };
                    if !fb.active || fb.effect == 0 {
                        self.sidebar.clear_drop_target();
                        self.panes[0].file_list.set_drop_target_index(None);
                        self.panes[1].file_list.set_drop_target_index(None);
                    } else {
                        let mut pt = POINT {
                            x: fb.pt.x,
                            y: fb.pt.y,
                        };
                        // SAFETY: Translating screen drag point into client coordinates.
                        unsafe {
                            let _ = ScreenToClient(hwnd, &mut pt);
                        }
                        let scale = self.renderer.dpi_scale().max(1.0);
                        let x = pt.x as f32 / scale;
                        let y = pt.y as f32 / scale;
                        if point_in_rect(self.current_rects.sidebar, x, y) {
                            let _ = self.sidebar.set_drop_target_point(
                                x,
                                y,
                                self.current_rects.sidebar,
                            );
                            self.panes[0].file_list.set_drop_target_index(None);
                            self.panes[1].file_list.set_drop_target_index(None);
                        } else {
                            self.sidebar.clear_drop_target();
                            let target = self.drop_pane_at(x, y);
                            for (idx, pane) in self.panes.iter_mut().enumerate() {
                                let row = target.filter(|(pane_idx, _)| *pane_idx == idx).and_then(
                                    |(_, rect)| pane.file_list.hit_test_drop_folder(x, y, rect),
                                );
                                pane.file_list.set_drop_target_index(row);
                            }
                        }
                    }
                    self.request_repaint();
                }
                LRESULT(0)
            }
            WM_ENDSESSION => {
                // Windows ends the process without destroying its windows.
                if wparam.0 != 0 {
                    self.save_session(SaveScope::Closing);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                self.close_window();
                LRESULT(0)
            }
            WM_DESTROY => {
                self.on_destroy();
                LRESULT(0)
            }
            _ => {
                // SAFETY: Default window procedure for unhandled messages.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }
}

/// Whether AltGr is held and types a character with `vk` in the current keyboard layout.
fn alt_gr_types_text(vk: u16) -> bool {
    let mut state = [0u8; 256];
    let mut typed = [0u16; 8];
    // SAFETY: Both buffers are valid for the calls. Flag 4 leaves a pending dead key alone.
    let written = unsafe {
        if GetKeyState(VK_RMENU.0 as i32) >= 0 || GetKeyboardState(&mut state).is_err() {
            return false;
        }
        let layout = GetKeyboardLayout(0);
        let scan = MapVirtualKeyExW(vk.into(), MAPVK_VK_TO_VSC, Some(layout));
        ToUnicodeEx(vk.into(), scan, &state, &mut typed, 4, Some(layout))
    };
    // A negative result is a dead key, which types with the next key press.
    written < 0 || (written > 0 && typed[0] >= 0x20)
}

/// What to do with dropped files, given the effect that the drop target chose.
fn drop_operation_kind(effect: u32) -> BridgeFileOpKind {
    if (effect & DROPEFFECT_MOVE.0) != 0 {
        BridgeFileOpKind::Move
    } else if (effect & DROPEFFECT_COPY.0) != 0 {
        BridgeFileOpKind::Copy
    } else {
        BridgeFileOpKind::Link
    }
}

/// Sequence number of the cut that a finished paste has used up entirely. Files that were not
/// moved stay on the clipboard, so the user can paste them again.
fn finished_cut_sequence(event: &BridgeFileOpEvent) -> Option<u32> {
    (event.kind == BridgeFileOpEventKind::Completed
        && event.clears_cut_clipboard
        && event.cut_clipboard_sequence != 0
        && event.completed > 0
        && event.skipped == 0
        && event.failures.is_empty())
    .then_some(event.cut_clipboard_sequence)
}

fn directory_error_reason_to_status(reason: DirectoryErrorReason) -> DirectoryEnumerationStatus {
    match reason {
        DirectoryErrorReason::AccessDenied => DirectoryEnumerationStatus::AccessDenied,
        DirectoryErrorReason::NoLongerAvailable => DirectoryEnumerationStatus::NotFound,
        DirectoryErrorReason::PublishFailed | DirectoryErrorReason::EnumerationFailed => {
            DirectoryEnumerationStatus::IoError
        }
    }
}

/// Title of the details pane while nothing is selected, and the folder it sums up, if any.
fn folder_summary_of(view: ExplorerViewKind, path: &str, is_searching: bool) -> (String, String) {
    let title = match view {
        ExplorerViewKind::Home => "Home",
        ExplorerViewKind::ThisPc => "This PC",
        ExplorerViewKind::Gallery => "Gallery",
        ExplorerViewKind::DiskMap => "Disk Map",
        ExplorerViewKind::StorageAnalysis => "Storage Analysis",
        ExplorerViewKind::Search => "Search results",
        ExplorerViewKind::Folder if is_searching => "Search results",
        ExplorerViewKind::Folder => return (file_name_of(path), path.to_owned()),
    };
    (title.to_owned(), String::new())
}

fn directory_error_headline(status: DirectoryEnumerationStatus) -> &'static str {
    match status {
        DirectoryEnumerationStatus::AccessDenied => "Access denied to this folder.",
        DirectoryEnumerationStatus::NotFound => "This folder is no longer available.",
        DirectoryEnumerationStatus::IoError => "Unable to read this folder.",
        DirectoryEnumerationStatus::Success => "",
    }
}

/// Headline and action for a search that finds nothing.
fn search_empty_state(query: &str, everywhere: bool) -> (String, &'static str) {
    let parsed = parse_query(query, FilterRegistry::with_defaults());
    if let Some(filter) = parsed.invalid_filters.first() {
        return (
            format!("The \u{201c}{filter}:\u{201d} filter is incomplete or not valid."),
            "",
        );
    }
    let action = if everywhere { "" } else { "Search everywhere" };
    ("No matching items found.".to_owned(), action)
}

fn apply_terminal_directory_error(
    file_list: &mut FileListView,
    status: DirectoryEnumerationStatus,
) {
    // Terminal directory failures MUST clear all actionable rows and selection so
    // stale targets cannot be selected or acted upon, while preserving a retry path.
    file_list.set_items(Vec::new(), false);
    file_list.set_empty_state(directory_error_headline(status), "Retry");
}

#[cfg(test)]
fn apply_directory_snapshot_to_file_list(
    file_list: &mut FileListView,
    dir_path: &str,
    dir: &SnapshotDirectory,
    show_ext: bool,
    show_hidden: bool,
) -> DirectoryEnumerationStatus {
    apply_directory_snapshot_to_file_list_with_mode(
        file_list,
        dir_path,
        dir,
        show_ext,
        show_hidden,
        ListReplaceMode::Navigation,
    )
}

fn apply_directory_snapshot_to_file_list_with_mode(
    file_list: &mut FileListView,
    dir_path: &str,
    dir: &SnapshotDirectory,
    show_ext: bool,
    show_hidden: bool,
    mode: ListReplaceMode,
) -> DirectoryEnumerationStatus {
    if dir.status != DirectoryEnumerationStatus::Success {
        apply_terminal_directory_error(file_list, dir.status);
        return dir.status;
    }

    file_list.set_empty_state("", "");
    let mut items = Vec::with_capacity(dir.entries.len());
    for entry in &dir.entries {
        if !show_hidden && (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            continue;
        }
        items.push(snapshot_entry_to_explorer_item(dir_path, entry, show_ext));
    }
    let sort_field = file_list.sort_field();
    let sort_asc = file_list.sort_ascending();
    FileListView::sort_items_with_options(
        &mut items,
        sort_field,
        sort_asc,
        file_list.folders_first(),
        file_list.natural_sort(),
    );
    let _ = file_list.replace_items(items, mode);
    DirectoryEnumerationStatus::Success
}

#[allow(clippy::too_many_arguments)]
fn refresh_file_list_from_snapshot_if_changed(
    file_list: &mut FileListView,
    last_signature: &mut Option<DirectoryRenderSignature>,
    directory_status: &mut DirectoryEnumerationStatus,
    is_partial_fallback: &mut bool,
    dir_path: &str,
    dir: &SnapshotDirectory,
    show_ext: bool,
    show_hidden: bool,
) -> Option<ListRefreshOutcome> {
    let sig = compute_directory_render_signature(dir_path, dir, show_ext, show_hidden);
    if last_signature.as_ref() == Some(&sig) {
        return None;
    }
    *last_signature = Some(sig);

    if dir.status != DirectoryEnumerationStatus::Success {
        let had_selection = file_list.selected_count() > 0;
        let had_rename = file_list.is_renaming();
        apply_terminal_directory_error(file_list, dir.status);
        *directory_status = dir.status;
        *is_partial_fallback = true;
        return Some(ListRefreshOutcome {
            selection_changed: had_selection,
            focus_changed: had_selection,
            rename_cancelled: had_rename,
            rename_reindexed: false,
        });
    }

    file_list.set_empty_state("", "");
    let mut items = Vec::with_capacity(dir.entries.len());
    for entry in &dir.entries {
        if !show_hidden && (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            continue;
        }
        items.push(snapshot_entry_to_explorer_item(dir_path, entry, show_ext));
    }
    let sort_field = file_list.sort_field();
    let sort_asc = file_list.sort_ascending();
    FileListView::sort_items_with_options(
        &mut items,
        sort_field,
        sort_asc,
        file_list.folders_first(),
        file_list.natural_sort(),
    );
    let outcome = file_list.replace_items(items, ListReplaceMode::SameFolderRefresh);
    *directory_status = DirectoryEnumerationStatus::Success;
    *is_partial_fallback = false;
    Some(outcome)
}

fn resolve_dark_theme(settings: &Settings) -> bool {
    match settings.theme {
        ThemePreference::Dark => true,
        ThemePreference::Light => false,
        ThemePreference::FollowSystem => system_prefers_dark_mode(),
    }
}

/// Delivers the result of an archive task to the window that started it.
fn archive_done_notifier(hwnd: HWND) -> impl FnOnce(ArchiveOperationResult) + Send + 'static {
    let raw = hwnd.0 as usize;
    move |result| {
        let boxed = Box::into_raw(Box::new(result));
        // SAFETY: The window takes ownership of `boxed`, or it is reclaimed if posting fails.
        unsafe {
            if PostMessageW(
                Some(HWND(raw as *mut c_void)),
                K_WM_APP_ARCHIVE_DONE,
                WPARAM(0),
                LPARAM(boxed as isize),
            )
            .is_err()
            {
                drop(Box::from_raw(boxed));
            }
        }
    }
}

fn initial_location(startup: &str) -> NavigationLocation {
    if startup.is_empty() || startup.eq_ignore_ascii_case("home") {
        return NavigationLocation::home();
    }
    for view in ["This PC", "Gallery"] {
        if startup.eq_ignore_ascii_case(view) {
            return NavigationLocation::from_path(view);
        }
    }
    let parsed = parse_navigation_path_with(startup, expand_environment_variables);
    NavigationLocation::from_path(if parsed.path.is_empty() {
        default_system_drive_root()
    } else {
        parsed.path
    })
}

/// The restored position of a window, and whether it is (or was before minimizing) maximized.
fn window_placement(hwnd: HWND) -> Option<(RECT, bool)> {
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `placement` is a writable structure whose `length` is set.
    unsafe { GetWindowPlacement(hwnd, &mut placement) }.ok()?;
    let maximized = placement.showCmd == SW_MAXIMIZE.0 as u32
        || (placement.showCmd == SW_SHOWMINIMIZED.0 as u32
            && placement.flags.contains(WPF_RESTORETOMAXIMIZED));
    Some((placement.rcNormalPosition, maximized))
}

/// Moves a hidden window to a saved position unless no monitor shows that position any more.
fn place_window(hwnd: HWND, rect: RECT) -> bool {
    const K_MIN_WIDTH: i32 = 480;
    const K_MIN_HEIGHT: i32 = 320;
    if rect.right.saturating_sub(rect.left) < K_MIN_WIDTH
        || rect.bottom.saturating_sub(rect.top) < K_MIN_HEIGHT
    {
        return false;
    }
    let placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        showCmd: SW_HIDE.0 as u32,
        rcNormalPosition: rect,
        ..Default::default()
    };
    // SAFETY: `rect` and `placement` are valid for the duration of the calls.
    unsafe {
        !MonitorFromRect(&rect, MONITOR_DEFAULTTONULL).is_invalid()
            && SetWindowPlacement(hwnd, &placement).is_ok()
    }
}

/// Tells every other FastFiles+ window, also those of other processes, to reload pinned folders.
fn announce_session_change(sender: HWND, recents_cleared: bool) {
    let class_name = to_wide_null(K_SHELL_CLASS_NAME);
    let mut previous = None;
    loop {
        // SAFETY: `class_name` is NUL-terminated; a window that closes meanwhile ends the walk.
        let found =
            unsafe { FindWindowExW(None, previous, PCWSTR(class_name.as_ptr()), PCWSTR::null()) };
        let Ok(hwnd) = found else {
            break;
        };
        if hwnd.0.is_null() {
            break;
        }
        if hwnd != sender {
            // SAFETY: The message carries no pointer.
            unsafe {
                let _ = PostMessageW(
                    Some(hwnd),
                    K_WM_APP_SESSION_CHANGED,
                    WPARAM(usize::from(recents_cleared)),
                    LPARAM(0),
                );
            }
        }
        previous = Some(hwnd);
    }
}

fn location_to_view_kind(loc: &NavigationLocation) -> ExplorerViewKind {
    if loc.is_home() {
        return ExplorerViewKind::Home;
    }
    let p = loc.path();
    if p.is_empty() || p.eq_ignore_ascii_case("This PC") {
        ExplorerViewKind::ThisPc
    } else if p.eq_ignore_ascii_case("Gallery") {
        ExplorerViewKind::Gallery
    } else if p.starts_with(K_SPECIAL_DISK_MAP_PREFIX) {
        ExplorerViewKind::DiskMap
    } else if p.starts_with(K_SPECIAL_STORAGE_ANALYSIS_PREFIX) {
        ExplorerViewKind::StorageAnalysis
    } else {
        ExplorerViewKind::Folder
    }
}

fn explorer_item_from_storage(item: BridgeFileItem) -> ExplorerFileItem {
    ExplorerFileItem {
        name: item.name,
        full_path: item.full_path,
        parent_path: item.parent_path,
        extension: item.extension,
        type_label: item.type_label,
        size_bytes: item.size_bytes,
        allocated_size_bytes: item.allocated_size_bytes,
        allocated_size_known: item.allocated_size_known,
        modified_time: item.modified_time,
        created_time: item.created_time,
        attributes: item.attributes,
        is_directory: item.is_directory,
        is_cloud_placeholder: item.is_cloud_placeholder,
        is_hidden: item.is_hidden,
        persistent_indexed: item.persistent_indexed,
        volume_row_id: item.volume_row_id,
        frn: item.frn,
        parent_frn: item.parent_frn,
        ..Default::default()
    }
}

fn display_path_for_location(loc: &NavigationLocation) -> String {
    if loc.is_home() {
        return String::new();
    }
    let p = loc.path();
    if let Some(rest) = p.strip_prefix(K_SPECIAL_DISK_MAP_PREFIX) {
        return rest.to_owned();
    }
    if let Some(rest) = p.strip_prefix(K_SPECIAL_STORAGE_ANALYSIS_PREFIX) {
        return rest.to_owned();
    }
    if p.is_empty() {
        return "This PC".to_owned();
    }
    p.to_owned()
}

fn point_in_rect(rect: RectF, x: f32, y: f32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

fn convert_surface_nodes(
    ns: UiaSurfaceNamespace,
    root_key: UiaNodeKey,
    surf_nodes: &[UiaSurfaceNodeDesc],
    focus_str: Option<&str>,
    out_nodes: &mut Vec<UiaNodeDescriptor>,
    root_children: &mut Vec<UiaNodeKey>,
    focus_key: &mut Option<UiaNodeKey>,
) {
    let mut children_map: std::collections::HashMap<String, Vec<UiaNodeKey>> =
        std::collections::HashMap::new();
    for n in surf_nodes {
        let key = UiaNodeKey::new(ns, uia_hash_str(&n.key), 0);
        if n.parent_key.is_empty() {
            root_children.push(key);
        } else {
            children_map
                .entry(n.parent_key.clone())
                .or_default()
                .push(key);
        }
    }
    for n in surf_nodes {
        let key = UiaNodeKey::new(ns, uia_hash_str(&n.key), 0);
        let parent = if n.parent_key.is_empty() {
            Some(root_key)
        } else {
            Some(UiaNodeKey::new(ns, uia_hash_str(&n.parent_key), 0))
        };
        if focus_str.is_some_and(|fs| fs == n.key) {
            *focus_key = Some(key);
        }
        out_nodes.push(UiaNodeDescriptor {
            key,
            control_type: n.control_type,
            name: n.name.clone(),
            automation_id: n.automation_id.clone(),
            // The path also tells apart items that reuse a position-based key.
            help_text: n.value.clone(),
            bounds_dip: n.bounds_dip,
            is_keyboard_focusable: true,
            supports_selection_item: n.control_type == UIA_CONTROL_LIST_ITEM,
            is_selected: n.selected,
            supports_invoke: n.control_type == UIA_CONTROL_BUTTON
                || n.control_type == UIA_CONTROL_LIST_ITEM,
            supports_scroll_item: true,
            supports_expand_collapse: n.has_expand_collapse,
            expand_collapse_state: if !n.has_expand_collapse {
                ExpandCollapseState_LeafNode
            } else if n.expanded {
                ExpandCollapseState_Expanded
            } else {
                ExpandCollapseState_Collapsed
            },
            parent,
            children: children_map.remove(&n.key).unwrap_or_default(),
            action_binding: UiaActionBinding::NodeOnly,
            ..Default::default()
        });
    }
}

fn show_shell_properties(owner: HWND, path: &str) {
    if path.is_empty()
        || crate::features::quick_actions::refuse_name_windows_would_change(owner, path)
    {
        return;
    }
    let verb = to_wide_null("properties");
    let file = to_wide_null(path);
    // SAFETY: `verb` and `file` are NUL-terminated UTF-16 strings valid for `ShellExecuteW`.
    unsafe {
        let _ = ShellExecuteW(
            Some(owner),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOW,
        );
    }
}

#[cfg(test)]
mod tests {
    /// A command offered in the palette or bound to a key must do something.
    #[test]
    fn every_registered_command_is_handled() {
        let source = include_str!("window_shell.rs");
        let start = source.find("fn execute_command_id").expect("handler");
        let body = &source[start..];
        let body = &body[..body.find("fn handle_global_shortcut").expect("end")];
        let mut registry = super::CommandRegistry::new();
        assert!(super::register_baseline_commands(&mut registry, &|_| {
            super::noop_handler()
        }));
        let unhandled: Vec<&str> = registry
            .commands()
            .iter()
            .map(|command| command.command_id.as_str())
            .filter(|id| !body.contains(&format!("\"{id}\"")))
            .collect();
        assert!(
            unhandled.is_empty(),
            "commands without effect: {unhandled:?}"
        );
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::shell_bridge::BridgeFileOpFailure;
    use ff_protocol::snapshot_format::SnapshotDirectoryEntry;
    use tempfile::TempDir;
    use windows::Win32::System::Ole::DROPEFFECT_LINK;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SetKeyboardState, VIRTUAL_KEY, VK_F4, VK_LCONTROL, VK_SPACE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{MSG, SW_HIDE, SetWindowTextW};

    mod navigation_tests;
    mod pointer_tests;
    mod selection_tests;
    mod storage_refresh_tests;

    #[test]
    fn handle_filter_rejects_foreign_or_null_hwnd_without_crash() {
        let msg = MSG::default();
        assert!(!WindowShell::handle_message_filter(HWND::default(), &msg));
        assert!(!WindowShell::is_shell_window(HWND::default()));
        assert!(!WindowShell::handle_message_filter(
            HWND(0xDEADusize as *mut c_void),
            &msg
        ));
    }

    #[test]
    fn d2_shell_terminal_directory_error_clears_selection_and_restores_on_retry() {
        let tmp = TempDir::new().expect("tempdir");
        std::fs::write(tmp.path().join("alpha.txt"), b"a").expect("alpha");
        std::fs::write(tmp.path().join("beta.txt"), b"bb").expect("beta");
        let dir_str = tmp.path().to_string_lossy().into_owned();

        let retry_hits = Arc::new(AtomicUsize::new(0));
        let retry_hits_cb = Arc::clone(&retry_hits);
        let mut file_list = FileListView::new();
        file_list.callbacks.on_empty_action = Some(Box::new(move || {
            retry_hits_cb.fetch_add(1, Ordering::AcqRel);
        }));

        // 1) Initial load from live enumeration populates rows and allows selection.
        let initial_dir =
            EngineClient::enum_directory_local_fallback(&dir_str).expect("initial local enum");
        assert_eq!(initial_dir.status, DirectoryEnumerationStatus::Success);
        let st = apply_directory_snapshot_to_file_list(
            &mut file_list,
            &dir_str,
            &initial_dir,
            true,
            true,
        );
        assert_eq!(st, DirectoryEnumerationStatus::Success);
        assert_eq!(file_list.item_count(), 2);
        assert_eq!(file_list.empty_state(), ("", ""));
        file_list.select_all();
        assert_eq!(file_list.selected_paths().len(), 2);
        assert_eq!(file_list.selected_items().len(), 2);

        // 2) AccessDenied snapshot (even if carrying stale entries) MUST clear all rows &
        // selection so commands have no stale targets, while offering Retry.
        let denied_with_stale = SnapshotDirectory {
            status: DirectoryEnumerationStatus::AccessDenied,
            entries: vec![SnapshotDirectoryEntry {
                name: "stale_target.txt".encode_utf16().collect(),
                size_bytes: 42,
                ..Default::default()
            }],
            ..Default::default()
        };
        let st_denied = apply_directory_snapshot_to_file_list(
            &mut file_list,
            &dir_str,
            &denied_with_stale,
            true,
            true,
        );
        assert_eq!(st_denied, DirectoryEnumerationStatus::AccessDenied);
        assert_eq!(file_list.item_count(), 0);
        assert!(file_list.selected_paths().is_empty());
        assert!(file_list.selected_items().is_empty());
        assert_eq!(
            file_list.empty_state(),
            ("Access denied to this folder.", "Retry")
        );
        assert!(file_list.trigger_empty_action());
        assert_eq!(retry_hits.load(Ordering::Acquire), 1);

        // 3) NotFound terminal error also leaves zero actionable targets.
        apply_terminal_directory_error(&mut file_list, DirectoryEnumerationStatus::NotFound);
        assert_eq!(file_list.item_count(), 0);
        assert!(file_list.selected_paths().is_empty());
        assert_eq!(
            file_list.empty_state(),
            ("This folder is no longer available.", "Retry")
        );

        // 4) Restore access / mutate folder on disk and compare restored rows against fresh enum.
        std::fs::remove_file(tmp.path().join("alpha.txt")).expect("remove alpha");
        std::fs::write(tmp.path().join("gamma.txt"), b"ggg").expect("gamma");
        let fresh_dir =
            EngineClient::enum_directory_local_fallback(&dir_str).expect("fresh local enum");
        assert_eq!(fresh_dir.status, DirectoryEnumerationStatus::Success);
        let st_restored =
            apply_directory_snapshot_to_file_list(&mut file_list, &dir_str, &fresh_dir, true, true);
        assert_eq!(st_restored, DirectoryEnumerationStatus::Success);
        assert_eq!(file_list.empty_state(), ("", ""));
        let names: Vec<String> = file_list.items().iter().map(|i| i.name.clone()).collect();
        let mut expected: Vec<String> = fresh_dir
            .entries
            .iter()
            .map(|e| String::from_utf16_lossy(&e.name))
            .collect();
        expected.sort();
        assert_eq!(names, expected);
        assert_eq!(names, vec!["beta.txt", "gamma.txt"]);
    }

    #[test]
    fn g1_g2_inspector_units_known_zero_rapid_aba_dual_pane_replacement_and_cold_arrival() {
        use super::super::engine_client::AllocationCoverage;

        let make_folder_item = |path: &str, vol: i64, frn: u64| ExplorerFileItem {
            name: file_name_of(path),
            full_path: path.to_owned(),
            parent_path: r"C:\Work".to_owned(),
            is_directory: true,
            volume_row_id: vol,
            frn,
            frn_high: 0,
            ..Default::default()
        };

        // --- Part 1 (G1): Inspector preserves exact, legacy V1, partial, known-zero, and unavailable ---
        let mut inspector = ExplorerInspectorPane::new();
        let sub_a = make_folder_item(r"C:\Work\Alpha", 1, 100);
        inspector.set_selection(vec![sub_a.clone()], "Work", 1, 0, true, r"C:\Work");
        assert_eq!(
            inspector.folder_aggregate_state(),
            InspectorFolderAggregateState::Pending
        );
        assert_eq!(inspector.format_folder_size_display(), "Calculating...");

        // Exact G1 fixture: (7 items, 9000 logical, 12288 alloc, 7/7 known)
        let exact = FolderAggregateDelivery {
            request_id: 1,
            status: FolderAggregateStatus::Resolved,
            item_count: 7,
            logical_size_bytes: 9_000,
            allocated_size_bytes: 12_288,
            allocated_bytes_known_count: 7,
            allocated_bytes_total_count: 7,
            allocation_coverage: AllocationCoverage::Complete { total_count: 7 },
        };
        assert!(inspector.apply_folder_aggregate(r"C:\Work\Alpha", exact));
        assert!(inspector.format_folder_size_display().contains("7 items"));
        assert!(!inspector.format_folder_size_display().contains("14 items"));
        assert_eq!(
            inspector.format_folder_allocated_display().as_deref(),
            Some("12.0 KB")
        );

        // Legacy V1 reply: allocation Unknown, logical & count intact
        let legacy = FolderAggregateDelivery {
            request_id: 2,
            status: FolderAggregateStatus::Resolved,
            item_count: 7,
            logical_size_bytes: 9_000,
            allocated_size_bytes: 0,
            allocated_bytes_known_count: 0,
            allocated_bytes_total_count: 0,
            allocation_coverage: AllocationCoverage::Unknown,
        };
        assert!(inspector.apply_folder_aggregate(r"C:\Work\Alpha", legacy));
        assert!(inspector.format_folder_size_display().contains("7 items"));
        assert_eq!(
            inspector.format_folder_allocated_display().as_deref(),
            Some("Unknown")
        );

        // Partial + Incomplete reply: ends pending state with incomplete & partial coverage
        let partial = FolderAggregateDelivery {
            request_id: 3,
            status: FolderAggregateStatus::Incomplete,
            item_count: 10,
            logical_size_bytes: 50_000,
            allocated_size_bytes: 32_768,
            allocated_bytes_known_count: 4,
            allocated_bytes_total_count: 10,
            allocation_coverage: AllocationCoverage::Partial {
                known_count: 4,
                total_count: 10,
            },
        };
        assert!(inspector.apply_folder_aggregate(r"C:\Work\Alpha", partial));
        assert!(
            inspector
                .format_folder_size_display()
                .contains("incomplete")
        );
        assert!(
            inspector
                .format_folder_allocated_display()
                .unwrap()
                .contains("partial, 4/10 known")
        );

        // Known zero allocation: displays "0 B", distinct from "Unknown" and "Unavailable"
        let known_zero = FolderAggregateDelivery {
            request_id: 4,
            status: FolderAggregateStatus::Resolved,
            item_count: 3,
            logical_size_bytes: 0,
            allocated_size_bytes: 0,
            allocated_bytes_known_count: 3,
            allocated_bytes_total_count: 3,
            allocation_coverage: AllocationCoverage::Complete { total_count: 3 },
        };
        assert!(inspector.apply_folder_aggregate(r"C:\Work\Alpha", known_zero));
        assert_eq!(
            inspector.format_folder_allocated_display().as_deref(),
            Some("0 B")
        );

        // NotFound / unavailable ends pending state explicitly
        assert!(
            inspector
                .apply_folder_aggregate(r"C:\Work\Alpha", FolderAggregateDelivery::unavailable(5))
        );
        assert_eq!(
            inspector.folder_aggregate_state(),
            InspectorFolderAggregateState::Unavailable
        );
        assert_eq!(inspector.format_folder_size_display(), "Unavailable");

        // --- Part 2 (G2): Cold selection, rapid A->B->A, dual-pane identical paths, same-path FRN replacement ---
        let mut tracker = FolderAggregateTracker::default();

        // Cold child selection before snapshot arrives -> WaitColdIdentity, then RequestNew on arrival
        let cold_a = FolderAggregateTarget {
            pane_idx: 0,
            pane_epoch: 1,
            folder_path: r"C:\Work\Alpha".to_owned(),
            volume_row_id: 0,
            frn_low: 0,
            frn_high: 0,
            is_selected_child: true,
        };
        assert_eq!(
            tracker.reconcile(Some(cold_a.clone()), true),
            AggregateTargetDecision::WaitColdIdentity
        );
        // If snapshot arrives without indexed coverage, settle Unavailable instead of stranding
        assert_eq!(
            tracker.reconcile(Some(cold_a), false),
            AggregateTargetDecision::MarkUnavailable
        );

        // Rapid A -> B -> A selection
        let target_a = FolderAggregateTarget {
            pane_idx: 0,
            pane_epoch: 1,
            folder_path: r"C:\Work\Alpha".to_owned(),
            volume_row_id: 1,
            frn_low: 100,
            frn_high: 0,
            is_selected_child: true,
        };
        let target_b = FolderAggregateTarget {
            pane_idx: 0,
            pane_epoch: 1,
            folder_path: r"C:\Work\Beta".to_owned(),
            volume_row_id: 1,
            frn_low: 200,
            frn_high: 0,
            is_selected_child: true,
        };
        assert_eq!(
            tracker.reconcile(Some(target_a.clone()), false),
            AggregateTargetDecision::RequestNew
        );
        tracker.bind_request_id(10);
        assert_eq!(
            tracker.reconcile(Some(target_b.clone()), false),
            AggregateTargetDecision::RequestNew
        );
        tracker.bind_request_id(11);
        assert_eq!(
            tracker.reconcile(Some(target_a.clone()), false),
            AggregateTargetDecision::RequestNew
        );
        tracker.bind_request_id(12);

        // Late replies for req 10 (old A) and req 11 (B) MUST be rejected; only req 12 matches!
        assert!(!tracker.matches_inspector_delivery(0, &target_a, 10));
        assert!(!tracker.matches_inspector_delivery(0, &target_b, 11));
        assert!(tracker.matches_inspector_delivery(0, &target_a, 12));

        // Identical path in pane 1 MUST NOT satisfy pane 0's inspector (and vice versa)
        let target_a_pane1 = FolderAggregateTarget {
            pane_idx: 1,
            ..target_a.clone()
        };
        assert!(!tracker.matches_inspector_delivery(0, &target_a_pane1, 12));
        assert!(!tracker.matches_inspector_delivery(1, &target_a, 12));

        // Same-path replacement (FRN 100 deleted & recreated as FRN 999)
        let target_a_replaced = FolderAggregateTarget {
            frn_low: 999,
            ..target_a.clone()
        };
        assert_eq!(
            tracker.reconcile(Some(target_a_replaced.clone()), false),
            AggregateTargetDecision::RequestNew
        );
        tracker.bind_request_id(13);
        assert!(!tracker.matches_inspector_delivery(0, &target_a, 12));
        assert!(tracker.matches_inspector_delivery(0, &target_a_replaced, 13));

        // FileListView identity gating rejects stale FRN 100 after replacement to FRN 999
        let mut flv = FileListView::new();
        flv.set_items(vec![make_folder_item(r"C:\Work\Alpha", 1, 999)], false);
        assert!(!flv.update_folder_size_for_identity(r"C:\Work\Alpha", 1, 100, 0, 1234, 5));
        assert!(!flv.items()[0].folder_size_known);
        assert!(flv.update_folder_size_for_identity(r"C:\Work\Alpha", 1, 999, 0, 9000, 7));
        assert!(flv.items()[0].folder_size_known);
        assert_eq!(flv.items()[0].folder_size_bytes, 9000);
        assert_eq!(flv.items()[0].folder_item_count, 7);
    }

    #[test]
    fn r1_dual_pane_unrelated_generation_causes_zero_resets_and_same_folder_preserves_survivors() {
        let make_entry = |name: &str, frn: u64, size: u64| SnapshotDirectoryEntry {
            name: name.encode_utf16().collect(),
            is_directory: false,
            size_bytes: size,
            volume_row_id: 1,
            file_id_low: frn,
            ..Default::default()
        };

        let dir_left_v1 = SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            volume_row_id: 1,
            directory_id_low: 10,
            entries: vec![
                make_entry("doc_a.txt", 101, 100),
                make_entry("doc_b.txt", 102, 200),
                make_entry("doc_c.txt", 103, 300),
            ],
            ..Default::default()
        };
        let dir_right_v1 = SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            volume_row_id: 1,
            directory_id_low: 20,
            entries: vec![
                make_entry("pic_1.png", 201, 1024),
                make_entry("pic_2.png", 202, 2048),
            ],
            ..Default::default()
        };

        let mut left_list = FileListView::new();
        let mut left_sig: Option<DirectoryRenderSignature> = None;
        let mut left_status = DirectoryEnumerationStatus::Success;
        let mut left_partial = false;

        let mut right_list = FileListView::new();
        let mut right_sig: Option<DirectoryRenderSignature> = None;
        let mut right_status = DirectoryEnumerationStatus::Success;
        let mut right_partial = false;

        // Initial load of both panes.
        assert!(
            refresh_file_list_from_snapshot_if_changed(
                &mut left_list,
                &mut left_sig,
                &mut left_status,
                &mut left_partial,
                r"C:\Left",
                &dir_left_v1,
                true,
                true,
            )
            .is_some()
        );
        assert!(
            refresh_file_list_from_snapshot_if_changed(
                &mut right_list,
                &mut right_sig,
                &mut right_status,
                &mut right_partial,
                r"C:\Right",
                &dir_right_v1,
                true,
                true,
            )
            .is_some()
        );

        // User starts renaming doc_b.txt in left pane, and has multiselect in right pane.
        left_list.select_index(1, false);
        assert!(left_list.begin_inline_rename_draft_for_test("doc_b_new.txt"));
        left_list.set_scroll_y_for_test(48.0);
        right_list.select_index(0, false);
        right_list.add_to_selection(1);

        let left_reps_before = left_list.replacement_count();

        // Snapshot generation 2: ONLY right pane changes (pic_3.png added). Left pane is unchanged.
        let dir_right_v2 = SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            volume_row_id: 1,
            directory_id_low: 20,
            entries: vec![
                make_entry("pic_0.png", 200, 512),
                make_entry("pic_1.png", 201, 1024),
                make_entry("pic_2.png", 202, 2048),
            ],
            ..Default::default()
        };

        let left_res = refresh_file_list_from_snapshot_if_changed(
            &mut left_list,
            &mut left_sig,
            &mut left_status,
            &mut left_partial,
            r"C:\Left",
            &dir_left_v1,
            true,
            true,
        );
        let right_res = refresh_file_list_from_snapshot_if_changed(
            &mut right_list,
            &mut right_sig,
            &mut right_status,
            &mut right_partial,
            r"C:\Right",
            &dir_right_v2,
            true,
            true,
        );

        // Left pane MUST have ZERO replacements, intact draft, focus, selection, and scroll!
        assert!(left_res.is_none());
        assert_eq!(left_list.replacement_count(), left_reps_before);
        assert!(left_list.is_renaming());
        assert_eq!(
            left_list.rename_draft_text_for_test(),
            Some("doc_b_new.txt")
        );
        assert_eq!(left_list.scroll_y(), 48.0);

        // Right pane refreshed and preserved surviving multiselect (FRN 201 and 202 shifted to 1, 2).
        assert!(right_res.is_some());
        let right_sel_frns: Vec<u64> = right_list
            .selected_items()
            .into_iter()
            .map(|i| i.frn)
            .collect();
        assert_eq!(right_sel_frns, vec![201, 202]);

        // Snapshot generation 3: left pane changes — doc_b.txt is replaced at same path with FRN 999.
        let dir_left_v2 = SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            volume_row_id: 1,
            directory_id_low: 10,
            entries: vec![
                make_entry("doc_a.txt", 101, 100),
                make_entry("doc_b.txt", 999, 200),
                make_entry("doc_c.txt", 103, 300),
            ],
            ..Default::default()
        };
        let left_res2 = refresh_file_list_from_snapshot_if_changed(
            &mut left_list,
            &mut left_sig,
            &mut left_status,
            &mut left_partial,
            r"C:\Left",
            &dir_left_v2,
            true,
            true,
        )
        .expect("changed content must refresh");
        assert!(left_res2.rename_cancelled);
        assert!(!left_list.is_renaming());
        assert!(left_list.selected_indices().is_empty());

        // Inspector multi-selection summary handles 50,000 items with ZERO retained item clones.
        let mut inspector = ExplorerInspectorPane::new();
        inspector.set_selection_summary(
            None,
            Some(InspectorMultiSelectionSummary {
                total_count: 50_000,
                file_count: 47_500,
                folder_count: 2_500,
                total_file_bytes: 123_456_789,
            }),
            "Big",
            50_000,
            123_456_789,
            true,
            r"C:\Big",
        );
        assert_eq!(inspector.retained_item_count(), 0);
        assert_eq!(
            inspector.multi_selection_summary().unwrap().total_count,
            50_000
        );
    }

    #[test]
    fn q2_q3_coverage_separation_and_sort_wire_mapping() {
        assert_eq!(
            map_explorer_sort_to_wire(ExplorerSortField::Relevance, true),
            (0, false, true)
        );
        assert_eq!(
            map_explorer_sort_to_wire(ExplorerSortField::Name, true),
            (1, false, true)
        );
        assert_eq!(
            map_explorer_sort_to_wire(ExplorerSortField::Name, false),
            (1, true, true)
        );
        assert_eq!(
            map_explorer_sort_to_wire(ExplorerSortField::Path, false),
            (2, true, true)
        );
        assert_eq!(
            map_explorer_sort_to_wire(ExplorerSortField::Size, false),
            (3, true, true)
        );
        assert_eq!(
            map_explorer_sort_to_wire(ExplorerSortField::DateModified, false),
            (4, true, true)
        );
        assert_eq!(
            map_explorer_sort_to_wire(ExplorerSortField::Type, true),
            (1, false, false)
        );

        let make_ctx = |scope_code: u8, everywhere: bool, cov: ScopeCoverage| ActiveSearchContext {
            pane_epoch: 1,
            engine_request_id: 1,
            local_gen: 0,
            effective_query: "foo".to_owned(),
            scope_code,
            scope_path: r"C:\Work".to_owned(),
            everywhere,
            show_hidden: false,
            sort_field: ExplorerSortField::Size,
            sort_ascending: false,
            sort_supported_by_engine: true,
            used_hidden_filter_clause: true,
            scope_coverage: cov,
            rows: SearchRows::Replace,
        };

        // Proven covered empty response is authoritative -> NO redundant local scan!
        assert!(!should_run_local_fallback_for_search_response(
            IndexedSearchStatus::Completed,
            0,
            &make_ctx(1, false, ScopeCoverage::Covered),
        ));
        // Direct folder watch (scope 0) is authoritative -> NO redundant local scan!
        assert!(!should_run_local_fallback_for_search_response(
            IndexedSearchStatus::Completed,
            0,
            &make_ctx(0, false, ScopeCoverage::WatchedFolderOnly),
        ));
        // Recursive subtree on folder-watch-only (scope 1) -> falls back to local subtree walk!
        assert!(should_run_local_fallback_for_search_response(
            IndexedSearchStatus::Completed,
            0,
            &make_ctx(1, false, ScopeCoverage::WatchedFolderOnly),
        ));
        // Uncertain coverage on folder scope -> falls back to local walk!
        assert!(should_run_local_fallback_for_search_response(
            IndexedSearchStatus::Completed,
            0,
            &make_ctx(1, false, ScopeCoverage::Uncertain),
        ));
        // Unavailable always falls back!
        assert!(should_run_local_fallback_for_search_response(
            IndexedSearchStatus::Unavailable,
            0,
            &make_ctx(3, true, ScopeCoverage::Covered),
        ));
    }

    fn new_headless_shell_for_uia_test() -> WindowShell {
        let actions = Arc::new(Mutex::new(VecDeque::new()));
        let uia_owner_state = Arc::new(UiaOwnerState::new());
        let uia_snapshot = Arc::new(UiaTreeSnapshot::new(
            HWND::default(),
            Arc::clone(&uia_owner_state),
            1.0,
        ));
        let uia_channel = Arc::new(UiaMutationChannel::new(
            HWND::default(),
            K_WM_APP_UIA_MUTATION,
        ));
        let uia_advised = Arc::new(UiaAdvisedEvents::new());
        let uia_router = ff_ui_core::uia::UiaEventRouter::default();
        let workspace = NavigationWorkspace::new(r"C:\Work");
        let file_ops = Arc::new(FileOperations::new());
        let preview_delivery = Arc::new(PreviewDeliverySlot::new_closed());
        let preview_host = create_preview_host_with_slot(Arc::clone(&preview_delivery));

        WindowShell {
            hwnd: HWND::default(),
            actions: Arc::clone(&actions),
            settings: Settings::default(),
            dark_theme: false,
            window_active: true,
            renderer: D2DRenderer::new(),
            nc_max_state: NcMaximizeButtonState::default(),
            tracking_mouse_leave: false,
            marquee_timer_active: false,
            path_lookup: None,
            shortcuts: ShortcutMap::new(),
            drop_target: None,
            engine: Arc::new(EngineClient::new()),
            engine_state: EngineConnectionState::Starting,
            engine_privileged_active: false,
            engine_has_coverage: false,
            local_search_delivery: Arc::new(LocalSearchDeliverySlot::new()),
            local_search: None,
            worker_delivery_poll_active: false,
            folder_worker: None,
            icon_cache: None,
            thumbnail_cache: None,
            drives: Vec::new(),
            workspace,
            panes: [
                PaneViewState::new(0, Arc::clone(&actions)),
                PaneViewState::new(1, Arc::clone(&actions)),
            ],
            sidebar_width_dip: 240.0,
            inspector_width_dip: 310.0,
            inspector_mode: InspectorPaneMode::None,
            splitter_dragging: None,
            focus_region: FocusRegion::CenterView,
            chrome: ExplorerChrome::new(),
            sidebar: ExplorerSidebar::new(),
            home_view: HomeView::new(),
            this_pc_view: ThisPcView::new(),
            gallery_view: GalleryView::new(0),
            inspector: ExplorerInspectorPane::new(),
            disk_map: DiskMapView::new(),
            storage_analysis: StorageAnalysisView::new(),
            scanner: ParallelStorageScanner::new(),
            storage_scan_delivery: Arc::new(StorageScanDeliverySlot::new()),
            storage_tree_cache: BoundedStorageTreeCache::single_scope(),
            committed_category_ruleset: Arc::new(StorageCategoryRuleset::from_defaults(0)),
            active_storage_scan_scope: None,
            active_storage_scan_id: 0,
            displayed_storage_scope: String::new(),
            archive_worker: ArchiveWorker::new(),
            file_ops,
            preview_delivery,
            preview_window_gen: 0,
            preview_host,
            command_palette: None,
            settings_dialog: None,
            quick_look: QuickLookWindow::new(),
            quick_look_sibling_cache: [
                (0, ExplorerSortField::Name, true, std::sync::Weak::new()),
                (0, ExplorerSortField::Name, true, std::sync::Weak::new()),
            ],
            transient_status: String::new(),
            last_operation_errors: Vec::new(),
            active_preview_req_id: 0,
            active_preview_path: String::new(),
            active_preview_revision: None,
            aggregate_tracker: FolderAggregateTracker::default(),
            current_rects: ExplorerShellRects::default(),
            content_rect: RectF::new(240.0, 126.0, 1000.0, 700.0),
            left_pane_rect: RectF::new(240.0, 126.0, 1000.0, 700.0),
            right_pane_rect: RectF::default(),
            sidebar_splitter_rect: RectF::default(),
            inspector_splitter_rect: RectF::default(),
            uia_owner_state,
            uia_snapshot,
            uia_channel,
            uia_advised,
            uia_root_simple: None,
            uia_router,
            uia_client_requested: false,
            uia_tree_dirty: false,
            uia_last_published: None,
        }
    }

    #[test]
    fn ctrl_shift_drop_creates_a_link() {
        let source = [r"C:\Alpha\file.txt".to_owned()];
        let all = DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0 | DROPEFFECT_LINK.0;
        let (ctrl, shift) = (K_MK_CONTROL as u32, K_MK_SHIFT as u32);
        for (keys, expected) in [
            (ctrl | shift, BridgeFileOpKind::Link),
            (ctrl, BridgeFileOpKind::Copy),
            (shift, BridgeFileOpKind::Move),
        ] {
            let effect =
                crate::features::OleDragDrop::determine_drop_effect(keys, all, &source, r"C:\Beta");
            assert_eq!(drop_operation_kind(effect), expected);
        }
    }

    #[test]
    fn only_a_cut_that_was_moved_entirely_leaves_the_clipboard() {
        let pasted = BridgeFileOpEvent {
            kind: BridgeFileOpEventKind::Completed,
            operation: BridgeFileOpKind::Move,
            current_item: String::new(),
            completed: 2,
            total: 2,
            percent: 100,
            skipped: 0,
            failures: Vec::new(),
            affected_paths: Vec::new(),
            created_paths: Vec::new(),
            clears_cut_clipboard: true,
            cut_clipboard_sequence: 7,
            undo_token: 0,
            destination_directory: String::new(),
            preserve_prior_failures: false,
        };
        assert_eq!(finished_cut_sequence(&pasted), Some(7));
        let mut copied = pasted.clone();
        copied.clears_cut_clipboard = false;
        let mut cancelled = pasted.clone();
        cancelled.kind = BridgeFileOpEventKind::Cancelled;
        let mut skipped = pasted.clone();
        skipped.skipped = 1;
        let mut failed = pasted;
        failed.failures.push(BridgeFileOpFailure::default());
        for event in [copied, cancelled, skipped, failed] {
            assert_eq!(finished_cut_sequence(&event), None);
        }
    }

    /// Runs `check` on the shell of a hidden window, which has the real text boxes and timers.
    fn with_window(check: impl FnOnce(&mut WindowShell)) {
        let _handles = crate::shell::engine_client::PROCESS_HANDLES.lock();
        let tmp = TempDir::new().expect("tempdir");
        let hwnd = WindowShell::create(tmp.path().to_str(), SW_HIDE.0).expect("window");
        // SAFETY: `hwnd` is a live shell window created on this thread.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowShell;
        // SAFETY: The window owns the shell until it is destroyed below.
        check(unsafe { &mut *ptr });
        // SAFETY: Destroying the window created above on its own thread.
        unsafe { DestroyWindow(hwnd) }.expect("destroy");
    }

    /// Runs the shortcut code as if `keys` were held while `vk` is pressed.
    fn press(shell: &mut WindowShell, keys: &[VIRTUAL_KEY], vk: u16, in_edit: bool) -> bool {
        let mut state = [0u8; 256];
        for key in keys {
            state[usize::from(key.0)] = 0x80;
        }
        // SAFETY: `state` is a full keyboard state; it applies to this test thread only.
        unsafe { SetKeyboardState(&state) }.expect("keyboard state");
        let handled = shell.handle_global_shortcut(vk, in_edit);
        // SAFETY: As above, releasing every key again.
        unsafe { SetKeyboardState(&[0u8; 256]) }.expect("keyboard state");
        handled
    }

    fn shell_with_default_shortcuts() -> WindowShell {
        let mut shell = new_headless_shell_for_uia_test();
        let mut registry = CommandRegistry::new();
        assert!(register_baseline_commands(&mut registry, &|_| {
            noop_handler()
        }));
        shell.shortcuts.reset_defaults(&registry);
        shell
    }

    #[test]
    fn a_shortcut_the_user_removed_does_nothing() {
        let mut shell = shell_with_default_shortcuts();
        assert!(press(&mut shell, &[VK_CONTROL], b'T'.into(), false));
        assert_eq!(shell.workspace.tab_count(), 2);
        assert!(shell.shortcuts.remove("navigation.new-tab"));
        assert!(!press(&mut shell, &[VK_CONTROL], b'T'.into(), false));
        assert_eq!(shell.workspace.tab_count(), 2);

        // The key of a removed command must not reach some other command either.
        assert!(shell.shortcuts.remove("view.mode.details"));
        let ctrl_shift = [VK_CONTROL, VK_SHIFT];
        assert!(!press(&mut shell, &ctrl_shift, b'2'.into(), false));
        assert!(!shell.workspace.is_dual_pane());
    }

    #[test]
    fn keys_that_type_or_belong_to_windows_are_left_alone() {
        let mut shell = shell_with_default_shortcuts();
        let alt_gr = [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU];
        for vk in *b"EQV2LN" {
            assert!(!press(&mut shell, &alt_gr, vk.into(), false), "AltGr+{vk}");
            assert!(!press(&mut shell, &alt_gr, vk.into(), true), "AltGr+{vk}");
        }
        assert!(!press(&mut shell, &[VK_MENU], VK_SPACE.0, false));
        assert!(!press(&mut shell, &[VK_MENU], VK_F4.0, false));
        assert_eq!(shell.workspace.tab_count(), 1);
    }

    #[test]
    fn alt_gr_with_a_does_not_select_the_text_it_is_typed_into() {
        const EM_GETSEL: u32 = 0x00B0;
        with_window(|shell| {
            let edit = shell.chrome.address_edit_hwnd();
            for (keys, selects_all) in [
                (&[VK_CONTROL, VK_MENU, VK_RMENU][..], false),
                (&[VK_CONTROL][..], true),
            ] {
                let mut state = [0u8; 256];
                for key in keys {
                    state[usize::from(key.0)] = 0x80;
                }
                // SAFETY: Messages to a live text box of this thread, whose key state is
                // changed for this test thread only.
                let selection = unsafe {
                    SetWindowTextW(edit, windows::core::w!("abc")).expect("text");
                    SetKeyboardState(&state).expect("keyboard state");
                    SendMessageW(edit, WM_KEYDOWN, Some(WPARAM(b'A'.into())), None);
                    SetKeyboardState(&[0u8; 256]).expect("keyboard state");
                    SendMessageW(edit, EM_GETSEL, None, None).0
                };
                assert_eq!(selection == 3 << 16, selects_all, "{keys:?}");
            }
        });
    }

    /// Closing the window from a menu, a queued action or a modal loop returns into code of
    /// that window, which must still find its data (S2).
    #[test]
    fn a_window_destroyed_inside_its_own_code_outlives_that_code() {
        let _handles = crate::shell::engine_client::PROCESS_HANDLES.lock();
        let tmp = TempDir::new().expect("tempdir");
        let hwnd = WindowShell::create(tmp.path().to_str(), SW_HIDE.0).expect("window");
        // SAFETY: `hwnd` is a live shell window created on this thread.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowShell;
        let outer = ShellFrame::enter(ptr);
        // SAFETY: `outer` keeps the shell allocated until it is dropped below.
        let shell = unsafe { &mut *ptr };
        let alive = Arc::downgrade(&shell.uia_owner_state);
        let queue = Arc::clone(&shell.actions);
        queue.lock().unwrap().extend([
            ShellAction::CloseWindow,
            ShellAction::NavigatePath("This PC".to_owned()),
        ]);
        shell.drain_actions();

        // SAFETY: Querying a window handle that is no longer valid.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        assert!(alive.upgrade().is_some(), "freed while still in use");
        assert!(shell.hwnd.0.is_null());
        assert_ne!(
            location_of(shell.workspace.active_context()).path(),
            "This PC",
            "an action ran after its window was gone"
        );
        shell.request_repaint();
        drop(outer);
        assert!(alive.upgrade().is_none(), "the shell must be freed at last");
        assert!(SHELL_FRAMES.with(|frames| frames.borrow().is_empty()));
    }

    #[test]
    fn address_bar_explains_a_path_it_cannot_open_and_expands_variables() {
        let mut shell = new_headless_shell_for_uia_test();
        shell.navigate_to_input("not a path", true);
        assert_eq!(
            shell.transient_status,
            "Paths must begin with a drive or UNC root."
        );
        shell.navigate_to_input(r"%SystemRoot%\ff-no-such-folder", true);
        let root = std::env::var("SystemRoot").expect("SystemRoot");
        assert_eq!(
            shell.transient_status,
            format!(r"Path not found: {root}\ff-no-such-folder")
        );
    }

    #[test]
    fn a_network_path_is_looked_up_without_holding_up_the_window() {
        let answer = |shell: &mut WindowShell| {
            for _ in 0..500 {
                let action = shell.actions.lock().unwrap().pop_front();
                if let Some(action) = action {
                    let is_answer = matches!(action, ShellAction::PathLookedUp(..));
                    shell.execute_action(action);
                    if is_answer {
                        return;
                    }
                    continue;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("no answer");
        };
        let mut shell = new_headless_shell_for_uia_test();
        let shown = location_of(shell.workspace.active_context());
        assert!(shell.is_network_path(r"\\server\share"));
        assert!(!shell.is_network_path(r"C:\Work"));

        shell.start_path_lookup(r"\\server\share".to_owned(), false, |_| FoundPath::Nothing);
        assert!(shell.transient_status.starts_with("Looking for"));
        answer(&mut shell);
        assert_eq!(shell.transient_status, r"Path not found: \\server\share");
        assert_eq!(location_of(shell.workspace.active_context()), shown);

        shell.start_path_lookup(r"\\server\share".to_owned(), false, |_| FoundPath::Folder);
        answer(&mut shell);
        assert_eq!(shell.transient_status, "");
        let opened = location_of(shell.workspace.active_context());
        assert_eq!(opened.path(), r"\\server\share");

        // A retry from the same location must ignore the first request's late failure.
        shell.start_path_lookup(r"\\server\retry".to_owned(), false, |_| FoundPath::Nothing);
        let stale = shell.path_lookup.clone().unwrap();
        shell.start_path_lookup(r"\\server\retry".to_owned(), false, |_| FoundPath::Folder);
        shell.finish_path_lookup(&stale, FoundPath::Nothing);
        assert!(shell.path_lookup.is_some());
        answer(&mut shell);
        answer(&mut shell);
        assert_eq!(
            location_of(shell.workspace.active_context()).path(),
            r"\\server\retry"
        );

        // Whoever has gone elsewhere stays there.
        shell.start_path_lookup(r"\\server\late".to_owned(), false, |_| FoundPath::Folder);
        shell.navigate_to_input("This PC", true);
        assert_eq!(shell.transient_status, "");
        let elsewhere = location_of(shell.workspace.active_context());
        answer(&mut shell);
        assert_eq!(location_of(shell.workspace.active_context()), elsewhere);

        // Nor does it open in another tab that shows the same place, or over a search.
        shell.start_path_lookup(r"\\server\tab".to_owned(), false, |_| FoundPath::Folder);
        shell.execute_action(ShellAction::NewTab(None));
        shell.workspace.navigate(elsewhere.clone());
        answer(&mut shell);
        assert_eq!(location_of(shell.workspace.active_context()), elsewhere);

        // Closing another tab is no reason to forget the path.
        shell.start_path_lookup(r"\\server\share".to_owned(), false, |_| FoundPath::Folder);
        shell.execute_action(ShellAction::CloseTab(0));
        answer(&mut shell);
        let opened = location_of(shell.workspace.active_context());
        assert_eq!(opened.path(), r"\\server\share");
        shell.workspace.navigate(elsewhere.clone());

        shell.start_path_lookup(r"\\server\search".to_owned(), false, |_| FoundPath::Folder);
        shell.on_search_query_changed("report");
        answer(&mut shell);
        assert_eq!(location_of(shell.workspace.active_context()), elsewhere);
        assert_eq!(shell.panes[0].search_state.query, "report");

        // A search that is only repeated, as after a change on the disk, is not in its way.
        shell.start_path_lookup(r"\\server\share".to_owned(), false, |_| FoundPath::Folder);
        shell.execute_pane_search(0, "report");
        answer(&mut shell);
        let opened = location_of(shell.workspace.active_context());
        assert_eq!(opened.path(), r"\\server\share");

        // A picked file opens even if another one was picked, or another place shown, meanwhile.
        let mut lookup = PathLookup {
            path: String::new(),
            pane_idx: 0,
            from: opened.clone(),
            is_picked: true,
        };
        assert!(lookup.outlives_navigation(FoundPath::File));
        assert!(!lookup.outlives_navigation(FoundPath::Folder));
        assert!(!lookup.outlives_navigation(FoundPath::Nothing));
        lookup.is_picked = false;
        assert!(!lookup.outlives_navigation(FoundPath::File));

        // An item picked on Home and the like; this path only looks like one of a server.
        let windows = std::env::var("SystemRoot").expect("SystemRoot");
        let picked = format!(r"\\?\{windows}");
        shell.execute_action(ShellAction::OpenPath(picked.clone(), false));
        assert_eq!(location_of(shell.workspace.active_context()), opened);
        answer(&mut shell);
        assert_ne!(location_of(shell.workspace.active_context()), opened);
    }

    #[test]
    fn uia_t1_t2_shell_lazy_demand_search_focus_selection_overlay_and_pane_switch() {
        use windows::Win32::UI::Accessibility::{
            IInvokeProvider, IRawElementProviderFragmentRoot, IScrollItemProvider,
            ISelectionItemProvider, UIA_NamePropertyId,
        };
        use windows_core::Interface;

        let mut shell = new_headless_shell_for_uia_test();
        let make_item = |name: &str, path: &str, frn: u64| ExplorerFileItem {
            name: name.to_owned(),
            full_path: path.to_owned(),
            volume_row_id: 1,
            frn,
            ..Default::default()
        };

        // Populate search results in pane 0 while NO UIA client is attached.
        shell.panes[0].search_state.active = true;
        shell.panes[0]
            .file_list
            .set_search_mode(true, "match", false);
        shell.panes[0].file_list.set_items(
            vec![
                make_item("match_0.rs", r"C:\Work\match_0.rs", 10),
                make_item("match_1.rs", r"C:\Work\match_1.rs", 11),
                make_item("match_2.rs", r"C:\Work\match_2.rs", 12),
            ],
            false,
        );
        shell.mark_or_refresh_uia_structure(false);
        for idx in [0usize, 1, 2, 1, 2] {
            shell.panes[0].file_list.select_index(idx, false);
            shell.sync_uia_selection_and_focus();
        }
        // Zero tree rebuilds or descriptor builds while no client is attached!
        let idle_m = shell.uia_snapshot.metrics();
        assert_eq!(idle_m.tree_rebuilds, 0);
        assert_eq!(idle_m.descriptor_builds, 0);
        assert!(shell.uia_tree_dirty);

        // Non-UIA WM_GETOBJECT (OBJID_CLIENT = -4) must NOT trigger UIA materialization.
        assert!(!is_wm_getobject_uia_root(
            windows::Win32::UI::WindowsAndMessaging::WM_GETOBJECT,
            LPARAM(-4)
        ));
        assert_eq!(shell.uia_snapshot.metrics().tree_rebuilds, 0);

        // First attachment after keyboard focus already moved to match_2.rs:
        shell.uia_client_requested = true;
        shell.refresh_uia_tree();
        assert_eq!(shell.uia_snapshot.metrics().tree_rebuilds, 1);

        let root_com: IRawElementProviderFragmentRoot = UiaRootProvider::new(
            Arc::clone(&shell.uia_snapshot) as Arc<dyn UiaProviderModel>,
            Arc::clone(&shell.uia_channel),
            Arc::clone(&shell.uia_advised),
        )
        .into();

        // SAFETY: Querying live in-process COM provider returned by GetFocus.
        unsafe {
            let focused = root_com
                .GetFocus()
                .expect("focused search result must resolve on first attachment");
            let simple: IRawElementProviderSimple = focused.cast().expect("simple");
            assert_eq!(
                simple
                    .GetPropertyValue(UIA_NamePropertyId)
                    .expect("name")
                    .to_string(),
                "match_2.rs"
            );
            // Advertised actions must be supported on the focused search result.
            let sel: ISelectionItemProvider = focused.cast().expect("ISelectionItemProvider");
            assert!(sel.IsSelected().expect("is selected").as_bool());
            let _inv: IInvokeProvider = focused.cast().expect("IInvokeProvider");
            let _scr: IScrollItemProvider = focused.cast().expect("IScrollItemProvider");

            // Repeated selection changes with client attached must NOT rebuild descriptors!
            let rebuilds_before = shell.uia_snapshot.metrics().tree_rebuilds;
            let descs_before = shell.uia_snapshot.metrics().descriptor_builds;
            shell.panes[0].file_list.select_index(0, false);
            shell.sync_uia_selection_and_focus();
            shell.panes[0].file_list.select_index(1, false);
            shell.sync_uia_selection_and_focus();
            assert_eq!(shell.uia_snapshot.metrics().tree_rebuilds, rebuilds_before);
            assert_eq!(shell.uia_snapshot.metrics().descriptor_builds, descs_before);
            let focused_after = root_com.GetFocus().expect("GetFocus match_1.rs");
            let simple_after: IRawElementProviderSimple = focused_after.cast().expect("simple");
            assert_eq!(
                simple_after
                    .GetPropertyValue(UIA_NamePropertyId)
                    .expect("name")
                    .to_string(),
                "match_1.rs"
            );

            // Switch to dual pane and focus pane 1 -> focus resolves to pane 1's item.
            shell.workspace.enable_dual_pane();
            shell.workspace.activate_pane(1);
            shell.focus_region = FocusRegion::SplitRightView;
            shell.panes[1].file_list.set_items(
                vec![make_item("right_a.txt", r"C:\Work\right_a.txt", 200)],
                false,
            );
            shell.panes[1].file_list.select_index(0, false);
            shell.mark_or_refresh_uia_structure(false);
            let focused_p1 = root_com.GetFocus().expect("GetFocus right_a.txt");
            let simple_p1: IRawElementProviderSimple = focused_p1.cast().expect("simple");
            assert_eq!(
                simple_p1
                    .GetPropertyValue(UIA_NamePropertyId)
                    .expect("name")
                    .to_string(),
                "right_a.txt"
            );

            // Deleting focused item clears focus cleanly.
            shell.panes[1].file_list.set_items(Vec::new(), false);
            shell.mark_or_refresh_uia_structure(false);
            assert!(shell.uia_snapshot.focus_key().is_none());
            assert!(root_com.GetFocus().is_err());
        }
    }

    #[test]
    fn e2_default_search_scope_override_preview_gating_and_terminal_dispatch() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. All 5 saved default_search_scope values + explicit per-pane override without clobbering.
        assert_eq!(
            resolve_search_scope("Current Folder", None, true, r"C:\Work\Sub"),
            ResolvedSearchScope {
                scope_code: 0,
                scope_path: r"C:\Work\Sub".to_owned(),
                everywhere: false,
                instant_current_folder_filter: true,
            }
        );
        assert_eq!(
            resolve_search_scope("Current Folder + Subfolders", None, true, r"C:\Work\Sub"),
            ResolvedSearchScope {
                scope_code: 1,
                scope_path: r"C:\Work\Sub".to_owned(),
                everywhere: false,
                instant_current_folder_filter: true,
            }
        );
        assert_eq!(
            resolve_search_scope("Current Drive", None, true, r"D:\Projects\App"),
            ResolvedSearchScope {
                scope_code: 2,
                scope_path: r"D:\".to_owned(),
                everywhere: false,
                instant_current_folder_filter: false,
            }
        );
        assert_eq!(
            resolve_search_scope("All Indexed Locations", None, true, r"C:\Work\Sub"),
            ResolvedSearchScope {
                scope_code: 3,
                scope_path: String::new(),
                everywhere: true,
                instant_current_folder_filter: false,
            }
        );
        assert_eq!(
            resolve_search_scope("Everywhere", None, true, r"C:\Work\Sub"),
            ResolvedSearchScope {
                scope_code: 3,
                scope_path: String::new(),
                everywhere: true,
                instant_current_folder_filter: false,
            }
        );
        // Explicit pane override (`Some(false)`) is NEVER clobbered by saved "Everywhere"!
        assert_eq!(
            resolve_search_scope("Everywhere", Some(false), true, r"C:\Work\Sub"),
            ResolvedSearchScope {
                scope_code: 1,
                scope_path: r"C:\Work\Sub".to_owned(),
                everywhere: false,
                instant_current_folder_filter: true,
            }
        );
        // Explicit pane override (`Some(true)`) is NEVER clobbered by saved "Current Folder"!
        assert_eq!(
            resolve_search_scope("Current Folder", Some(true), true, r"C:\Work\Sub"),
            ResolvedSearchScope {
                scope_code: 3,
                scope_path: String::new(),
                everywhere: true,
                instant_current_folder_filter: false,
            }
        );

        // 2. Fake PreviewHost verifies automatic preview starts ZERO requests when preview_enabled=false,
        // and dispatches normally when preview_enabled=true.
        struct FakePreviewHost {
            requests: Arc<AtomicUsize>,
            clears: Arc<AtomicUsize>,
        }
        impl PreviewHost for FakePreviewHost {
            fn request(&self, _desc: BridgePreviewDescriptor) -> u64 {
                self.requests.fetch_add(1, Ordering::SeqCst) as u64 + 1
            }
            fn clear(&self) {
                self.clears.fetch_add(1, Ordering::SeqCst);
            }
            fn cancel_and_wait_for_paths(&self, _paths: &[String], _timeout_ms: u32) {}
        }

        let mut shell = new_headless_shell_for_uia_test();
        let req_count = Arc::new(AtomicUsize::new(0));
        let clear_count = Arc::new(AtomicUsize::new(0));
        shell.preview_host = Arc::new(FakePreviewHost {
            requests: Arc::clone(&req_count),
            clears: Arc::clone(&clear_count),
        });
        shell.inspector_mode = InspectorPaneMode::Preview;
        shell.settings.preview_enabled = false;
        shell.panes[0].file_list.set_items(
            vec![ExplorerFileItem {
                name: "readme.txt".to_owned(),
                full_path: r"C:\Work\readme.txt".to_owned(),
                size_bytes: 128,
                ..Default::default()
            }],
            false,
        );
        shell.panes[0].file_list.select_index(0, false);
        shell.update_inspector_selection();
        assert_eq!(
            req_count.load(Ordering::SeqCst),
            0,
            "disabled preview must start ZERO automatic preview requests"
        );

        // Enabling preview starts automatic preview for the selected file; disabling clears it.
        shell.settings.preview_enabled = true;
        shell.update_inspector_selection();
        assert_eq!(req_count.load(Ordering::SeqCst), 1);

        shell.settings.preview_enabled = false;
        shell.update_inspector_selection();
        assert_eq!(req_count.load(Ordering::SeqCst), 1);
        assert_eq!(clear_count.load(Ordering::SeqCst), 1);
        assert_eq!(shell.active_preview_req_id, 0);

        // 3. Preferred terminal preference flows into terminal dispatch with fake launcher (no external spawn).
        for (choice, expected_candidates) in [
            (
                "Auto",
                vec!["wt.exe", "pwsh.exe", "powershell.exe", "cmd.exe"],
            ),
            ("Windows Terminal", vec!["wt.exe", "cmd.exe"]),
            ("PowerShell", vec!["pwsh.exe", "powershell.exe", "cmd.exe"]),
            ("Command Prompt", vec!["cmd.exe"]),
        ] {
            shell.settings.preferred_terminal = choice.to_owned();
            let mut captured = None;
            assert!(shell.dispatch_open_terminal_with(|dir, pref| {
                captured = Some((dir.to_owned(), pref.to_owned()));
                true
            }));
            let (dir, pref) = captured.expect("launcher invoked");
            assert_eq!(dir, r"C:\Work");
            assert_eq!(pref, choice);
            assert_eq!(terminal_launch_candidates(&pref), expected_candidates);
        }
    }

    #[test]
    fn s6_window_shell_syncs_committed_storage_categories_and_ignores_cancelled_drafts() {
        use std::time::Duration;

        use ff_ui_core::storage::{
            K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR,
            StorageNode, StorageTree,
        };

        let category_of =
            |tree: &StorageTree, idx: usize| -> u8 { tree.file_category(&tree.nodes[idx]) };
        let mut shell = new_headless_shell_for_uia_test();
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\ShellCats".to_owned();
        let (r0, rl0) = tree.append_name("ShellCats");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 1,
            name_offset: r0,
            name_len: rl0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        let ext_pdf = tree.intern_extension(".pdf");
        let (f0, fl0) = tree.append_name("paper.pdf");
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: f0,
            name_len: fl0,
            ext_id: ext_pdf,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 5_000_000,
            allocated_bytes: 5_000_000,
            estimated_allocated_bytes: 5_000_000,
            ..Default::default()
        });
        tree.finalize_rollups_at(false, 134_100_000_000_000_000);
        let arc_tree = Arc::new(tree);

        shell.displayed_storage_scope = r"c:\shellcats".to_owned();
        shell
            .storage_tree_cache
            .insert(r"c:\shellcats".to_owned(), Arc::clone(&arc_tree));
        shell.storage_analysis.set_tree(Some(Arc::clone(&arc_tree)));
        shell.disk_map.set_tree(Some(arc_tree));
        assert!(
            shell
                .storage_analysis
                .wait_for_ranking_ready(Duration::from_secs(5))
        );
        let rev_initial = shell.committed_category_ruleset.revision();

        // Unrelated setting change does NOT invalidate category ruleset or ranking cache.
        shell.settings.preview_enabled = !shell.settings.preview_enabled;
        shell.sync_committed_storage_categories();
        assert_eq!(shell.committed_category_ruleset.revision(), rev_initial);

        // Cancelled settings draft (mutated clone never committed to shell.settings) has zero effect.
        let mut cancelled_draft = shell.settings.clone();
        cancelled_draft.storage_categories = vec![("Cancelled".to_owned(), ".pdf".to_owned())];
        drop(cancelled_draft);
        shell.sync_committed_storage_categories();
        assert_eq!(shell.committed_category_ruleset.revision(), rev_initial);

        // Committed custom category moves .pdf to "Papers" across cache, Disk Map, and Storage Analysis!
        shell.settings.storage_categories = vec![("Papers".to_owned(), ".pdf".to_owned())];
        shell.sync_committed_storage_categories();
        assert_ne!(shell.committed_category_ruleset.revision(), rev_initial);
        let papers_idx = shell
            .committed_category_ruleset
            .find_category_index("Papers")
            .expect("Papers category");
        assert!(
            shell
                .disk_map
                .wait_for_classification(Duration::from_secs(5))
        );
        shell.follow_storage_classification();
        assert_eq!(
            category_of(&shell.storage_tree_cache.get(r"c:\shellcats").unwrap(), 1),
            papers_idx
        );
        assert_eq!(category_of(shell.disk_map.tree().unwrap(), 1), papers_idx);
        shell
            .storage_analysis
            .set_active_category_filter(papers_idx as i8);
        assert!(
            shell
                .storage_analysis
                .wait_for_ranking_ready(Duration::from_secs(5))
        );
        assert_eq!(shell.storage_analysis.leaderboard_row_count(), 1);
        assert_eq!(
            shell
                .storage_analysis
                .leaderboard_row_summary(0)
                .unwrap()
                .name,
            "paper.pdf"
        );

        // In-flight scan started under older ruleset rev (0) delivers a tree AFTER "Papers" committed:
        // both `drain_storage_scan_delivery` and `DiskMapView::set_tree` must reclassify it to the
        // current committed ruleset revision without reverting cache or Disk Map back to rev 0.
        let mut stale_rev_tree = StorageTree::new();
        stale_rev_tree.root_path = r"C:\ShellCats".to_owned();
        let (sr0, srl0) = stale_rev_tree.append_name("ShellCats");
        stale_rev_tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 1,
            name_offset: sr0,
            name_len: srl0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        let s_ext = stale_rev_tree.intern_extension(".pdf");
        let (sf0, sfl0) = stale_rev_tree.append_name("inflight_paper.pdf");
        stale_rev_tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: sf0,
            name_len: sfl0,
            ext_id: s_ext,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 7_000_000,
            allocated_bytes: 7_000_000,
            estimated_allocated_bytes: 7_000_000,
            ..Default::default()
        });
        stale_rev_tree.finalize_rollups_at(false, 134_100_000_000_000_000);
        assert_eq!(stale_rev_tree.category_ruleset_revision, 0);

        // 1. Direct DiskMapView::set_tree defense-in-depth check
        shell
            .disk_map
            .set_tree(Some(Arc::new(stale_rev_tree.clone())));
        assert!(
            shell
                .disk_map
                .wait_for_classification(Duration::from_secs(5))
        );
        assert_eq!(
            shell.disk_map.tree().unwrap().category_ruleset_revision,
            shell.committed_category_ruleset.revision()
        );
        assert_eq!(category_of(shell.disk_map.tree().unwrap(), 1), papers_idx);

        // 2. Full WindowShell::drain_storage_scan_delivery check
        shell.open_storage_analysis(r"C:\ShellCats");
        shell.active_storage_scan_id = 42;
        shell.displayed_storage_scope = r"c:\shellcats".to_owned();
        shell.storage_scan_delivery.begin_scan(42);
        let _ = shell.storage_scan_delivery.publish(
            42,
            r"c:\shellcats",
            crate::features::parallel_storage_scanner::ScanEvent::Finished {
                state: ScanTerminalState::Completed,
                files: 1,
                folders: 0,
                bytes: 7_000_000,
                tree: Some(Arc::new(stale_rev_tree)),
            },
            || true,
        );
        assert!(shell.drain_storage_scan_delivery());
        assert!(
            shell
                .disk_map
                .wait_for_classification(Duration::from_secs(5))
        );
        shell.follow_storage_classification();
        let cached_after = shell.storage_tree_cache.get(r"c:\shellcats").unwrap();
        assert_eq!(
            cached_after.category_ruleset_revision,
            shell.committed_category_ruleset.revision()
        );
        assert_eq!(category_of(&cached_after, 1), papers_idx);
        assert_eq!(category_of(shell.disk_map.tree().unwrap(), 1), papers_idx);
        assert!(
            shell
                .storage_analysis
                .wait_for_ranking_ready(Duration::from_secs(5))
        );
        assert_eq!(
            shell
                .storage_analysis
                .leaderboard_row_summary(0)
                .unwrap()
                .name,
            "inflight_paper.pdf"
        );
    }

    fn local_ctx(scope_code: u8, engine_request_id: u64) -> ActiveSearchContext {
        ActiveSearchContext {
            pane_epoch: 0,
            engine_request_id,
            local_gen: 0,
            effective_query: "hit".to_owned(),
            scope_code,
            scope_path: r"C:\Root".to_owned(),
            everywhere: false,
            show_hidden: false,
            sort_field: ExplorerSortField::Name,
            sort_ascending: true,
            sort_supported_by_engine: true,
            used_hidden_filter_clause: true,
            scope_coverage: ScopeCoverage::Uncertain,
            rows: SearchRows::Replace,
        }
    }

    /// Headless shell with a real coordinator over a virtual folder whose only match lies
    /// in a child folder. Wake messages go nowhere, as when `PostMessageW` fails.
    fn shell_with_local_search(posted: bool) -> WindowShell {
        use crate::shell::search_worker::LocalSearchConfig;
        use ff_protocol::snapshot_format::SnapshotDirectoryEntry;

        let mut shell = new_headless_shell_for_uia_test();
        let make = |name: &str, dir: bool| SnapshotDirectoryEntry {
            name: name.encode_utf16().collect(),
            is_directory: dir,
            attributes: if dir { 0x10 } else { 0 },
            ..Default::default()
        };
        let root = vec![make("child", true)];
        let child = vec![make("hit.txt", false)];
        shell.local_search = Some(LocalSearchCoordinator::with_config(
            Arc::clone(&shell.local_search_delivery),
            Arc::new(move |_| posted),
            Arc::new(move |path, sink| {
                let entries = match path {
                    r"C:\Root" => &root,
                    r"C:\Root\child" => &child,
                    _ => return None,
                };
                let _ = sink(entries);
                Some(DirectoryEnumerationStatus::Success)
            }),
            2,
            LocalSearchConfig::default(),
        ));
        shell
    }

    fn begin_search(shell: &mut WindowShell, pane: usize, ctx: ActiveSearchContext) {
        let mut ctx = ctx;
        ctx.pane_epoch = shell.panes[pane].pane_epoch;
        shell.panes[pane].search_state.active = true;
        shell.panes[pane].search_state.searching = true;
        shell.panes[pane].search_state.query = "hit".to_owned();
        shell.panes[pane].file_list.set_loading(true);
        shell.panes[pane].active_search = Some(ctx);
    }

    fn wait_for_local_jobs(shell: &WindowShell, jobs: usize) {
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while shell
            .local_search
            .as_ref()
            .is_some_and(|c| c.work_stats().finished_jobs < jobs)
        {
            assert!(Instant::now() < deadline, "local search did not finish");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn poll_worker_delivery(shell: &mut WindowShell) {
        shell.handle_message(
            HWND::default(),
            WM_TIMER,
            WPARAM(K_TIMER_WORKER_DELIVERY_POLL),
            LPARAM(0),
        );
    }

    #[test]
    fn enter_in_an_empty_search_box_opens_nothing() {
        let mut shell = shell_with_local_search(false);
        let folder = ExplorerFileItem {
            name: "Folder".to_owned(),
            full_path: r"C:\Root\Folder".to_owned(),
            is_directory: true,
            ..Default::default()
        };
        shell.panes[0].file_list.set_items(vec![folder], false);
        let before = location_of(shell.workspace.active_context())
            .path()
            .to_owned();

        shell.on_search_submit();
        assert_eq!(location_of(shell.workspace.active_context()).path(), before);

        shell.panes[0].search_state.active = true;
        shell.on_search_submit();
        assert_eq!(
            location_of(shell.workspace.active_context()).path(),
            r"C:\Root\Folder"
        );
    }

    #[test]
    fn details_pane_sums_up_only_real_folders() {
        let folder = ExplorerViewKind::Folder;
        assert_eq!(
            folder_summary_of(folder, r"C:\Data\Docs", false),
            ("Docs".to_owned(), r"C:\Data\Docs".to_owned())
        );
        for (view, path, searching, title) in [
            (folder, r"C:\Data\Docs", true, "Search results"),
            (ExplorerViewKind::DiskMap, "Disk Map|C:", false, "Disk Map"),
            (
                ExplorerViewKind::StorageAnalysis,
                "Storage Analysis|C:",
                false,
                "Storage Analysis",
            ),
            (ExplorerViewKind::Home, "Home", false, "Home"),
        ] {
            assert_eq!(
                folder_summary_of(view, path, searching),
                (title.to_owned(), String::new())
            );
        }
    }

    #[test]
    fn a_search_without_matches_explains_itself() {
        for broken in ["regex:([", "size:>", "ext:"] {
            let (headline, action) = search_empty_state(broken, false);
            let filter = broken.split(':').next().unwrap();
            assert!(headline.contains(&format!("{filter}:")), "{headline}");
            assert_eq!(action, "", "searching more places cannot help {broken}");
        }
        assert_eq!(
            search_empty_state("report", false),
            ("No matching items found.".to_owned(), "Search everywhere")
        );
        assert_eq!(search_empty_state("report", true).1, "");
    }

    #[test]
    fn q6_lost_final_wake_settles_each_pane_through_the_poll() {
        let mut shell = shell_with_local_search(false);
        for pane in 0..2 {
            begin_search(&mut shell, pane, local_ctx(1, 0));
            shell.submit_local_fallback_search(pane, local_ctx(1, 0).with_epoch(&shell, pane));
        }
        assert!(shell.has_outstanding_worker_delivery());
        wait_for_local_jobs(&shell, 2);

        poll_worker_delivery(&mut shell);
        for pane in 0..2 {
            assert!(!shell.panes[pane].search_state.searching, "pane {pane}");
            assert_eq!(shell.panes[pane].file_list.items().len(), 1);
        }
        assert!(!shell.has_outstanding_worker_delivery(), "poll can stop");

        // The payload was consumed once: a repeated poll or a late wake changes nothing.
        shell.panes[0].file_list.set_items(Vec::new(), false);
        poll_worker_delivery(&mut shell);
        shell.handle_message(
            HWND::default(),
            K_WM_APP_LOCAL_SEARCH_READY,
            WPARAM(0),
            LPARAM(0),
        );
        assert!(shell.panes[0].file_list.items().is_empty());
    }

    #[test]
    fn q7_scope_survives_every_route_into_local_fallback() {
        for (status, scope_code, expected) in [
            (IndexedSearchStatus::Unavailable, 0u8, 0usize),
            (IndexedSearchStatus::Unavailable, 1, 1),
            (IndexedSearchStatus::InvalidRequest, 0, 0),
            (IndexedSearchStatus::InvalidRequest, 1, 1),
            // Not indexed: the engine answers with nothing.
            (IndexedSearchStatus::Completed, 0, 0),
            (IndexedSearchStatus::Completed, 1, 1),
        ] {
            let mut shell = shell_with_local_search(true);
            begin_search(&mut shell, 0, local_ctx(scope_code, 77));
            let resp = IndexedSearchResponse {
                request_id: 77,
                status,
                ..Default::default()
            };
            shell.handle_message(
                HWND::default(),
                K_WM_APP_ENGINE_SEARCH_READY,
                WPARAM(0),
                LPARAM(Box::into_raw(Box::new((0usize, resp))) as isize),
            );
            wait_for_local_jobs(&shell, 1);
            shell.handle_message(
                HWND::default(),
                K_WM_APP_LOCAL_SEARCH_READY,
                WPARAM(0),
                LPARAM(0),
            );
            assert!(!shell.panes[0].search_state.searching);
            assert_eq!(
                shell.panes[0].file_list.items().len(),
                expected,
                "{status:?} scope {scope_code}"
            );
        }
    }

    #[test]
    fn q8_changed_ordering_reselects_a_capped_fallback_page() {
        let mut shell = shell_with_local_search(false);
        begin_search(&mut shell, 0, local_ctx(1, 0));
        shell.submit_local_fallback_search(0, local_ctx(1, 0).with_epoch(&shell, 0));
        wait_for_local_jobs(&shell, 1);
        poll_worker_delivery(&mut shell);
        let before = shell.panes[0].active_search.as_ref().map(|c| c.local_gen);

        let mut next = shell.settings.clone();
        next.natural_sort = !next.natural_sort;
        shell.apply_reloaded_settings(next);
        let after = shell.panes[0].active_search.as_ref().map(|c| c.local_gen);
        assert_ne!(before, after, "the page was only re-sorted");
        shell.cancel_pane_search_work(0);
    }

    impl ActiveSearchContext {
        fn with_epoch(mut self, shell: &WindowShell, pane: usize) -> Self {
            self.pane_epoch = shell.panes[pane].pane_epoch;
            self
        }
    }

    fn folder_fixture(n: usize) -> SnapshotDirectory {
        SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            volume_row_id: 1,
            entries: (0..n)
                .map(|i| {
                    let k = i.wrapping_mul(2_654_435_761) % n;
                    SnapshotDirectoryEntry {
                        name: format!("Document_{k}_v{}.rs", k % 12)
                            .encode_utf16()
                            .collect(),
                        is_directory: k.is_multiple_of(20),
                        attributes: if k.is_multiple_of(7) {
                            FILE_ATTRIBUTE_HIDDEN.0
                        } else {
                            0
                        },
                        size_bytes: (k as u64 % 977) * 128,
                        volume_row_id: 1,
                        file_id_low: i as u64 + 1000,
                        ..Default::default()
                    }
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Headless shell whose folder worker reads `source`. Wakes are lost, so tests drive
    /// delivery through the recovery poll.
    fn shell_with_folder_worker(
        source: impl Fn(&str) -> Option<SnapshotDirectory> + Send + Sync + 'static,
    ) -> WindowShell {
        let mut shell = new_headless_shell_for_uia_test();
        shell.folder_worker = Some(AsyncFolderWorker::with_enumerator(
            Arc::new(source),
            Arc::new(|_| false),
        ));
        shell
    }

    fn use_custom_order(shell: &mut WindowShell, field: ExplorerSortField, ascending: bool) {
        shell.settings.folders_first = false;
        shell.settings.natural_sort = false;
        shell.panes[0].file_list.set_sort_options(false, false);
        shell.panes[0].file_list.set_sort(field, ascending);
    }

    /// Polls until nothing is outstanding and returns the row comparisons and hashed
    /// signature entries this (the UI) thread spent on it.
    fn settle_folder_work(shell: &mut WindowShell) -> (usize, usize) {
        use crate::shell::{file_list_view::ROW_COMPARISONS, folder_worker::SIGNATURE_ENTRIES};
        ROW_COMPARISONS.set(0);
        SIGNATURE_ENTRIES.set(0);
        crate::worker_lane::test_support::wait_for("folder work", || {
            poll_worker_delivery(shell);
            !shell.has_outstanding_worker_delivery()
        });
        (ROW_COMPARISONS.get(), SIGNATURE_ENTRIES.get())
    }

    fn row_ids(list: &FileListView) -> Vec<(u64, String)> {
        list.items()
            .iter()
            .map(|row| (row.frn, row.full_path.clone()))
            .collect()
    }

    #[test]
    fn r4_failed_load_leaves_loading_with_a_retry_that_works() {
        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let h = Arc::clone(&healthy);
        let mut shell = shell_with_folder_worker(move |_| {
            assert!(h.load(Ordering::SeqCst), "injected enumerator panic");
            Some(folder_fixture(40))
        });
        shell.load_directory_into_pane(0, r"C:\Work", false);
        assert!(shell.panes[0].file_list.is_loading());
        settle_folder_work(&mut shell);
        assert!(!shell.panes[0].file_list.is_loading());
        assert_eq!(
            shell.panes[0].file_list.empty_state(),
            ("Unable to read this folder.", "Retry")
        );

        healthy.store(true, Ordering::SeqCst);
        shell.load_directory_into_pane(0, r"C:\Work", true);
        settle_folder_work(&mut shell);
        assert_eq!(shell.panes[0].file_list.empty_state(), ("", ""));
        let shown = shell.panes[0].file_list.item_count();
        assert!(shown > 0);

        // A refresh that fails keeps the rows that are already there.
        healthy.store(false, Ordering::SeqCst);
        shell.load_directory_into_pane(0, r"C:\Work", true);
        settle_folder_work(&mut shell);
        assert!(!shell.panes[0].file_list.is_loading());
        assert_eq!(shell.panes[0].file_list.item_count(), shown);
        assert_eq!(
            shell.transient_status,
            "This folder could not be refreshed."
        );
    }

    #[test]
    fn r4_failed_filter_reports_and_leaves_the_indexed_search_in_charge() {
        use crate::worker_lane::test_support::lifetime_with_failures;
        let mut shell = new_headless_shell_for_uia_test();
        let failing = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        shell.folder_worker = Some(AsyncFolderWorker::with_lifetimes(
            Arc::new(|_| None),
            Arc::new(|_| false),
            crate::worker_lane::WorkerLifetimeConfig::default(),
            lifetime_with_failures(16, &failing),
        ));
        begin_filter(&mut shell, &Arc::new(folder_fixture(600)));
        settle_folder_work(&mut shell);
        assert!(shell.transient_status.contains("filter could not run"));
        assert!(shell.panes[0].search_state.searching);
    }

    fn begin_filter(shell: &mut WindowShell, dir: &Arc<SnapshotDirectory>) {
        let source = FolderListingSource::Local(Arc::clone(dir));
        shell.panes[0].current_loaded_path = r"C:\Work".to_owned();
        shell.panes[0].cached_listing = Some(source.clone());
        shell.panes[0].search_state.active = true;
        shell.panes[0].search_state.searching = true;
        shell.panes[0].search_state.query = "document".to_owned();
        let request = FolderFilterRequest {
            pane_idx: 0,
            pane_epoch: shell.panes[0].pane_epoch,
            path: r"C:\Work".to_owned(),
            source,
            source_refreshed: false,
            effective_query: "document".to_owned(),
            trimmed_query: "document".to_owned(),
            show_ext: true,
            show_hidden: shell.settings.show_hidden_files,
            order: shell.pane_sort_order(0),
        };
        shell.submit_folder_filter(request);
    }

    #[test]
    fn r7_loads_and_filters_match_the_synchronous_oracle_without_ui_sorting_or_hashing() {
        for (field, ascending) in [
            (ExplorerSortField::Name, true),
            (ExplorerSortField::Name, false),
            (ExplorerSortField::Size, true),
            (ExplorerSortField::Size, false),
            (ExplorerSortField::Type, false),
            (ExplorerSortField::DateModified, false),
        ] {
            for show_hidden in [false, true] {
                let dir = folder_fixture(5_000);
                let served = dir.clone();
                let mut shell = shell_with_folder_worker(move |_| Some(served.clone()));
                shell.settings.show_hidden_files = show_hidden;
                use_custom_order(&mut shell, field, ascending);

                let mut oracle = FileListView::new();
                oracle.set_sort_options(false, false);
                oracle.set_sort(field, ascending);
                apply_directory_snapshot_to_file_list(
                    &mut oracle,
                    r"C:\Work",
                    &dir,
                    true,
                    show_hidden,
                );
                let expected = row_ids(&oracle);

                shell.load_directory_into_pane(0, r"C:\Work", false);
                let ui_work = settle_folder_work(&mut shell);
                assert_eq!(ui_work, (0, 0), "{field:?} load");
                assert_eq!(row_ids(&shell.panes[0].file_list), expected, "{field:?}");
                assert_eq!(
                    shell.panes[0].last_dir_signature,
                    Some(compute_directory_render_signature(
                        r"C:\Work",
                        &dir,
                        true,
                        show_hidden
                    ))
                );

                begin_filter(&mut shell, &Arc::new(dir));
                shell.panes[0].file_list.set_items(Vec::new(), false);
                assert_eq!(settle_folder_work(&mut shell), (0, 0), "{field:?} filter");
                assert_eq!(row_ids(&shell.panes[0].file_list), expected, "{field:?}");
            }
        }
    }

    #[test]
    fn r7_refresh_keeps_selection_focus_and_scroll_under_a_custom_order() {
        let grown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let g = Arc::clone(&grown);
        let mut shell = shell_with_folder_worker(move |_| {
            let mut dir = folder_fixture(500);
            if g.load(Ordering::SeqCst) {
                dir.entries.insert(
                    0,
                    SnapshotDirectoryEntry {
                        name: "AAA_first.rs".encode_utf16().collect(),
                        volume_row_id: 1,
                        file_id_low: 9_999,
                        ..Default::default()
                    },
                );
            }
            Some(dir)
        });
        use_custom_order(&mut shell, ExplorerSortField::Name, true);
        shell.load_directory_into_pane(0, r"C:\Work", false);
        settle_folder_work(&mut shell);
        let list = &mut shell.panes[0].file_list;
        list.select_index(5, false);
        list.add_to_selection(9);
        list.set_scroll_y_for_test(48.0);
        let selected: Vec<u64> = list.selected_items().iter().map(|i| i.frn).collect();
        let before: Vec<usize> = list.selected_indices().iter().copied().collect();

        grown.store(true, Ordering::SeqCst);
        shell.load_directory_into_pane(0, r"C:\Work", true);
        assert_eq!(settle_folder_work(&mut shell), (0, 0));
        let list = &shell.panes[0].file_list;
        assert_eq!(list.items()[0].frn, 9_999);
        let after: Vec<u64> = list.selected_items().iter().map(|i| i.frn).collect();
        assert_eq!(after, selected);
        let shifted: Vec<usize> = list.selected_indices().iter().copied().collect();
        assert_eq!(shifted, before.iter().map(|i| i + 1).collect::<Vec<_>>());
        assert_eq!(list.scroll_y(), 48.0);
    }

    #[test]
    fn r7_settings_changed_during_preparation_reuse_the_listing_that_was_read() {
        let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let r = Arc::clone(&reads);
        let mut shell = shell_with_folder_worker(move |_| {
            r.fetch_add(1, Ordering::SeqCst);
            Some(folder_fixture(500))
        });
        shell.load_directory_into_pane(0, r"C:\Work", false);
        // The user changes the sort and hidden files before the result is collected.
        use_custom_order(&mut shell, ExplorerSortField::Size, false);
        shell.settings.show_hidden_files = !shell.settings.show_hidden_files;
        assert_eq!(settle_folder_work(&mut shell), (0, 0));

        let mut oracle = FileListView::new();
        oracle.set_sort_options(false, false);
        oracle.set_sort(ExplorerSortField::Size, false);
        apply_directory_snapshot_to_file_list(
            &mut oracle,
            r"C:\Work",
            &folder_fixture(500),
            true,
            shell.settings.show_hidden_files,
        );
        assert_eq!(row_ids(&shell.panes[0].file_list), row_ids(&oracle));
        assert_eq!(reads.load(Ordering::SeqCst), 1, "the folder was read again");

        // The same change while a filter is being prepared, plus a replaced listing.
        let old = Arc::new(folder_fixture(500));
        begin_filter(&mut shell, &old);
        use_custom_order(&mut shell, ExplorerSortField::Name, false);
        let mut newer = folder_fixture(500);
        newer.entries.truncate(300);
        shell.panes[0].cached_listing = Some(FolderListingSource::Local(Arc::new(newer.clone())));
        assert_eq!(settle_folder_work(&mut shell), (0, 0));
        let mut oracle = FileListView::new();
        oracle.set_sort_options(false, false);
        oracle.set_sort(ExplorerSortField::Name, false);
        apply_directory_snapshot_to_file_list(
            &mut oracle,
            r"C:\Work",
            &newer,
            true,
            shell.settings.show_hidden_files,
        );
        assert_eq!(row_ids(&shell.panes[0].file_list), row_ids(&oracle));
    }

    #[test]
    fn r6_shell_teardown_does_not_wait_for_blocked_loads_or_searches() {
        use crate::shell::search_worker::LocalSearchConfig;
        use crate::worker_lane::test_support::{Gate, OpenOnDrop, wait_for};
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(Arc::clone(&gate));
        for round in 0..2 {
            let g = Arc::clone(&gate);
            let mut shell = shell_with_folder_worker(move |_| {
                g.pass();
                None
            });
            let g = Arc::clone(&gate);
            shell.local_search = Some(LocalSearchCoordinator::with_config(
                Arc::clone(&shell.local_search_delivery),
                Arc::new(|_| false),
                Arc::new(move |_, _| {
                    g.pass();
                    None
                }),
                2,
                LocalSearchConfig::default(),
            ));
            shell.load_directory_into_pane(0, r"C:\Work", false);
            begin_search(&mut shell, 1, local_ctx(1, 0));
            shell.submit_local_fallback_search(1, local_ctx(1, 0).with_epoch(&shell, 1));
            wait_for("a blocked load and search", || {
                gate.entered() == (round + 1) * 2
            });
            let t = Instant::now();
            shell.on_destroy();
            assert!(
                t.elapsed() < std::time::Duration::from_secs(2),
                "teardown waited"
            );
        }
    }

    #[test]
    #[ignore = "benchmark"]
    fn bench_r7_folder_dispatch_with_custom_order() {
        let n = 50_000usize;
        let mut dir = folder_fixture(n);
        for entry in &mut dir.entries {
            entry.attributes = 0;
        }
        let dir = Arc::new(dir);
        for (label, field) in [
            ("name", ExplorerSortField::Name),
            ("size", ExplorerSortField::Size),
        ] {
            for kind in ["load", "filter"] {
                let mut shell = shell_with_folder_worker(|_| None);
                use_custom_order(&mut shell, field, true);
                shell.panes[0].current_loaded_path = r"C:\Work".to_owned();
                let (mut ui, mut total) = (Vec::new(), Vec::new());
                for trial in 0..24 {
                    let started = Instant::now();
                    if kind == "load" {
                        shell.submit_folder_load(0, r"C:\Work", false, Some(Arc::clone(&dir)));
                    } else {
                        begin_filter(&mut shell, &dir);
                    }
                    let mut t;
                    loop {
                        t = Instant::now();
                        shell.handle_message(
                            HWND::default(),
                            K_WM_APP_FOLDER_WORKER_READY,
                            WPARAM(0),
                            LPARAM(0),
                        );
                        if !shell.has_outstanding_worker_delivery() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                    if trial >= 4 {
                        ui.push(t.elapsed().as_secs_f64() * 1000.0);
                        total.push(started.elapsed().as_secs_f64() * 1000.0);
                    }
                    assert_eq!(shell.panes[0].file_list.item_count(), n);
                }
                ui.sort_by(f64::total_cmp);
                total.sort_by(f64::total_cmp);
                println!(
                    "BENCH_METRIC track=R name=ui_dispatch_{kind}_{label}_50k p50_ms={:.2} p95_ms={:.2} submit_to_shown_p50_ms={:.2} p95_ms={:.2}",
                    ui[ui.len() / 2],
                    ui[ui.len() * 95 / 100],
                    total[total.len() / 2],
                    total[total.len() * 95 / 100]
                );
            }
        }
    }
}
