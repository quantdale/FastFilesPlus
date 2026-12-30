//! Frozen bridge traits and data-transfer types connecting `ff_ui::shell` (M3-C)
//! and `ff_ui::features` (M3-D).

use std::sync::Arc;

/// Screen- or client-space integer coordinate point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BridgePoint {
    pub x: i32,
    pub y: i32,
}

/// DIP-space axis-aligned rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BridgeRectF {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

/// Sendable raw `HWND` value for cross-thread message posting (`PostMessageW`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BridgeHwnd(pub isize);

/// UI-side connection lifecycle state to `FastFilesEngine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeConnectionState {
    Starting,
    Connected,
    Unavailable,
}

/// Per-volume index health report returned by `FastFilesEngine`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeVolumeStatusRecord {
    pub drive_letter: u8,
    pub condition_flags: u8,
    pub entry_count: u64,
    pub last_usn: i64,
    pub is_paused: bool,
    pub is_scanning: bool,
    pub last_error: u32,
}

/// Previously indexed volume that is currently unavailable/disconnected.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeUnavailableVolume {
    pub volume_row_id: i64,
    pub volume_guid: String,
    pub mount_path: String,
    pub label: String,
    pub last_seen_unix_secs: u64,
}

/// Result of forgetting a previously unavailable volume from the durable store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BridgeForgetVolumeResult {
    pub volume_row_id: i64,
    pub succeeded: bool,
    pub error_code: u32,
}

/// Control-plane bridge implemented by `shell::EngineClient` and consumed by
/// `WindowShell` and `features::SettingsDialog`.
pub trait EngineControlBridge: Send + Sync {
    fn connection_state(&self) -> BridgeConnectionState;
    fn is_privileged_path_active(&self) -> bool;
    fn reload_indexing_config(&self);
    fn set_indexing_paused(&self, scope: u8, paused: bool);
    fn request_volume_status(
        &self,
        callback: Box<dyn FnOnce(Vec<BridgeVolumeStatusRecord>) + Send>,
    );
    fn request_unavailable_volumes(
        &self,
        callback: Box<dyn FnOnce(Vec<BridgeUnavailableVolume>) + Send>,
    );
    fn forget_unavailable_volume(
        &self,
        volume_row_id: i64,
        callback: Box<dyn FnOnce(BridgeForgetVolumeResult) + Send>,
    );
    fn request_directory(&self, path: &str);
    fn release_directory_watches(&self, paths: &[String], timeout_ms: u32) -> u32;
}

/// Shared normalized explorer item exchanged between shell views, storage views,
/// file operations, and preview providers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeFileItem {
    pub name: String,
    pub full_path: String,
    pub parent_path: String,
    pub extension: String,
    pub type_label: String,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub modified_time: u64,
    pub created_time: u64,
    pub attributes: u32,
    pub is_directory: bool,
    pub is_cloud_placeholder: bool,
    pub is_hidden: bool,
    pub persistent_indexed: bool,
    pub volume_row_id: i64,
    pub frn: u64,
    pub parent_frn: u64,
}

/// Mounted drive metadata shared between `WindowShell` and storage analysis views.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeDriveMetadata {
    pub root_path: String,
    pub volume_label: String,
    pub file_system: String,
    pub drive_type: u32,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
    pub is_ntfs: bool,
    pub is_removable: bool,
    pub is_network: bool,
    pub is_ready: bool,
}

/// Shared callback type for path open/reveal actions `(path, is_directory)`.
pub type BridgePathAction = Box<dyn Fn(&str, bool) + Send + Sync>;

/// Shared callback type for item context menu requests `(path, is_directory, screen_pt)`.
pub type BridgeContextMenuAction = Box<dyn Fn(&str, bool, BridgePoint) + Send + Sync>;

/// Shared callback type for selection change notifications.
pub type BridgeSelectionChangedAction = Box<dyn Fn(Option<&BridgeFileItem>) + Send + Sync>;

/// Shared callback type for opening a disk map filtered to an extension `(scope_path, ext_id)`.
pub type BridgeExtensionAction = Box<dyn Fn(&str, u16) + Send + Sync>;

/// Pre-mutation hook called before file operations mutate target paths.
pub type BridgePreMutationHook = Arc<dyn Fn(&[String]) + Send + Sync>;

/// Callbacks emitted by `DiskMapView` to `WindowShell`.
pub struct DiskMapCallbacks {
    pub on_pick_drive: Box<dyn Fn(BridgePoint) + Send + Sync>,
    pub on_request_scan: Box<dyn Fn(&str) + Send + Sync>,
    pub on_cancel_scan: Box<dyn Fn() + Send + Sync>,
    pub on_open_path: BridgePathAction,
    pub on_reveal_path: BridgePathAction,
    pub on_context_menu: BridgeContextMenuAction,
    pub on_selection_changed: BridgeSelectionChangedAction,
    pub on_metric_mode_changed: Box<dyn Fn(bool) + Send + Sync>,
    pub on_request_repaint: Box<dyn Fn() + Send + Sync>,
}

/// Host contract for `DiskMapView` used by `WindowShell`.
pub trait DiskMapHost {
    fn set_callbacks(&mut self, callbacks: DiskMapCallbacks);
    fn set_owner_hwnd(&mut self, hwnd: BridgeHwnd);
    fn set_scope_path(&mut self, scope_path: &str);
    fn scope_path(&self) -> &str;
    /// Whether the selected item is the folder whose contents fill the map, or one around it.
    fn selection_holds_view(&self) -> bool;
    fn refresh_drives(&mut self);
    fn set_scan_progress(&mut self, scanning: bool, files: u64, folders: u64, bytes: u64);
    fn is_scanning(&self) -> bool;
    fn set_use_allocated(&mut self, use_allocated: bool);
    fn use_allocated(&self) -> bool;
    fn set_color_by_extension(&mut self, color_by_extension: bool);
    fn set_colorblind_safe(&mut self, colorblind_safe: bool);
    fn set_show_legend(&mut self, show: bool);
    fn set_highlight_extension(&mut self, ext_id: u16);
    fn zoom_to_path(&mut self, full_path: &str) -> bool;
    fn zoom_in(&mut self) -> bool;
    fn zoom_out(&mut self) -> bool;
    fn reset_zoom(&mut self);
    fn selected_item(&self) -> Option<BridgeFileItem>;
    fn selected_path(&self) -> String;
    fn clear_device_resources(&mut self);
    fn set_bounds(&mut self, bounds: BridgeRectF);
    fn on_mouse_move(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_mouse_leave(&mut self) -> bool;
    fn on_lbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_lbutton_up(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_lbutton_dblclk(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_rbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_rbutton_up(&mut self, x_dip: f32, y_dip: f32, screen_pt: BridgePoint) -> bool;
    fn on_mouse_wheel(&mut self, x_dip: f32, y_dip: f32, wheel_delta: i32) -> bool;
    fn on_key_down(&mut self, vk: u16, ctrl: bool, shift: bool) -> bool;
    fn is_capturing_pointer(&self) -> bool;
}

/// Callbacks emitted by `StorageAnalysisView` to `WindowShell`.
pub struct StorageAnalysisCallbacks {
    pub on_pick_scope: Box<dyn Fn(BridgePoint) + Send + Sync>,
    pub on_request_scan: Box<dyn Fn(&str) + Send + Sync>,
    pub on_cancel_scan: Box<dyn Fn() + Send + Sync>,
    pub on_open_disk_map: Box<dyn Fn(&str) + Send + Sync>,
    pub on_open_disk_map_extension: BridgeExtensionAction,
    pub on_open_path: BridgePathAction,
    pub on_reveal_path: BridgePathAction,
    pub on_context_menu: BridgeContextMenuAction,
    pub on_selection_changed: BridgeSelectionChangedAction,
    pub on_metric_mode_changed: Box<dyn Fn(bool) + Send + Sync>,
    pub on_request_repaint: Box<dyn Fn() + Send + Sync>,
}

/// Host contract for `StorageAnalysisView` used by `WindowShell`.
pub trait StorageAnalysisHost {
    fn set_callbacks(&mut self, callbacks: StorageAnalysisCallbacks);
    fn set_owner_hwnd(&mut self, hwnd: BridgeHwnd);
    fn refresh_drives(&mut self);
    fn set_drives(&mut self, drives: Vec<BridgeDriveMetadata>);
    fn set_scope_path(&mut self, scope_path: &str);
    fn scope_path(&self) -> &str;
    fn set_scan_progress(&mut self, scanning: bool, files: u64, folders: u64, bytes: u64);
    fn is_scanning(&self) -> bool;
    fn set_use_allocated(&mut self, use_allocated: bool);
    fn use_allocated(&self) -> bool;
    fn selected_item(&self) -> Option<BridgeFileItem>;
    fn selected_path(&self) -> String;
    fn clear_device_resources(&mut self);
    fn set_bounds(&mut self, bounds: BridgeRectF);
    fn on_mouse_move(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_mouse_leave(&mut self) -> bool;
    fn on_lbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_lbutton_up(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_lbutton_dblclk(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_rbutton_down(&mut self, x_dip: f32, y_dip: f32) -> bool;
    fn on_rbutton_up(&mut self, x_dip: f32, y_dip: f32, screen_pt: BridgePoint) -> bool;
    fn on_mouse_wheel(&mut self, x_dip: f32, y_dip: f32, wheel_delta: i32) -> bool;
    fn on_key_down(&mut self, vk: u16, ctrl: bool, shift: bool) -> bool;
    fn is_capturing_pointer(&self) -> bool;
}

/// File operation category dispatched to the STA `FileOperations` worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeFileOpKind {
    Copy,
    Move,
    Rename,
    BatchRename,
    CreateFolder,
    CreateFile,
    Delete,
    Restore,
    Link,
}

/// Lifecycle stage of a queued file operation event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeFileOpEventKind {
    Queued,
    Started,
    Progress,
    Completed,
    Cancelled,
}

/// User conflict resolution choice for colliding destination paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeConflictDecision {
    Replace,
    Skip,
    KeepBoth,
    Cancel,
}

/// Per-item error reported by the file operations worker.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeFileOpFailure {
    pub path: String,
    pub hresult: i32,
    pub cleanup_hresult: i32,
    pub details: String,
}

/// Request queued onto the STA `FileOperations` worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeFileOpRequest {
    pub kind: BridgeFileOpKind,
    pub sources: Vec<String>,
    pub destination: String,
    pub new_name: String,
    pub recycle: bool,
    pub record_history: bool,
    pub clears_cut_clipboard: bool,
    pub cut_clipboard_sequence: u32,
    pub undo_token: u64,
    pub batch_rename_pairs: Vec<(String, String)>,
}

/// Plain-data event posted back to the UI window procedure.
#[derive(Debug, Clone, PartialEq)]
pub struct BridgeFileOpEvent {
    pub kind: BridgeFileOpEventKind,
    pub operation: BridgeFileOpKind,
    pub current_item: String,
    pub completed: u32,
    pub total: u32,
    pub percent: u32,
    pub skipped: u32,
    pub failures: Vec<BridgeFileOpFailure>,
    pub affected_paths: Vec<String>,
    pub created_paths: Vec<String>,
    pub clears_cut_clipboard: bool,
    pub cut_clipboard_sequence: u32,
    pub undo_token: u64,
    pub destination_directory: String,
    pub preserve_prior_failures: bool,
}

/// Host contract for `FileOperations` used by `WindowShell`.
pub trait FileOpsHost: Send + Sync {
    fn start(&self, event_window: BridgeHwnd) -> bool;
    fn stop(&self);
    fn set_pre_mutation_hook(&self, hook: Option<BridgePreMutationHook>);
    fn enqueue(&self, request: BridgeFileOpRequest);
    fn enqueue_batch_rename(
        &self,
        pairs: Vec<(String, String)>,
        record_history: bool,
        undo_token: u64,
    );
    fn cancel_current(&self);
    fn has_outstanding_work(&self) -> bool;
}

/// Discriminator for rendered preview payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BridgePreviewKind {
    #[default]
    None,
    Text,
    Image,
}

/// Deliberate preview state resolved by providers and presented by the UI shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BridgePreviewState {
    Ready,
    #[default]
    Unsupported,
    TooLarge,
    PermissionDenied,
    Unavailable,
    CloudPlaceholder,
    Loading,
    Disabled,
}

/// Input descriptor for asynchronous unprivileged preview generation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgePreviewDescriptor {
    pub path: String,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub max_bytes: u64,
    /// When `true` and `max_bytes > 0`, files exceeding `max_bytes` resolve to
    /// `BridgePreviewState::TooLarge` off the UI thread before decoding content.
    pub enforce_max_bytes: bool,
    pub attributes: u32,
    pub is_directory: bool,
    pub file_id_low: u64,
    pub file_id_high: u64,
    pub volume_row_id: i64,
    /// Optional content revision fingerprint (`0` = unspecified) to fence same-path replacement (H3).
    pub content_revision: u64,
}

/// Result returned from `PreviewController` to the UI thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgePreviewResult {
    pub kind: BridgePreviewKind,
    pub state: BridgePreviewState,
    pub text: String,
    pub pixels_bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub file_size_bytes: u64,
    pub truncated: bool,
    pub is_archive_listing: bool,
}

/// Host contract for `PreviewController` used by `WindowShell` and `QuickLookWindow`.
pub trait PreviewHost: Send + Sync {
    fn request(&self, descriptor: BridgePreviewDescriptor) -> u64;
    fn clear(&self);
    fn cancel_and_wait_for_paths(&self, target_paths: &[String], timeout_ms: u32);
}

/// Active shell state passed into command palette filtering and command execution.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeCommandContext {
    pub has_selection: bool,
    pub selection_count: usize,
    pub is_directory: bool,
    pub in_folder_view: bool,
    pub in_search_view: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub can_go_up: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub can_paste: bool,
    pub split_pane_active: bool,
    pub file_operations_outstanding: bool,
    pub current_path: String,
}

/// Host contract for `CommandPalette` used by `WindowShell`.
pub trait CommandPaletteHost {
    fn show(&mut self, context: BridgeCommandContext);
    fn hide(&mut self);
    fn update_context(&mut self, context: BridgeCommandContext);
    fn is_visible(&self) -> bool;
    fn ensure_edit_focus(&mut self) -> bool;
    fn edit_has_focus(&self) -> bool;
    fn set_dark_theme(&mut self, dark: bool);
    fn on_dpi_changed(&mut self);
    fn reposition(&mut self);
}

/// Host contract for `SettingsDialog` used by `WindowShell`.
pub trait SettingsDialogHost {
    fn show(&mut self);
    fn hide(&mut self);
    fn is_visible(&self) -> bool;
    fn set_engine_bridge(&mut self, bridge: Option<Arc<dyn EngineControlBridge>>);
    fn set_engine_active(&mut self, active: bool);
    fn set_dark_theme(&mut self, dark: bool);
    fn on_dpi_changed(&mut self);
}
