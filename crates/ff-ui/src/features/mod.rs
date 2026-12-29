//! Explorer storage analytics, file operations, preview, and command features.

use std::sync::Arc;

use crate::shell_bridge::{
    BridgeHwnd, CommandPaletteHost, DiskMapHost, FileOpsHost, PreviewHost, SettingsDialogHost,
    StorageAnalysisHost,
};

pub mod archive_operations;
pub mod batch_rename_dialog;
pub mod command_palette;
pub mod conflict_dialog;
pub mod disk_map_view;
pub mod file_operations;
pub mod new_file_writer;
pub mod ole_drag_drop;
pub mod parallel_storage_scanner;
pub mod preview_controller;
pub mod quick_actions;
pub mod quick_look_window;
pub mod restart_manager;
pub mod settings_dialog;
pub mod shell_context_menu;
pub mod storage_analysis_view;
pub(crate) mod storage_classifier;

pub use archive_operations::{ArchiveOperationResult, ArchiveOperations, ArchiveWorker};
pub use batch_rename_dialog::BatchRenameDialog;
pub use command_palette::CommandPalette;
pub use conflict_dialog::{ConflictDialog, FileOperationConflictQuestion};
pub use disk_map_view::DiskMapView;
pub use file_operations::{
    FileOpPostedEvent, FileOperations, K_WM_APP_FILE_OPERATION_AVAILABILITY,
    K_WM_APP_FILE_OPERATION_CONFLICT, K_WM_APP_FILE_OPERATION_EVENT,
    format_file_op_terminal_status,
};
pub use new_file_writer::{NewFileWriteResult, NewFileWriter};
pub use ole_drag_drop::OleDragDrop;
pub use parallel_storage_scanner::{
    LastScanMetrics, ParallelStorageScanner, PendingStorageScanUpdate, ScanEvent,
    ScanEventCallback, ScanOptions, ScanProgressCallback, ScanTerminalState,
    StorageScanDeliverySlot,
};
pub use preview_controller::{
    PreviewController, PreviewDelivery, PreviewDeliveryMetrics, PreviewDeliverySlot,
    PreviewProvider,
};
pub use quick_actions::{ProcessLaunchSpec, QuickActions};
pub use quick_look_window::{
    QuickLookControllerFactory, QuickLookSiblingEntry, QuickLookSiblingView,
    QuickLookTargetResolution, QuickLookWindow, resolve_quick_look_target,
};
pub use restart_manager::{LockAttributionResult, LockHolderProcess, RestartManagerAttribution};
pub use settings_dialog::{SettingsDialog, VolumeStatusDeliveryMetrics, VolumeStatusDeliverySlot};
pub use shell_context_menu::ShellContextMenu;
pub use storage_analysis_view::StorageAnalysisView;

#[must_use]
pub fn create_disk_map_host() -> Box<dyn DiskMapHost> {
    Box::new(DiskMapView::new())
}

#[must_use]
pub fn create_storage_analysis_host() -> Box<dyn StorageAnalysisHost> {
    Box::new(StorageAnalysisView::new())
}

#[must_use]
pub fn create_file_ops_host() -> Arc<dyn FileOpsHost> {
    Arc::new(FileOperations::new())
}

#[must_use]
pub fn create_preview_host(notify_hwnd: BridgeHwnd, notify_msg: u32) -> Arc<dyn PreviewHost> {
    Arc::new(PreviewController::new(notify_hwnd, notify_msg))
}

#[must_use]
pub fn create_preview_host_with_slot(slot: Arc<PreviewDeliverySlot>) -> Arc<dyn PreviewHost> {
    Arc::new(PreviewController::with_delivery_slot(slot))
}

#[must_use]
pub fn create_command_palette_host(
    owner_hwnd: BridgeHwnd,
    on_execute: Box<dyn Fn(&str) + Send + Sync>,
) -> Box<dyn CommandPaletteHost> {
    Box::new(CommandPalette::new(owner_hwnd, on_execute))
}

#[must_use]
pub fn create_settings_dialog_host(owner_hwnd: BridgeHwnd) -> Box<dyn SettingsDialogHost> {
    Box::new(SettingsDialog::new(owner_hwnd))
}
