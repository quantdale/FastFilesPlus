//! Windows integration tests for `FileOperations` (STA `IFileOperation` + Undo/Redo),
//! `NewFileWriter` (`CREATE_NEW` + `IStream`), `BatchRename` (swap/cycle/rollback), and
//! `PreviewController` (Text/Archive/Image + cloud-placeholder safety).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ff_ui::app_messages::{
    K_MSG_PREVIEW_READY, K_WM_APP_FILE_OPERATION_CONFLICT, K_WM_APP_FILE_OPERATION_EVENT,
};
use ff_ui::features::file_operations::{
    FileOpPostedEvent, FileOperations, FileOpsTestHooks, describe_file_operation_failure,
    format_file_op_terminal_status,
};
use ff_ui::features::{
    NewFileWriter, PreviewController, PreviewDelivery, PreviewDeliverySlot, PreviewProvider,
    QuickLookSiblingEntry, QuickLookSiblingView, QuickLookTargetResolution, QuickLookWindow,
    SettingsDialog, resolve_quick_look_target,
};
use ff_ui::shell::icon_cache::{IconCache, IconCacheBudget};
use ff_ui::shell::inspector_pane::ExplorerInspectorPane;
use ff_ui::shell::thumbnail_cache::{ContentRevision, ThumbnailCache, ThumbnailCacheBudget};
use ff_ui::shell_bridge::{
    BridgeConnectionState, BridgeFileOpEvent, BridgeFileOpEventKind, BridgeFileOpKind,
    BridgeFileOpRequest, BridgeForgetVolumeResult, BridgeHwnd, BridgePreviewDescriptor,
    BridgePreviewKind, BridgePreviewResult, BridgePreviewState, BridgeUnavailableVolume,
    BridgeVolumeStatusRecord, EngineControlBridge, FileOpsHost, PreviewHost, SettingsDialogHost,
};
use ff_ui_core::explorer_types::ExplorerFileItem;
use ff_ui_core::file_ops::{
    ConflictChoice, ConflictDecision, HistoryItemOutcome, HistoryRootOutcome, ReversibleOperation,
    ReversibleOperationKind, ReversiblePath,
};
use ff_ui_core::preview_model::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    MatchResult, PreviewKind, PreviewResult, PreviewState,
};
use ff_ui_win32::extended_path::extended_length_path;
use ff_ui_win32::guards::OwnedHwnd;
use ff_ui_win32::util::to_wide_null;
use parking_lot::Mutex;
use windows::Win32::Foundation::{E_FAIL, HGLOBAL, HWND, LPARAM, LRESULT, S_OK, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_UNPINNED,
    FILE_FLAGS_AND_ATTRIBUTES, GetFileAttributesW, SetFileAttributesW,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC, STREAM_SEEK,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GWLP_USERDATA, GetWindowLongPtrW,
    HWND_MESSAGE, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    RegisterClassW, SetWindowLongPtrW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
};
use windows_core::{PCWSTR, Result, implement};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

struct TestHostWindow {
    hwnd: OwnedHwnd,
    state: Box<TestHostState>,
}

struct TestHostState {
    file_op_events: Mutex<VecDeque<FileOpPostedEvent>>,
    preview_slot: Arc<PreviewDeliverySlot>,
    preview_events: Mutex<VecDeque<(u64, ff_ui::shell_bridge::BridgePreviewResult)>>,
    conflict_choice: ConflictChoice,
}

unsafe extern "system" fn test_host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` points to `TestHostState` boxed and owned by `TestHostWindow` until drop.
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TestHostState;
        if let Some(st) = ptr.as_ref() {
            if msg == K_WM_APP_FILE_OPERATION_EVENT && lparam.0 != 0 {
                let boxed = Box::from_raw(lparam.0 as *mut FileOpPostedEvent);
                st.file_op_events.lock().push_back(*boxed);
                return LRESULT(0);
            }
            if msg == K_WM_APP_FILE_OPERATION_CONFLICT && lparam.0 != 0 {
                let q = Box::from_raw(
                    lparam.0 as *mut Arc<ff_ui::features::FileOperationConflictQuestion>,
                );
                q.answer(ConflictDecision {
                    choice: st.conflict_choice,
                    apply_to_all_remaining: true,
                });
                return LRESULT(0);
            }
            if msg == K_MSG_PREVIEW_READY {
                if let Some(delivery) = st.preview_slot.take_latest() {
                    st.preview_events
                        .lock()
                        .push_back((delivery.request_id, delivery.result));
                }
                return LRESULT(0);
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

impl TestHostWindow {
    fn new(conflict_choice: ConflictChoice) -> Self {
        let class_name = to_wide_null("FastFilesTestFileOpsMsgWnd");
        // SAFETY: Querying process module handle for message-only window class registration.
        let instance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(test_host_wnd_proc),
            hInstance: instance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: Registering message-only window class once per process.
        unsafe {
            let _ = RegisterClassW(&wc);
        }

        let empty = to_wide_null("");
        // SAFETY: Creating a message-only HWND (`HWND_MESSAGE`) owned by `OwnedHwnd`.
        let raw_hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(empty.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance.into()),
                None,
            )
            .expect("CreateWindowExW HWND_MESSAGE")
        };
        let preview_slot = Arc::new(PreviewDeliverySlot::new_open(
            BridgeHwnd(raw_hwnd.0 as isize),
            K_MSG_PREVIEW_READY,
            1,
        ));
        let state = Box::new(TestHostState {
            file_op_events: Mutex::new(VecDeque::new()),
            preview_slot,
            preview_events: Mutex::new(VecDeque::new()),
            conflict_choice,
        });
        let raw_state: *const TestHostState = &*state;
        // SAFETY: `state` lives in `Box` inside `TestHostWindow` and outlives `hwnd` (destroyed first).
        unsafe {
            SetWindowLongPtrW(raw_hwnd, GWLP_USERDATA, raw_state as isize);
        }
        Self {
            hwnd: OwnedHwnd::from_raw(raw_hwnd).expect("valid hwnd"),
            state,
        }
    }

    fn bridge_hwnd(&self) -> BridgeHwnd {
        BridgeHwnd(self.hwnd.as_raw().0 as isize)
    }

    fn preview_slot(&self) -> Arc<PreviewDeliverySlot> {
        Arc::clone(&self.state.preview_slot)
    }

    fn pump_once(&self) {
        let mut msg = MSG::default();
        // SAFETY: Pumping queued messages for `self.hwnd` on the creating thread.
        unsafe {
            while PeekMessageW(&mut msg, Some(self.hwnd.as_raw()), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn wait_for_file_op_terminal(
        &self,
        ops: &FileOperations,
        timeout: Duration,
    ) -> FileOpPostedEvent {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump_once();
            while let Some(ev) = self.state.file_op_events.lock().pop_front() {
                ops.record_completed_event(&ev);
                if matches!(
                    ev.bridge.kind,
                    BridgeFileOpEventKind::Completed | BridgeFileOpEventKind::Cancelled
                ) {
                    return ev;
                }
            }
            let now = Instant::now();
            assert!(
                now < deadline,
                "Timed out waiting for FileOperations completion"
            );
            let wait_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, 50) as u32;
            // SAFETY: Waiting on the current thread's message queue until posted events arrive.
            unsafe {
                let _ = MsgWaitForMultipleObjects(None, false, wait_ms, QS_ALLINPUT);
            }
        }
    }

    fn wait_for_preview(
        &self,
        request_id: u64,
        timeout: Duration,
    ) -> ff_ui::shell_bridge::BridgePreviewResult {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump_once();
            while let Some((id, res)) = self.state.preview_events.lock().pop_front() {
                if id == request_id {
                    return res;
                }
            }
            let now = Instant::now();
            assert!(
                now < deadline,
                "Timed out waiting for PreviewController completion"
            );
            let wait_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, 50) as u32;
            // SAFETY: Waiting on the current thread's message queue until posted preview arrives.
            unsafe {
                let _ = MsgWaitForMultipleObjects(None, false, wait_ms, QS_ALLINPUT);
            }
        }
    }
}

impl Drop for TestHostWindow {
    fn drop(&mut self) {
        self.state.preview_slot.close();
        // Destroy HWND before clearing/dropping `state` so no `WndProc` touches freed memory.
        self.hwnd.destroy();
    }
}

#[test]
fn sta_file_operations_create_copy_move_rename_delete_undo_and_pre_hook() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("workspace");
    let dest = dir.path().join("dest");
    fs::create_dir_all(&root).expect("mkdir root");
    fs::create_dir_all(&dest).expect("mkdir dest");

    let host = TestHostWindow::new(ConflictChoice::Cancel);
    let ops = FileOperations::new();
    let hook_calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_clone = Arc::clone(&hook_calls);
    ops.set_pre_mutation_hook(Some(Arc::new(move |paths| {
        hook_clone.lock().push(paths.to_vec());
    })));
    assert!(ops.start(host.bridge_hwnd()));

    // 1. CreateFolder + CreateFile.
    ops.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::CreateFolder,
        sources: Vec::new(),
        destination: root.to_string_lossy().into_owned(),
        new_name: "sub".to_owned(),
        recycle: false,
        record_history: false,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_dir = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_dir.bridge.failures.is_empty(),
        "{:?}",
        ev_dir.bridge.failures
    );
    assert!(root.join("sub").is_dir());

    ops.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::CreateFile,
        sources: Vec::new(),
        destination: root.to_string_lossy().into_owned(),
        new_name: "alpha.txt".to_owned(),
        recycle: false,
        record_history: false,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_file = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_file.bridge.failures.is_empty(),
        "{:?}",
        ev_file.bridge.failures
    );
    let alpha = root.join("alpha.txt");
    assert!(alpha.is_file());
    fs::write(&alpha, b"fastfiles-sta-payload").expect("write payload");

    // 2. Real STA IFileOperation Copy into `root/sub`.
    let sub_dir = root.join("sub");
    ops.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Copy,
        sources: vec![alpha.to_string_lossy().into_owned()],
        destination: sub_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: false,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_copy = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_copy.bridge.failures.is_empty(),
        "{:?}",
        ev_copy.bridge.failures
    );
    let copied = sub_dir.join("alpha.txt");
    assert_eq!(
        fs::read(&copied).expect("read copied"),
        b"fastfiles-sta-payload"
    );
    assert!(alpha.is_file());

    // 3. Rename `sub/alpha.txt` -> `sub/beta.txt` with Undo history.
    ops.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Rename,
        sources: vec![copied.to_string_lossy().into_owned()],
        destination: String::new(),
        new_name: "beta.txt".to_owned(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_ren = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_ren.bridge.failures.is_empty(),
        "{:?}",
        ev_ren.bridge.failures
    );
    let beta = sub_dir.join("beta.txt");
    assert!(beta.is_file());
    assert!(!copied.exists());
    assert!(!ops.undo_history_snapshot().is_empty());
    assert!(!hook_calls.lock().is_empty(), "PreMutationHook must fire");

    // Undo rename: `sub/beta.txt` -> `sub/alpha.txt`.
    assert!(ops.execute_undo());
    let ev_undo_ren = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_undo_ren.bridge.failures.is_empty(),
        "{:?}",
        ev_undo_ren.bridge.failures
    );
    assert!(copied.is_file());
    assert!(!beta.exists());

    // 4. Real STA IFileOperation Move `sub/alpha.txt` -> `dest/alpha.txt` + Undo Move.
    ops.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Move,
        sources: vec![copied.to_string_lossy().into_owned()],
        destination: dest.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_move = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_move.bridge.failures.is_empty(),
        "{:?}",
        ev_move.bridge.failures
    );
    let moved_path = dest.join("alpha.txt");
    assert!(moved_path.is_file());
    assert!(!copied.exists());

    assert!(ops.execute_undo());
    let ev_undo_move = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_undo_move.bridge.failures.is_empty(),
        "{:?}",
        ev_undo_move.bridge.failures
    );
    assert!(copied.is_file());
    assert!(!moved_path.exists());

    // 5. Recycle Delete + Undo Restore (or explicit failure if volume Recycle Bin unavailable).
    ops.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Delete,
        sources: vec![copied.to_string_lossy().into_owned()],
        destination: String::new(),
        new_name: String::new(),
        recycle: true,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_rec = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    if ev_rec.bridge.failures.is_empty() {
        assert!(!copied.exists());
        assert!(ops.execute_undo(), "Recycle delete must be undoable");
        let ev_restore = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
        assert!(
            ev_restore.bridge.failures.is_empty(),
            "Restore from Recycle Bin failed: {:?}",
            ev_restore.bridge.failures
        );
        assert!(copied.is_file());
        assert_eq!(
            fs::read(&copied).expect("read restored"),
            b"fastfiles-sta-payload"
        );
    }

    // 6. Permanent Delete (`recycle: false`) ensures cleanup.
    if copied.exists() {
        ops.enqueue(BridgeFileOpRequest {
            kind: BridgeFileOpKind::Delete,
            sources: vec![copied.to_string_lossy().into_owned()],
            destination: String::new(),
            new_name: String::new(),
            recycle: false,
            record_history: false,
            clears_cut_clipboard: false,
            cut_clipboard_sequence: 0,
            undo_token: 0,
            batch_rename_pairs: Vec::new(),
        });
        let ev_del = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
        assert!(
            ev_del.bridge.failures.is_empty(),
            "{:?}",
            ev_del.bridge.failures
        );
        assert!(!copied.exists());
    }

    ops.stop();
}

#[test]
fn sta_file_operations_undo_sets_can_redo_and_execute_redo_restores_rename_move_and_swap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("src");
    let dst_dir = dir.path().join("dst");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    fs::create_dir_all(&dst_dir).expect("mkdir dst");

    let alpha = src_dir.join("alpha.txt");
    let renamed = src_dir.join("renamed.txt");
    let moved = dst_dir.join("renamed.txt");
    fs::write(&alpha, b"redo-payload").expect("write alpha");

    let host = TestHostWindow::new(ConflictChoice::Cancel);
    let ops = FileOperations::new();
    assert!(ops.start(host.bridge_hwnd()));

    // 1. Rename -> Undo -> can_redo() == true -> Redo restores `renamed.txt`.
    ops.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Rename,
        sources: vec![alpha.to_string_lossy().into_owned()],
        destination: String::new(),
        new_name: "renamed.txt".to_owned(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_ren = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_ren.bridge.failures.is_empty(),
        "{:?}",
        ev_ren.bridge.failures
    );
    assert!(renamed.is_file());
    assert!(ops.can_undo());
    assert!(!ops.can_redo());

    assert!(ops.execute_undo());
    let ev_undo_ren = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_undo_ren.bridge.failures.is_empty(),
        "{:?}",
        ev_undo_ren.bridge.failures
    );
    assert!(alpha.is_file());
    assert!(!renamed.exists());
    assert!(!ops.can_undo());
    assert!(ops.can_redo());

    assert!(ops.execute_redo());
    let ev_redo_ren = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_redo_ren.bridge.failures.is_empty(),
        "{:?}",
        ev_redo_ren.bridge.failures
    );
    assert!(renamed.is_file());
    assert!(!alpha.exists());
    assert_eq!(fs::read(&renamed).expect("read redone"), b"redo-payload");
    assert!(ops.can_undo());
    assert!(!ops.can_redo());

    // 2. Move -> Undo -> can_redo() == true -> Redo restores `dst/renamed.txt`.
    ops.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Move,
        sources: vec![renamed.to_string_lossy().into_owned()],
        destination: dst_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_move = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_move.bridge.failures.is_empty(),
        "{:?}",
        ev_move.bridge.failures
    );
    assert!(moved.is_file());
    assert!(!renamed.exists());

    assert!(ops.execute_undo());
    let ev_undo_move = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_undo_move.bridge.failures.is_empty(),
        "{:?}",
        ev_undo_move.bridge.failures
    );
    assert!(renamed.is_file());
    assert!(!moved.exists());
    assert!(ops.can_redo());

    assert!(ops.execute_redo());
    let ev_redo_move = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_redo_move.bridge.failures.is_empty(),
        "{:?}",
        ev_redo_move.bridge.failures
    );
    assert!(moved.is_file());
    assert!(!renamed.exists());
    assert_eq!(fs::read(&moved).expect("read redone move"), b"redo-payload");
    assert!(!ops.can_redo());

    // 3. BatchRename swap -> Undo -> Redo.
    let p1 = src_dir.join("one.txt");
    let p2 = src_dir.join("two.txt");
    fs::write(&p1, b"ONE").expect("write p1");
    fs::write(&p2, b"TWO").expect("write p2");
    ops.enqueue_batch_rename(
        vec![
            (p1.to_string_lossy().into_owned(), "two.txt".to_owned()),
            (p2.to_string_lossy().into_owned(), "one.txt".to_owned()),
        ],
        true,
        0,
    );
    let ev_swap = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_swap.bridge.failures.is_empty(),
        "{:?}",
        ev_swap.bridge.failures
    );
    assert_eq!(fs::read(&p1).expect("p1 swapped"), b"TWO");
    assert_eq!(fs::read(&p2).expect("p2 swapped"), b"ONE");

    assert!(ops.execute_undo());
    let ev_undo_swap = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_undo_swap.bridge.failures.is_empty(),
        "{:?}",
        ev_undo_swap.bridge.failures
    );
    assert_eq!(fs::read(&p1).expect("p1 undone"), b"ONE");
    assert_eq!(fs::read(&p2).expect("p2 undone"), b"TWO");
    assert!(ops.can_redo());

    assert!(ops.execute_redo());
    let ev_redo_swap = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_redo_swap.bridge.failures.is_empty(),
        "{:?}",
        ev_redo_swap.bridge.failures
    );
    assert_eq!(fs::read(&p1).expect("p1 redone"), b"TWO");
    assert_eq!(fs::read(&p2).expect("p2 redone"), b"ONE");
    assert!(!ops.can_redo());

    ops.stop();
}

#[implement(IStream)]
struct FailingComStream;

impl ISequentialStream_Impl for FailingComStream_Impl {
    fn Read(&self, _pv: *mut c_void, _cb: u32, _pcbread: *mut u32) -> windows_core::HRESULT {
        E_FAIL
    }

    fn Write(&self, _pv: *const c_void, _cb: u32, _pcbwritten: *mut u32) -> windows_core::HRESULT {
        E_FAIL
    }
}

impl IStream_Impl for FailingComStream_Impl {
    fn Seek(
        &self,
        _dlibmove: i64,
        _dworigin: STREAM_SEEK,
        _plibnewposition: *mut u64,
    ) -> Result<()> {
        Ok(())
    }

    fn SetSize(&self, _libnewsize: u64) -> Result<()> {
        Ok(())
    }

    fn CopyTo(
        &self,
        _pstm: windows_core::Ref<'_, IStream>,
        _cb: u64,
        _pcbread: *mut u64,
        _pcbwritten: *mut u64,
    ) -> Result<()> {
        Err(windows_core::Error::from_hresult(E_FAIL))
    }

    fn Commit(&self, _grfcommitflags: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: &LOCKTYPE) -> Result<()> {
        Ok(())
    }

    fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> Result<()> {
        Ok(())
    }

    fn Stat(&self, _pstatstg: *mut STATSTG, _grfstatflag: &STATFLAG) -> Result<()> {
        Err(windows_core::Error::from_hresult(E_FAIL))
    }

    fn Clone(&self) -> Result<IStream> {
        Err(windows_core::Error::from_hresult(E_FAIL))
    }
}

struct FailingIoReader {
    sent: bool,
}

impl Read for FailingIoReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.sent {
            self.sent = true;
            let chunk = b"first-chunk";
            buf[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        } else {
            Err(io::Error::other("simulated io error"))
        }
    }
}

#[test]
fn new_file_writer_create_new_collision_and_stream_unlink_on_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("unique.txt");
    let target_str = target.to_string_lossy().into_owned();

    // 1. COM IStream write after seeking past 0 verifies rewind-before-read.
    // SAFETY: Creating an in-memory `IStream` over an HGLOBAL and writing bytes.
    let stream = unsafe {
        let s = CreateStreamOnHGlobal(HGLOBAL::default(), true).expect("CreateStreamOnHGlobal");
        let payload = b"stream-payload";
        let mut written = 0u32;
        s.Write(
            payload.as_ptr().cast(),
            payload.len() as u32,
            Some(&raw mut written),
        )
        .ok()
        .expect("stream write");
        // Deliberately leave cursor at end; write_stream must seek to 0.
        s
    };
    let wr = NewFileWriter::write_stream(&target_str, Some(&stream));
    assert!(wr.is_ok(), "write_stream failed: 0x{:08X}", wr.error);
    assert_eq!(fs::read(&target).expect("read"), b"stream-payload");

    // 2. Collision safety: CREATE_NEW must fail without overwriting.
    let dup = NewFileWriter::write_bytes(&target_str, b"clobber");
    assert!(!dup.is_ok());
    assert_eq!(
        fs::read(&target).expect("read preserved"),
        b"stream-payload"
    );

    // 3. Failing COM IStream must unlink empty newly created file cleanly.
    let fail_stream_path = dir.path().join("fail_stream.txt");
    let fail_stream: IStream = FailingComStream.into();
    let res_fail_stream =
        NewFileWriter::write_stream(&fail_stream_path.to_string_lossy(), Some(&fail_stream));
    assert!(!res_fail_stream.is_ok());
    assert_eq!(res_fail_stream.cleanup_error, S_OK.0);
    assert!(!fail_stream_path.exists());

    // 4. Mid-stream reader failure must unlink partial file cleanly.
    let fail_reader_path = dir.path().join("fail_reader.txt");
    let mut reader = FailingIoReader { sent: false };
    let res_fail_reader =
        NewFileWriter::write_reader(&fail_reader_path.to_string_lossy(), &mut reader);
    assert!(!res_fail_reader.is_ok());
    assert_eq!(res_fail_reader.cleanup_error, S_OK.0);
    assert!(!fail_reader_path.exists());
}

fn count_staging_files(dir: &Path) -> usize {
    fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".ff_batch_"))
        .count()
}

#[test]
fn batch_rename_two_phase_swap_cycle_and_blocked_failure_rollback() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    let c = dir.path().join("c.txt");
    let existing = dir.path().join("existing.txt");
    fs::write(&a, b"ALPHA").expect("write a");
    fs::write(&b, b"BETA").expect("write b");
    fs::write(&c, b"GAMMA").expect("write c");
    fs::write(&existing, b"KEEP").expect("write existing");

    let host = TestHostWindow::new(ConflictChoice::Cancel);
    let ops = FileOperations::new();
    assert!(ops.start(host.bridge_hwnd()));

    // 1. Two-phase atomic swap `a <-> b`.
    ops.enqueue_batch_rename(
        vec![
            (a.to_string_lossy().into_owned(), "b.txt".to_owned()),
            (b.to_string_lossy().into_owned(), "a.txt".to_owned()),
        ],
        true,
        0,
    );
    let ev_swap = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_swap.bridge.failures.is_empty(),
        "{:?}",
        ev_swap.bridge.failures
    );
    assert_eq!(fs::read(&a).expect("read a"), b"BETA");
    assert_eq!(fs::read(&b).expect("read b"), b"ALPHA");
    assert_eq!(count_staging_files(dir.path()), 0);

    // Undo the swap restores original contents.
    assert!(ops.execute_undo());
    let ev_undo = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_undo.bridge.failures.is_empty(),
        "{:?}",
        ev_undo.bridge.failures
    );
    assert_eq!(fs::read(&a).expect("read a"), b"ALPHA");
    assert_eq!(fs::read(&b).expect("read b"), b"BETA");

    // 2. Three-way cycle `a -> b, b -> c, c -> a`.
    ops.enqueue_batch_rename(
        vec![
            (a.to_string_lossy().into_owned(), "b.txt".to_owned()),
            (b.to_string_lossy().into_owned(), "c.txt".to_owned()),
            (c.to_string_lossy().into_owned(), "a.txt".to_owned()),
        ],
        false,
        0,
    );
    let ev_cycle = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        ev_cycle.bridge.failures.is_empty(),
        "{:?}",
        ev_cycle.bridge.failures
    );
    assert_eq!(fs::read(&b).expect("read b"), b"ALPHA");
    assert_eq!(fs::read(&c).expect("read c"), b"BETA");
    assert_eq!(fs::read(&a).expect("read a"), b"GAMMA");
    assert_eq!(count_staging_files(dir.path()), 0);

    // 3. Failure rollback across blocked slot: `a -> b` commits in phase 2, then `b -> existing` fails,
    // blocking `b`'s staging rollback until committed `b` (ex-`a`) rolls back to staging.
    ops.enqueue_batch_rename(
        vec![
            (a.to_string_lossy().into_owned(), "b.txt".to_owned()),
            (b.to_string_lossy().into_owned(), "existing.txt".to_owned()),
        ],
        false,
        0,
    );
    let ev_rb = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        !ev_rb.bridge.failures.is_empty(),
        "Collision must report failure"
    );
    assert_eq!(fs::read(&a).expect("a rolled back"), b"GAMMA");
    assert_eq!(fs::read(&b).expect("b rolled back"), b"ALPHA");
    assert_eq!(fs::read(&existing).expect("existing untouched"), b"KEEP");
    assert_eq!(count_staging_files(dir.path()), 0);

    ops.stop();
}

fn write_minimal_2x2_bmp(path: &Path) {
    // 2x2 24-bit uncompressed Windows BMP: 14-byte BITMAPFILEHEADER + 40-byte BITMAPINFOHEADER + 16-byte padded pixels.
    let mut bmp = Vec::with_capacity(70);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&70u32.to_le_bytes()); // file size
    bmp.extend_from_slice(&0u32.to_le_bytes()); // reserved
    bmp.extend_from_slice(&54u32.to_le_bytes()); // pixel offset
    bmp.extend_from_slice(&40u32.to_le_bytes()); // DIB header size
    bmp.extend_from_slice(&2i32.to_le_bytes()); // width = 2
    bmp.extend_from_slice(&2i32.to_le_bytes()); // height = 2
    bmp.extend_from_slice(&1u16.to_le_bytes()); // planes = 1
    bmp.extend_from_slice(&24u16.to_le_bytes()); // bpp = 24
    bmp.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    bmp.extend_from_slice(&16u32.to_le_bytes()); // image size
    bmp.extend_from_slice(&0i32.to_le_bytes());
    bmp.extend_from_slice(&0i32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    // Row 0 (BGR, BGR + 2 pad bytes)
    bmp.extend_from_slice(&[0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0x00, 0x00]);
    // Row 1 (BGR, BGR + 2 pad bytes)
    bmp.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x00, 0x00]);
    fs::write(path, bmp).expect("write bmp");
}

#[test]
fn preview_controller_text_archive_image_and_cloud_placeholder_safety() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Text preview + truncation + extensionless sniff + binary rejection.
    let txt_path = dir.path().join("sample.txt");
    fs::write(&txt_path, "line 1\nline 2\nline 3\n").expect("write txt");

    let long_txt_path = dir.path().join("long.log");
    let big_body = "abcdef0123456789\n".repeat(400);
    fs::write(&long_txt_path, big_body).expect("write long.log");

    let sniff_path = dir.path().join("README");
    fs::write(&sniff_path, "Extensionless ASCII documentation\n").expect("write README");

    let bin_path = dir.path().join("blob.bin");
    fs::write(&bin_path, [0u8, 1, 2, 3, 255, 0, 128]).expect("write bin");

    // 2. Archive preview (.zip).
    let zip_path = dir.path().join("archive.zip");
    {
        let f = File::create(&zip_path).expect("create zip");
        let mut w = ZipWriter::new(f);
        w.start_file("docs/hello.md", SimpleFileOptions::default())
            .expect("start file");
        w.write_all(b"# Hello").expect("write");
        w.finish().expect("finish");
    }

    // 3. Image preview (.bmp via WIC).
    let bmp_path = dir.path().join("tiny.bmp");
    write_minimal_2x2_bmp(&bmp_path);

    // 4. Real on-disk FILE_ATTRIBUTE_OFFLINE file with corrupt/non-text bytes (must NOT be opened/hydrated).
    let offline_path = dir.path().join("cloud_only.txt");
    fs::write(&offline_path, [0xFFu8; 32]).expect("write offline");
    let offline_w = to_wide_null(&offline_path.to_string_lossy());
    // SAFETY: `offline_w` is NUL-terminated UTF-16 path to our temp file.
    unsafe {
        SetFileAttributesW(
            PCWSTR(offline_w.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_OFFLINE),
        )
        .expect("SetFileAttributesW OFFLINE");
    }

    let host = TestHostWindow::new(ConflictChoice::Cancel);
    let ctrl = PreviewController::with_delivery_slot(host.preview_slot());

    let txt_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: txt_path.to_string_lossy().into_owned(),
        ..Default::default()
    });
    assert_eq!(txt_res.state, BridgePreviewState::Ready);
    assert_eq!(txt_res.kind, BridgePreviewKind::Text);
    assert!(txt_res.text.contains("line 2"));

    let trunc_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: long_txt_path.to_string_lossy().into_owned(),
        max_bytes: 256,
        ..Default::default()
    });
    assert_eq!(trunc_res.state, BridgePreviewState::Ready);
    assert!(trunc_res.truncated);

    let sniff_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: sniff_path.to_string_lossy().into_owned(),
        ..Default::default()
    });
    assert_eq!(sniff_res.state, BridgePreviewState::Ready);
    assert_eq!(sniff_res.kind, BridgePreviewKind::Text);
    assert!(sniff_res.text.contains("Extensionless"));

    let bin_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: bin_path.to_string_lossy().into_owned(),
        ..Default::default()
    });
    assert_eq!(bin_res.state, BridgePreviewState::Unsupported);

    let zip_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: zip_path.to_string_lossy().into_owned(),
        ..Default::default()
    });
    assert_eq!(zip_res.state, BridgePreviewState::Ready);
    assert_eq!(zip_res.kind, BridgePreviewKind::Text);
    assert!(zip_res.is_archive_listing);
    assert!(zip_res.text.contains("docs/hello.md"));

    // Async request posts to HWND via `PostMessageW`.
    let img_req_id = ctrl.request(BridgePreviewDescriptor {
        path: bmp_path.to_string_lossy().into_owned(),
        ..Default::default()
    });
    let img_res = host.wait_for_preview(img_req_id, Duration::from_secs(5));
    assert_eq!(img_res.state, BridgePreviewState::Ready);
    assert_eq!(img_res.kind, BridgePreviewKind::Image);
    assert_eq!((img_res.width, img_res.height), (2, 2));
    assert_eq!(img_res.pixels_bgra.len(), 2 * 2 * 4);

    // Cloud-placeholder safety:
    // (a) `FILE_ATTRIBUTE_UNPINNED` alone must NOT trigger `CloudPlaceholder`.
    let unpinned_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: txt_path.to_string_lossy().into_owned(),
        attributes: FILE_ATTRIBUTE_UNPINNED.0,
        ..Default::default()
    });
    assert_eq!(unpinned_res.state, BridgePreviewState::Ready);
    assert_eq!(unpinned_res.kind, BridgePreviewKind::Text);

    // (b) `K_CLOUD_PLACEHOLDER_ATTRIBUTES` bits short-circuit without hydrating.
    for attr in [
        FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    ] {
        let ph_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
            path: txt_path.to_string_lossy().into_owned(),
            attributes: attr,
            ..Default::default()
        });
        assert_eq!(
            ph_res.state,
            BridgePreviewState::CloudPlaceholder,
            "Attribute 0x{attr:08X} must return CloudPlaceholder"
        );
    }

    // (c) On-disk `FILE_ATTRIBUTE_OFFLINE` detected safely even when `descriptor.attributes == 0`.
    let disk_offline_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: offline_path.to_string_lossy().into_owned(),
        attributes: 0,
        ..Default::default()
    });
    assert_eq!(disk_offline_res.state, BridgePreviewState::CloudPlaceholder);

    // Reset attribute before tempdir drop.
    // SAFETY: `offline_w` is valid NUL-terminated UTF-16 path.
    unsafe {
        let _ = SetFileAttributesW(PCWSTR(offline_w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
    }

    // Verify `cancel_and_wait_for_paths` joins cleanly without hanging.
    let cancel_req = ctrl.request(BridgePreviewDescriptor {
        path: long_txt_path.to_string_lossy().into_owned(),
        ..Default::default()
    });
    assert!(cancel_req != 0);
    ctrl.cancel_and_wait_for_paths(&[dir.path().to_string_lossy().into_owned()], 500);
    let _ = AtomicBool::new(false).load(Ordering::Relaxed);
}

#[test]
fn sta_file_operations_history_skip_partial_keep_both_and_duplicate_notifications() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("src");
    let dst_dir = dir.path().join("dst");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    fs::create_dir_all(&dst_dir).expect("mkdir dst");

    // 1. All-skip during undo of a Move keeps undo retryable and creates NO redo.
    let skip_src = src_dir.join("skip_me.txt");
    let skip_dst = dst_dir.join("skip_me.txt");
    fs::write(&skip_src, b"MOVED_SENTINEL").expect("write");

    let host_skip = TestHostWindow::new(ConflictChoice::Skip);
    let ops_skip = FileOperations::new();
    assert!(ops_skip.start(host_skip.bridge_hwnd()));

    ops_skip.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Move,
        sources: vec![skip_src.to_string_lossy().into_owned()],
        destination: dst_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_move = host_skip.wait_for_file_op_terminal(&ops_skip, Duration::from_secs(10));
    assert!(ev_move.bridge.failures.is_empty());
    assert!(skip_dst.is_file());
    assert!(!skip_src.exists());
    assert_eq!(ops_skip.undo_history_snapshot().len(), 1);
    assert_eq!(ops_skip.redo_history_snapshot().len(), 0);

    // Place a conflicting occupant at original source path.
    fs::write(&skip_src, b"OCCUPANT_SENTINEL").expect("write occupant");
    assert!(ops_skip.execute_undo());
    let ev_undo_skip = host_skip.wait_for_file_op_terminal(&ops_skip, Duration::from_secs(10));
    assert_eq!(ev_undo_skip.bridge.kind, BridgeFileOpEventKind::Completed);
    assert_eq!(ev_undo_skip.bridge.skipped, 1);
    assert_eq!(ev_undo_skip.bridge.completed, 0);
    // Undo MUST remain available, Redo MUST remain empty, occupant MUST stay intact.
    assert!(ops_skip.can_undo());
    assert!(!ops_skip.can_redo());
    assert_eq!(ops_skip.undo_history_snapshot().len(), 1);
    assert_eq!(ops_skip.redo_history_snapshot().len(), 0);
    assert_eq!(
        fs::read(&skip_src).expect("occupant intact"),
        b"OCCUPANT_SENTINEL"
    );
    assert_eq!(
        fs::read(&skip_dst).expect("moved still in dst"),
        b"MOVED_SENTINEL"
    );

    // Replaying the same terminal event (duplicate notification) is a strict no-op.
    let dup = ops_skip.record_completed_event(&ev_undo_skip);
    assert!(!dup.consumed);
    assert_eq!(ops_skip.undo_history_snapshot().len(), 1);
    assert_eq!(ops_skip.redo_history_snapshot().len(), 0);

    // 2. Partial batch: move two files [first, second], place conflict ONLY at `second`, undo with Skip.
    let b1_src = src_dir.join("batch_one.txt");
    let b2_src = src_dir.join("batch_two.txt");
    let b1_dst = dst_dir.join("batch_one.txt");
    let b2_dst = dst_dir.join("batch_two.txt");
    fs::write(&b1_src, b"BATCH_ONE_ORIG").expect("write b1");
    fs::write(&b2_src, b"BATCH_TWO_ORIG").expect("write b2");

    ops_skip.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Move,
        sources: vec![
            b1_src.to_string_lossy().into_owned(),
            b2_src.to_string_lossy().into_owned(),
        ],
        destination: dst_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_batch = host_skip.wait_for_file_op_terminal(&ops_skip, Duration::from_secs(10));
    assert!(ev_batch.bridge.failures.is_empty());
    assert!(b1_dst.is_file() && b2_dst.is_file());

    // Conflict only on `batch_two.txt`.
    fs::write(&b2_src, b"BATCH_TWO_OCCUPANT").expect("write b2 occupant");
    assert!(ops_skip.execute_undo());
    let ev_batch_undo = host_skip.wait_for_file_op_terminal(&ops_skip, Duration::from_secs(10));
    assert_eq!(ev_batch_undo.bridge.completed, 1);
    assert_eq!(ev_batch_undo.bridge.skipped, 1);
    assert!(b1_src.is_file() && !b1_dst.exists());
    assert_eq!(fs::read(&b1_src).expect("b1 restored"), b"BATCH_ONE_ORIG");
    assert_eq!(
        fs::read(&b2_src).expect("b2 occupant"),
        b"BATCH_TWO_OCCUPANT"
    );
    assert_eq!(
        fs::read(&b2_dst).expect("b2 still in dst"),
        b"BATCH_TWO_ORIG"
    );

    // Redo stack must hold ONLY `batch_one.txt`; undo top must hold ONLY `batch_two.txt`.
    let redo_top = ops_skip
        .redo_history_snapshot()
        .peek()
        .cloned()
        .expect("redo top");
    assert_eq!(redo_top.paths.len(), 1);
    assert!(redo_top.paths[0].original_path.ends_with("batch_one.txt"));
    let undo_top = ops_skip
        .undo_history_snapshot()
        .peek()
        .cloned()
        .expect("undo top");
    assert_eq!(undo_top.paths.len(), 1);
    assert!(undo_top.paths[0].original_path.ends_with("batch_two.txt"));

    // Executing Redo affects ONLY `batch_one.txt` and leaves `batch_two.txt` occupant untouched.
    assert!(ops_skip.execute_redo());
    let ev_batch_redo = host_skip.wait_for_file_op_terminal(&ops_skip, Duration::from_secs(10));
    assert!(ev_batch_redo.bridge.failures.is_empty());
    assert!(b1_dst.is_file() && !b1_src.exists());
    assert_eq!(
        fs::read(&b2_src).expect("b2 occupant untouched"),
        b"BATCH_TWO_OCCUPANT"
    );
    assert_eq!(
        fs::read(&b2_dst).expect("b2 dst untouched"),
        b"BATCH_TWO_ORIG"
    );
    ops_skip.stop();

    // 3. Keep Both on Move undo follows the alternate destination on subsequent Redo and Undo.
    let kb_src = src_dir.join("keepboth.txt");
    let kb_dst = dst_dir.join("keepboth.txt");
    let kb_alt = src_dir.join("keepboth (2).txt");
    fs::write(&kb_src, b"KB_MOVED").expect("write kb");

    let host_kb = TestHostWindow::new(ConflictChoice::KeepBoth);
    let ops_kb = FileOperations::new();
    assert!(ops_kb.start(host_kb.bridge_hwnd()));

    ops_kb.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Move,
        sources: vec![kb_src.to_string_lossy().into_owned()],
        destination: dst_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_kb_move = host_kb.wait_for_file_op_terminal(&ops_kb, Duration::from_secs(10));
    assert!(ev_kb_move.bridge.failures.is_empty());

    // Place occupant at original `keepboth.txt`, then Undo with Keep Both.
    fs::write(&kb_src, b"KB_OCCUPANT").expect("write occupant");
    assert!(ops_kb.execute_undo());
    let ev_kb_undo = host_kb.wait_for_file_op_terminal(&ops_kb, Duration::from_secs(10));
    assert!(ev_kb_undo.bridge.failures.is_empty());
    assert_eq!(fs::read(&kb_src).expect("occupant"), b"KB_OCCUPANT");
    assert_eq!(fs::read(&kb_alt).expect("alt restored"), b"KB_MOVED");
    assert!(!kb_dst.exists());

    // Redo MUST move `keepboth (2).txt` (not `keepboth.txt`!) back to `dst/keepboth.txt`.
    assert!(ops_kb.execute_redo());
    let ev_kb_redo = host_kb.wait_for_file_op_terminal(&ops_kb, Duration::from_secs(10));
    assert!(ev_kb_redo.bridge.failures.is_empty());
    assert_eq!(
        fs::read(&kb_src).expect("occupant still intact"),
        b"KB_OCCUPANT"
    );
    assert!(!kb_alt.exists());
    assert_eq!(fs::read(&kb_dst).expect("dst restored"), b"KB_MOVED");
    ops_kb.stop();

    // 4. Simulated Recycle Bin identities: all-skip, Keep Both, repeated recycle cycle with
    // distinct PIDLs, replacement irreversibility, and duplicate terminal notifications.
    let ops_sim = FileOperations::new();
    let doc_path = src_dir
        .join("recycled_doc.txt")
        .to_string_lossy()
        .into_owned();
    let doc_alt = src_dir
        .join("recycled_doc (2).txt")
        .to_string_lossy()
        .into_owned();
    let pidl_v1 = vec![0x14, 0x00, 0xAA, 0x01, 0x00, 0x00];
    let pidl_v2 = vec![0x14, 0x00, 0xBB, 0x02, 0x00, 0x00];

    let make_event = |kind: BridgeFileOpEventKind,
                      op: BridgeFileOpKind,
                      token: u64,
                      rev: Option<ReversibleOperation>,
                      outcomes: Vec<HistoryRootOutcome>| {
        FileOpPostedEvent {
            operation_id: 0,
            bridge: BridgeFileOpEvent {
                kind,
                operation: op,
                current_item: String::new(),
                completed: 1,
                total: 1,
                percent: 100,
                skipped: 0,
                failures: Vec::new(),
                affected_paths: Vec::new(),
                created_paths: Vec::new(),
                clears_cut_clipboard: false,
                cut_clipboard_sequence: 0,
                undo_token: token,
                destination_directory: String::new(),
                preserve_prior_failures: false,
            },
            reversible_operation: rev,
            history_outcomes: outcomes,
        }
    };

    // Initial recycle delete with PIDL v1.
    ops_sim.record_completed_event(&make_event(
        BridgeFileOpEventKind::Completed,
        BridgeFileOpKind::Delete,
        0,
        Some(ReversibleOperation {
            kind: ReversibleOperationKind::RecycleDelete,
            paths: vec![ReversiblePath {
                original_path: doc_path.clone(),
                resulting_path: String::new(),
                shell_item_id: pidl_v1.clone(),
            }],
        }),
        Vec::new(),
    ));
    assert!(ops_sim.can_undo());
    assert!(!ops_sim.can_redo());

    // Undo (Restore) -> all skipped -> undo stays, redo empty.
    assert!(ops_sim.execute_undo());
    // Token 1 was allocated; verify non-terminal Progress does NOT consume it.
    let prog_res = ops_sim.record_completed_event(&make_event(
        BridgeFileOpEventKind::Progress,
        BridgeFileOpKind::Restore,
        1,
        None,
        Vec::new(),
    ));
    assert!(!prog_res.consumed);
    let skip_res = ops_sim.record_completed_event(&make_event(
        BridgeFileOpEventKind::Completed,
        BridgeFileOpKind::Restore,
        1,
        None,
        vec![HistoryRootOutcome {
            root_index: 0,
            outcome: HistoryItemOutcome::Retryable,
        }],
    ));
    assert!(skip_res.consumed);
    assert!(ops_sim.can_undo());
    assert!(!ops_sim.can_redo());

    // Undo (Restore) with Keep Both -> restores to `recycled_doc (2).txt`.
    assert!(ops_sim.execute_undo());
    let kb_restore_res = ops_sim.record_completed_event(&make_event(
        BridgeFileOpEventKind::Completed,
        BridgeFileOpKind::Restore,
        2,
        None,
        vec![HistoryRootOutcome {
            root_index: 0,
            outcome: HistoryItemOutcome::Committed {
                resulting_path: doc_alt.clone(),
                shell_item_id: Vec::new(),
                replaced_existing: false,
            },
        }],
    ));
    assert!(kb_restore_res.consumed);
    assert!(!ops_sim.can_undo());
    assert!(ops_sim.can_redo());
    assert_eq!(
        ops_sim.redo_history_snapshot().peek().unwrap().paths[0].original_path,
        doc_alt
    );

    // Redo (Recycle Delete of `recycled_doc (2).txt`) produces distinct PIDL v2.
    assert!(ops_sim.execute_redo());
    let redo_del_res = ops_sim.record_completed_event(&make_event(
        BridgeFileOpEventKind::Completed,
        BridgeFileOpKind::Delete,
        3,
        None,
        vec![HistoryRootOutcome {
            root_index: 0,
            outcome: HistoryItemOutcome::Committed {
                resulting_path: String::new(),
                shell_item_id: pidl_v2.clone(),
                replaced_existing: false,
            },
        }],
    ));
    assert!(redo_del_res.consumed);
    assert!(ops_sim.can_undo());
    assert!(!ops_sim.can_redo());
    let refreshed_undo = ops_sim.undo_history_snapshot().peek().cloned().unwrap();
    assert_eq!(refreshed_undo.paths[0].original_path, doc_alt);
    assert_eq!(refreshed_undo.paths[0].shell_item_id, pidl_v2);

    // Undo (Restore) with Replace -> irreversible; omitted from both stacks & surfaced in caption.
    assert!(ops_sim.execute_undo());
    let rep_ev = make_event(
        BridgeFileOpEventKind::Completed,
        BridgeFileOpKind::Restore,
        4,
        None,
        vec![HistoryRootOutcome {
            root_index: 0,
            outcome: HistoryItemOutcome::Committed {
                resulting_path: doc_alt.clone(),
                shell_item_id: Vec::new(),
                replaced_existing: true,
            },
        }],
    );
    let rep_res = ops_sim.record_completed_event(&rep_ev);
    assert!(rep_res.consumed);
    assert_eq!(rep_res.irreversible_count, 1);
    assert!(!ops_sim.can_undo());
    assert!(!ops_sim.can_redo());
    let status = format_file_op_terminal_status(&rep_ev.bridge, &rep_res);
    assert!(status.contains("cannot be reversed"), "status={status}");
}

#[test]
fn sta_long_path_fallback_replacement_named_streams_and_history_integrity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src_dir = dir.path().join("s".repeat(120)).join("r".repeat(120));
    let dst_dir = dir.path().join("d".repeat(120)).join("t".repeat(120));
    let ext_src_dir = extended_length_path(&src_dir.to_string_lossy());
    let ext_dst_dir = extended_length_path(&dst_dir.to_string_lossy());
    fs::create_dir_all(&ext_src_dir).expect("mkdir long src");
    fs::create_dir_all(&ext_dst_dir).expect("mkdir long dst");

    let count_fallback_stage_files = |dir_ext: &str| -> usize {
        fs::read_dir(dir_ext)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".ff_stage_"))
            .count()
    };

    // 1. Long-path Copy with ConflictChoice::Replace over a read-only sentinel succeeds via
    //    staged replacement, preserves new payload, and leaves zero `.ff_stage_*` residue.
    let rep_src = src_dir.join("sentinel.txt");
    let rep_dst = dst_dir.join("sentinel.txt");
    let ext_rep_src = extended_length_path(&rep_src.to_string_lossy());
    let ext_rep_dst = extended_length_path(&rep_dst.to_string_lossy());
    fs::write(&ext_rep_src, b"REPLACED_LONG_PAYLOAD").expect("write rep_src");
    fs::write(&ext_rep_dst, b"OLD_READONLY_SENTINEL").expect("write rep_dst");
    let ext_rep_dst_w = to_wide_null(&ext_rep_dst);
    // SAFETY: Marking long-path sentinel read-only.
    unsafe {
        SetFileAttributesW(PCWSTR(ext_rep_dst_w.as_ptr()), FILE_ATTRIBUTE_READONLY)
            .expect("set readonly");
    }

    let host_rep = TestHostWindow::new(ConflictChoice::Replace);
    let ops_rep = FileOperations::new();
    assert!(ops_rep.start(host_rep.bridge_hwnd()));

    ops_rep.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Copy,
        sources: vec![rep_src.to_string_lossy().into_owned()],
        destination: dst_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_rep = host_rep.wait_for_file_op_terminal(&ops_rep, Duration::from_secs(10));
    assert!(
        ev_rep.bridge.failures.is_empty(),
        "long-path staged replacement failed: {:?}",
        ev_rep.bridge.failures
    );
    assert_eq!(
        fs::read(&ext_rep_dst).expect("read replaced sentinel"),
        b"REPLACED_LONG_PAYLOAD"
    );
    assert_eq!(count_fallback_stage_files(&ext_dst_dir), 0);
    // Copy never records undo history.
    assert!(!ops_rep.can_undo());

    // 2. Long-path Copy with ConflictChoice::Cancel leaves read-only sentinel completely intact.
    // SAFETY: Re-marking destination read-only to verify cancel leaves it untouched.
    unsafe {
        SetFileAttributesW(PCWSTR(ext_rep_dst_w.as_ptr()), FILE_ATTRIBUTE_READONLY)
            .expect("re-set readonly");
    }
    fs::write(&ext_rep_src, b"SHOULD_NOT_OVERWRITE").expect("update rep_src");
    let host_cancel = TestHostWindow::new(ConflictChoice::Cancel);
    let ops_cancel = FileOperations::new();
    assert!(ops_cancel.start(host_cancel.bridge_hwnd()));
    ops_cancel.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Copy,
        sources: vec![rep_src.to_string_lossy().into_owned()],
        destination: dst_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: false,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_cancel = host_cancel.wait_for_file_op_terminal(&ops_cancel, Duration::from_secs(10));
    assert_eq!(ev_cancel.bridge.kind, BridgeFileOpEventKind::Cancelled);
    assert_eq!(
        fs::read(&ext_rep_dst).expect("sentinel intact after cancel"),
        b"REPLACED_LONG_PAYLOAD"
    );
    // SAFETY: Verifying read-only bit survived cancel untouched.
    let ro_attrs = unsafe { GetFileAttributesW(PCWSTR(ext_rep_dst_w.as_ptr())) };
    assert_ne!(ro_attrs & FILE_ATTRIBUTE_READONLY.0, 0);
    assert_eq!(count_fallback_stage_files(&ext_dst_dir), 0);
    ops_cancel.stop();

    // Clear RO before tempdir drop.
    // SAFETY: Clearing read-only on temp file.
    unsafe {
        let _ = SetFileAttributesW(PCWSTR(ext_rep_dst_w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
    }

    // 3. Long-path multi-stream file (0-byte primary + nonempty named streams): Copy preserves
    //    all streams while keeping source; Move + Undo preserves all streams in both directions.
    let ads_src = src_dir.join("ads_only.txt");
    let ads_dst = dst_dir.join("ads_only.txt");
    let ext_ads_src = extended_length_path(&ads_src.to_string_lossy());
    let ext_ads_dst = extended_length_path(&ads_dst.to_string_lossy());
    fs::write(&ext_ads_src, b"").expect("write 0-byte primary");
    fs::write(format!(r"{ext_ads_src}:secret:$DATA"), b"ADS_SECRET_LONG").expect("write secret");
    fs::write(format!(r"{ext_ads_src}:tag:$DATA"), b"TAG_42").expect("write tag");

    ops_rep.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Copy,
        sources: vec![ads_src.to_string_lossy().into_owned()],
        destination: dst_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: false,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_ads_copy = host_rep.wait_for_file_op_terminal(&ops_rep, Duration::from_secs(10));
    assert!(
        ev_ads_copy.bridge.failures.is_empty(),
        "ADS long copy failed: {:?}",
        ev_ads_copy.bridge.failures
    );
    assert_eq!(fs::read(&ext_ads_dst).expect("dst primary"), b"");
    assert_eq!(
        fs::read(format!(r"{ext_ads_dst}:secret:$DATA")).expect("dst secret"),
        b"ADS_SECRET_LONG"
    );
    assert_eq!(
        fs::read(format!(r"{ext_ads_dst}:tag:$DATA")).expect("dst tag"),
        b"TAG_42"
    );
    assert!(Path::new(&ext_ads_src).exists());

    // Remove copied destination, then run Move with history + Undo.
    fs::remove_file(&ext_ads_dst).expect("remove copied ads_dst");
    ops_rep.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Move,
        sources: vec![ads_src.to_string_lossy().into_owned()],
        destination: dst_dir.to_string_lossy().into_owned(),
        new_name: String::new(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_ads_move = host_rep.wait_for_file_op_terminal(&ops_rep, Duration::from_secs(10));
    assert!(
        ev_ads_move.bridge.failures.is_empty(),
        "ADS long move failed: {:?}",
        ev_ads_move.bridge.failures
    );
    assert!(!Path::new(&ext_ads_src).exists());
    assert_eq!(
        fs::read(format!(r"{ext_ads_dst}:secret:$DATA")).expect("moved secret"),
        b"ADS_SECRET_LONG"
    );
    assert!(ops_rep.can_undo());

    assert!(ops_rep.execute_undo());
    let ev_ads_undo = host_rep.wait_for_file_op_terminal(&ops_rep, Duration::from_secs(10));
    assert!(
        ev_ads_undo.bridge.failures.is_empty(),
        "ADS long move undo failed: {:?}",
        ev_ads_undo.bridge.failures
    );
    assert!(!Path::new(&ext_ads_dst).exists());
    assert_eq!(fs::read(&ext_ads_src).expect("restored primary"), b"");
    assert_eq!(
        fs::read(format!(r"{ext_ads_src}:secret:$DATA")).expect("restored secret"),
        b"ADS_SECRET_LONG"
    );
    assert_eq!(
        fs::read(format!(r"{ext_ads_src}:tag:$DATA")).expect("restored tag"),
        b"TAG_42"
    );
    assert_eq!(count_fallback_stage_files(&ext_src_dir), 0);
    assert_eq!(count_fallback_stage_files(&ext_dst_dir), 0);
    ops_rep.stop();
}

struct GateSlowProvider {
    slow_tag: String,
    started_tx: crossbeam_channel::Sender<String>,
    release_rx: Mutex<crossbeam_channel::Receiver<()>>,
    calls: Arc<std::sync::atomic::AtomicU64>,
    per_call_sleep: Duration,
    ignore_cancel_on_slow: bool,
}

impl PreviewProvider for GateSlowProvider {
    fn check_priority(
        &self,
        desc: &BridgePreviewDescriptor,
        _cancelled: &AtomicBool,
    ) -> MatchResult {
        if desc.path.is_empty() {
            MatchResult::NoMatch
        } else {
            MatchResult::ExtensionMatch
        }
    }

    fn create_preview(
        &self,
        desc: &BridgePreviewDescriptor,
        cancelled: &AtomicBool,
    ) -> PreviewResult {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let _ = self.started_tx.send(desc.path.clone());
        if !self.slow_tag.is_empty() && desc.path.contains(&self.slow_tag) {
            let rx = self.release_rx.lock();
            let _ = rx.recv_timeout(Duration::from_secs(5));
            if !self.ignore_cancel_on_slow && cancelled.load(Ordering::Acquire) {
                return PreviewResult::default();
            }
        } else if !self.per_call_sleep.is_zero() {
            let step = Duration::from_millis(2);
            let deadline = Instant::now() + self.per_call_sleep;
            while Instant::now() < deadline {
                if cancelled.load(Ordering::Acquire) {
                    return PreviewResult::default();
                }
                std::thread::sleep(step);
            }
        }
        PreviewResult {
            kind: PreviewKind::Text,
            state: PreviewState::Ready,
            text: format!("PREVIEW_FOR:{}", desc.path),
            pixels: vec![0xAB; 4096],
            width: 0,
            height: 0,
            source_width: 0,
            source_height: 0,
            truncated: false,
            is_archive_listing: false,
        }
    }
}

fn pump_thread_messages_brief() {
    let mut msg = MSG::default();
    // SAFETY: Pumping all queued messages on the current test thread.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        pump_thread_messages_brief();
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    pump_thread_messages_brief();
    pred()
}

struct StubSettingsVolumeBridge {
    records: Vec<BridgeVolumeStatusRecord>,
    sent_tx: crossbeam_channel::Sender<()>,
}

impl EngineControlBridge for StubSettingsVolumeBridge {
    fn connection_state(&self) -> BridgeConnectionState {
        BridgeConnectionState::Connected
    }
    fn is_privileged_path_active(&self) -> bool {
        false
    }
    fn reload_indexing_config(&self) {}
    fn set_indexing_paused(&self, _scope: u8, _paused: bool) {}
    fn request_volume_status(
        &self,
        callback: Box<dyn FnOnce(Vec<BridgeVolumeStatusRecord>) + Send>,
    ) {
        let records = self.records.clone();
        let tx = self.sent_tx.clone();
        std::thread::spawn(move || {
            callback(records);
            let _ = tx.send(());
        });
    }
    fn request_unavailable_volumes(
        &self,
        _callback: Box<dyn FnOnce(Vec<BridgeUnavailableVolume>) + Send>,
    ) {
    }
    fn forget_unavailable_volume(
        &self,
        _volume_row_id: i64,
        _callback: Box<dyn FnOnce(BridgeForgetVolumeResult) + Send>,
    ) {
    }
    fn request_directory(&self, _path: &str) {}
    fn release_directory_watches(&self, _paths: &[String], _timeout_ms: u32) -> u32 {
        0
    }
}

#[test]
fn quick_look_lifetime_reopen_targets_and_coalesced_burst_h4_h7() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_SPACE};
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, SendMessageW, WM_CLOSE, WM_KEYDOWN,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let slow_a = dir.path().join("slow_a.txt");
    let fast_b = dir.path().join("fast_b.txt");
    let big_c = dir.path().join("oversized_c.txt");
    let cloud_d = dir.path().join("cloud_d.txt");
    let folder_e = dir.path().join("folder_e");
    fs::write(&slow_a, "slow_a_body").expect("write a");
    fs::write(&fast_b, "fast_b_body").expect("write b");
    fs::write(&big_c, vec![b'Z'; 4096]).expect("write big");
    fs::write(&cloud_d, b"MUST_NEVER_BE_READ").expect("write cloud");
    fs::create_dir_all(&folder_e).expect("mkdir folder");

    let cloud_w = to_wide_null(&cloud_d.to_string_lossy());
    // SAFETY: Marking temp file offline to verify no hydration/provider invocation.
    unsafe {
        SetFileAttributesW(
            PCWSTR(cloud_w.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_OFFLINE),
        )
        .expect("set offline");
    }

    let slow_a_str = slow_a.to_string_lossy().into_owned();
    let fast_b_str = fast_b.to_string_lossy().into_owned();
    let big_c_str = big_c.to_string_lossy().into_owned();
    let cloud_d_str = cloud_d.to_string_lossy().into_owned();
    let folder_e_str = folder_e.to_string_lossy().into_owned();

    // 1. H4: Reopen Quick Look after EVERY destruction route (Escape, Space, WM_CLOSE,
    // DestroyWindow, close()) while slow_a is actively decoding; force slow_a to finish LAST.
    enum CloseRoute {
        Escape,
        Space,
        WmClose,
        DirectDestroy,
        ExplicitClose,
    }
    let mut ql = QuickLookWindow::new();
    for route in [
        CloseRoute::Escape,
        CloseRoute::Space,
        CloseRoute::WmClose,
        CloseRoute::DirectDestroy,
        CloseRoute::ExplicitClose,
    ] {
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let calls_ref = Arc::clone(&calls);

        ql.set_preview_controller_factory(Some(Arc::new(move |slot| {
            let provider = GateSlowProvider {
                slow_tag: "slow_a.txt".to_owned(),
                started_tx: started_tx.clone(),
                release_rx: Mutex::new(release_rx.clone()),
                calls: Arc::clone(&calls_ref),
                per_call_sleep: Duration::ZERO,
                ignore_cancel_on_slow: true,
            };
            PreviewController::with_providers_and_slot(
                vec![Box::new(provider)],
                slot,
                Duration::from_millis(1),
            )
        })));

        assert!(ql.show(
            HWND::default(),
            vec![slow_a_str.clone(), fast_b_str.clone()],
            0,
            true,
            1024,
        ));
        let gen1 = ql.window_generation();
        let slot1 = ql.delivery_slot();
        let started = started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("slow_a worker started");
        assert!(started.contains("slow_a.txt"));

        // Destroy Quick Look while slow_a is still blocked on the barrier.
        let t_close = Instant::now();
        let hwnd1 = ql.hwnd();
        match route {
            CloseRoute::Escape => {
                // SAFETY: Sending synthetic Escape keydown to live Quick Look HWND.
                unsafe {
                    let _ = SendMessageW(
                        hwnd1,
                        WM_KEYDOWN,
                        Some(WPARAM(usize::from(VK_ESCAPE.0))),
                        Some(LPARAM(0)),
                    );
                }
            }
            CloseRoute::Space => {
                // SAFETY: Sending synthetic Space keydown to live Quick Look HWND.
                unsafe {
                    let _ = SendMessageW(
                        hwnd1,
                        WM_KEYDOWN,
                        Some(WPARAM(usize::from(VK_SPACE.0))),
                        Some(LPARAM(0)),
                    );
                }
            }
            CloseRoute::WmClose => {
                // SAFETY: Sending synthetic WM_CLOSE to live Quick Look HWND.
                unsafe {
                    let _ = SendMessageW(hwnd1, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
                }
            }
            CloseRoute::DirectDestroy => {
                // SAFETY: Directly destroying live Quick Look HWND.
                unsafe {
                    let _ = DestroyWindow(hwnd1);
                }
            }
            CloseRoute::ExplicitClose => ql.close(),
        }
        pump_thread_messages_brief();
        assert!(
            t_close.elapsed() < Duration::from_millis(250),
            "Destroy must not block UI thread on stuck provider"
        );
        // Every close route must immediately retire slot, controller, pixels, and siblings.
        assert!(slot1.is_closed());
        assert!(!ql.has_active_controller());
        assert_eq!(ql.retained_sibling_count(), 0);
        assert_eq!(ql.retained_preview_bytes(), 0);

        // Immediately reopen on fast_b BEFORE slow_a finishes.
        assert!(ql.show(HWND::default(), vec![fast_b_str.clone()], 0, true, 1024,));
        assert!(ql.window_generation() > gen1);
        assert!(
            wait_until(Duration::from_secs(2), || {
                !ql.is_loading() && ql.preview_text().contains("fast_b.txt")
            }),
            "Reopened Quick Look must receive fast_b preview"
        );

        // Now force slow_a from the retired generation to finish LAST.
        let _ = release_tx.send(());
        std::thread::sleep(Duration::from_millis(25));
        pump_thread_messages_brief();
        assert!(
            ql.preview_text().contains("fast_b.txt"),
            "Retired slow_a must never overwrite reopened window (got {})",
            ql.preview_text()
        );
        assert_eq!(slot1.metrics().current_pending_bytes, 0);
        ql.close();
    }

    // 2. H5: Slow A followed by oversized B, cloud placeholder C, directory D, and missing target.
    {
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let provider_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let calls_ref = Arc::clone(&provider_calls);

        let mut ql_h5 = QuickLookWindow::new();
        ql_h5.set_preview_controller_factory(Some(Arc::new(move |slot| {
            let provider = GateSlowProvider {
                slow_tag: "slow_a.txt".to_owned(),
                started_tx: started_tx.clone(),
                release_rx: Mutex::new(release_rx.clone()),
                calls: Arc::clone(&calls_ref),
                per_call_sleep: Duration::ZERO,
                ignore_cancel_on_slow: true,
            };
            PreviewController::with_providers_and_slot(
                vec![Box::new(provider)],
                slot,
                Duration::from_millis(1),
            )
        })));

        let entries = vec![
            QuickLookSiblingEntry {
                path: slow_a_str.clone(),
                size_bytes: 11,
                attributes: 0,
                is_directory: false,
                metadata_known: true,
            },
            QuickLookSiblingEntry {
                path: big_c_str.clone(),
                size_bytes: 4096,
                attributes: 0,
                is_directory: false,
                metadata_known: true,
            },
            QuickLookSiblingEntry {
                path: cloud_d_str.clone(),
                size_bytes: 18,
                attributes: FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
                is_directory: false,
                metadata_known: true,
            },
            QuickLookSiblingEntry {
                path: folder_e_str.clone(),
                size_bytes: 0,
                attributes: 0,
                is_directory: true,
                metadata_known: true,
            },
        ];

        assert!(ql_h5.show_entries(HWND::default(), entries, 0, true, 1024));
        let _ = started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("slow_a started");
        let calls_before_early_exits = provider_calls.load(Ordering::Relaxed);

        // Switch to oversized B (early rejection) and force slow_a to complete LAST.
        ql_h5.step_file(1);
        assert_eq!(ql_h5.preview_state(), BridgePreviewState::TooLarge);
        let _ = release_tx.send(());
        std::thread::sleep(Duration::from_millis(30));
        pump_thread_messages_brief();
        assert_eq!(
            ql_h5.preview_state(),
            BridgePreviewState::TooLarge,
            "Late slow_a must never overwrite oversized B"
        );
        assert!(ql_h5.preview_text().is_empty());

        // Step to cloud placeholder C -> CloudPlaceholder with zero provider invocation.
        ql_h5.step_file(1);
        assert_eq!(ql_h5.preview_state(), BridgePreviewState::CloudPlaceholder);
        // Step to directory D -> Unsupported with zero provider invocation.
        ql_h5.step_file(1);
        assert_eq!(ql_h5.preview_state(), BridgePreviewState::Unsupported);
        assert_eq!(
            provider_calls.load(Ordering::Relaxed),
            calls_before_early_exits,
            "Early rejections (oversized, cloud placeholder, folder) must not invoke providers"
        );
        ql_h5.close();

        // Off-UI disk cloud-placeholder & size check when metadata_known == false (H7):
        let mut ql_disk = QuickLookWindow::new();
        let disk_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let disk_calls_ref = Arc::clone(&disk_calls);
        let (st_tx, _st_rx) = crossbeam_channel::unbounded();
        let (_rl_tx, rl_rx) = crossbeam_channel::unbounded();
        ql_disk.set_preview_controller_factory(Some(Arc::new(move |slot| {
            let provider = GateSlowProvider {
                slow_tag: String::new(),
                started_tx: st_tx.clone(),
                release_rx: Mutex::new(rl_rx.clone()),
                calls: Arc::clone(&disk_calls_ref),
                per_call_sleep: Duration::ZERO,
                ignore_cancel_on_slow: false,
            };
            PreviewController::with_providers_and_slot(
                vec![Box::new(provider)],
                slot,
                Duration::from_millis(1),
            )
        })));
        assert!(ql_disk.show(
            HWND::default(),
            vec![cloud_d_str.clone(), big_c_str.clone()],
            0,
            true,
            1024,
        ));
        assert!(wait_until(Duration::from_secs(2), || !ql_disk.is_loading()));
        assert_eq!(
            ql_disk.preview_state(),
            BridgePreviewState::CloudPlaceholder
        );
        ql_disk.step_file(1);
        assert!(wait_until(Duration::from_secs(2), || !ql_disk.is_loading()));
        assert_eq!(ql_disk.preview_state(), BridgePreviewState::TooLarge);
        assert_eq!(
            disk_calls.load(Ordering::Relaxed),
            0,
            "Off-UI metadata precheck must block cloud placeholder and oversized items before providers"
        );
        ql_disk.close();

        // Missing explicit target never falls back to sibling 0 (H5).
        let sibling_items = vec![
            ExplorerFileItem {
                name: "first.txt".to_owned(),
                full_path: fast_b_str.clone(),
                size_bytes: 11,
                ..Default::default()
            },
            ExplorerFileItem {
                name: "second.txt".to_owned(),
                full_path: slow_a_str.clone(),
                size_bytes: 11,
                ..Default::default()
            },
        ];
        let missing_path = dir.path().join("deleted_target.txt");
        let missing_str = missing_path.to_string_lossy().into_owned();
        let resolved = resolve_quick_look_target(&sibling_items, &missing_str);
        assert_eq!(
            resolved,
            QuickLookTargetResolution::ExplicitStandalone(QuickLookSiblingEntry {
                path: missing_str.clone(),
                size_bytes: 0,
                attributes: 0,
                is_directory: false,
                metadata_known: false,
            })
        );
        assert_eq!(
            resolve_quick_look_target(&sibling_items, ""),
            QuickLookTargetResolution::Empty
        );
    }

    // 3. H6: Pause delivery AFTER successful PostMessageW and destroy receiver BEFORE dispatch
    // for BOTH QuickLook preview and Settings volume status.
    {
        let mut ql_h6 = QuickLookWindow::new();
        let (post_hit_tx, post_hit_rx) = crossbeam_channel::unbounded();
        let (resume_tx, resume_rx) = crossbeam_channel::unbounded();
        ql_h6.set_preview_controller_factory(Some(Arc::new(move |slot| {
            let p_tx = post_hit_tx.clone();
            let r_rx = resume_rx.clone();
            slot.set_post_wake_hook(Some(Arc::new(move |_req_id| {
                let _ = p_tx.send(());
                let _ = r_rx.recv_timeout(Duration::from_secs(2));
            })));
            PreviewController::with_delivery_slot(slot)
        })));
        assert!(ql_h6.show(HWND::default(), vec![fast_b_str.clone()], 0, true, 1024));
        let slot_h6 = ql_h6.delivery_slot();
        post_hit_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("preview PostMessageW succeeded");
        // Destroy Quick Look BEFORE pumping K_MSG_PREVIEW_READY.
        ql_h6.close();
        let _ = resume_tx.send(());
        pump_thread_messages_brief();

        let pm = slot_h6.metrics();
        assert_eq!(pm.published, 1);
        assert_eq!(pm.delivered, 0);
        assert_eq!(pm.dropped_on_close, 1);
        assert_eq!(pm.current_pending_bytes, 0);

        // Settings dialog volume status: pause after PostMessageW, destroy before dispatch.
        let mut settings = SettingsDialog::new(BridgeHwnd(0));
        let vs_slot = settings.volume_status_delivery_slot();
        let (vs_post_tx, vs_post_rx) = crossbeam_channel::unbounded();
        let (vs_resume_tx, vs_resume_rx) = crossbeam_channel::unbounded();
        let (vs_done_tx, vs_done_rx) = crossbeam_channel::unbounded();
        vs_slot.set_post_wake_hook(Some(Arc::new(move |_gen| {
            let _ = vs_post_tx.send(());
            let _ = vs_resume_rx.recv_timeout(Duration::from_secs(2));
        })));
        settings.show();
        settings.set_engine_bridge(Some(Arc::new(StubSettingsVolumeBridge {
            records: vec![BridgeVolumeStatusRecord {
                drive_letter: b'C',
                condition_flags: 0,
                entry_count: 100,
                last_usn: 42,
                is_paused: false,
                is_scanning: false,
                last_error: 0,
            }],
            sent_tx: vs_done_tx,
        })));
        vs_post_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("settings volume status PostMessageW succeeded");
        // Destroy SettingsDialog BEFORE pumping K_WM_VOLUME_STATUS_READY.
        drop(settings);
        let _ = vs_resume_tx.send(());
        let _ = vs_done_rx.recv_timeout(Duration::from_secs(2));
        pump_thread_messages_brief();

        let vm = vs_slot.metrics();
        assert_eq!(vm.published, 1);
        assert_eq!(vm.delivered, 0);
        assert_eq!(vm.dropped_on_close, 1);
        assert!(!vm.has_pending);
    }

    // 4. H7: Rapid burst of 40 expensive items coalesces before decoding and settles quickly;
    // shared sibling view packs 2000 items compactly and drops cleanly on close.
    {
        let burst_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let burst_calls_ref = Arc::clone(&burst_calls);
        let (st_tx, _st_rx) = crossbeam_channel::unbounded();
        let (_rl_tx, rl_rx) = crossbeam_channel::unbounded();

        let mut ql_h7 = QuickLookWindow::new();
        ql_h7.set_preview_controller_factory(Some(Arc::new(move |slot| {
            let provider = GateSlowProvider {
                slow_tag: String::new(),
                started_tx: st_tx.clone(),
                release_rx: Mutex::new(rl_rx.clone()),
                calls: Arc::clone(&burst_calls_ref),
                per_call_sleep: Duration::from_millis(60),
                ignore_cancel_on_slow: false,
            };
            PreviewController::with_providers_and_slot(
                vec![Box::new(provider)],
                slot,
                Duration::from_millis(16),
            )
        })));

        let mut many_items = Vec::with_capacity(2000);
        for i in 0..2000 {
            let p = dir.path().join(format!("burst_{i:04}.txt"));
            many_items.push(ExplorerFileItem {
                name: format!("burst_{i:04}.txt"),
                full_path: p.to_string_lossy().into_owned(),
                size_bytes: 64,
                ..Default::default()
            });
        }
        let shared = Arc::new(QuickLookSiblingView::from_explorer_items(&many_items));
        assert_eq!(shared.len(), 2000);

        let t_burst = Instant::now();
        assert!(ql_h7.show_shared(HWND::default(), Arc::clone(&shared), 0, true, 1024 * 1024));
        for _ in 0..39 {
            ql_h7.step_file(1);
        }
        let nav_ui_ms = t_burst.elapsed().as_millis();
        assert!(
            wait_until(Duration::from_secs(2), || {
                !ql_h7.is_loading() && ql_h7.preview_text().contains("burst_0039.txt")
            }),
            "Final burst target burst_0039.txt must settle promptly"
        );
        let total_settle_ms = t_burst.elapsed().as_millis();
        let invocations = burst_calls.load(Ordering::Relaxed);
        let slot_metrics = ql_h7.delivery_metrics();
        eprintln!(
            "AFTER_H7_burst_40: nav_ui_ms={nav_ui_ms} total_settle_ms={total_settle_ms} provider_invocations={invocations} peak_pending_bytes={} shared_view_bytes={}",
            slot_metrics.peak_pending_bytes,
            shared.retained_bytes()
        );
        assert!(
            invocations <= 2,
            "Pre-decode coalescing must avoid obsolete decodes (got {invocations} invocations for 40 items)"
        );
        assert!(
            total_settle_ms < 600,
            "Burst of 40x60ms files must settle well below sequential cost (got {total_settle_ms}ms)"
        );
        assert!(slot_metrics.peak_pending_bytes <= 8192);
        ql_h7.close();
        assert_eq!(ql_h7.retained_sibling_count(), 0);
        assert_eq!(ql_h7.retained_preview_bytes(), 0);
    }

    // Clean up offline attribute before tempdir drop.
    // SAFETY: `cloud_w` is NUL-terminated UTF-16 path.
    unsafe {
        let _ = SetFileAttributesW(PCWSTR(cloud_w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
    }
}

#[test]
fn sta_file_operations_o1_o2_worker_failures_wake_recovery_and_duplicate_delivery() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. O1: COM initialization failure before & after enqueue settles explicitly with 0 stranded state.
    let host_fail = TestHostWindow::new(ConflictChoice::Cancel);
    let ops_fail = FileOperations::new();
    ops_fail.set_test_hooks(FileOpsTestHooks {
        com_init_error: Some(E_FAIL.0),
        ..Default::default()
    });
    let pre_file = dir.path().join("pre_com_fail.txt");
    fs::write(&pre_file, b"PRE_COM_SENTINEL").expect("write pre_file");
    ops_fail.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Rename,
        sources: vec![pre_file.to_string_lossy().into_owned()],
        destination: String::new(),
        new_name: "never_created_1.txt".to_owned(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    assert!(
        !ops_fail.start(host_fail.bridge_hwnd()),
        "start() must fail explicitly on COM STA init failure"
    );
    let ev_pre = host_fail.wait_for_file_op_terminal(&ops_fail, Duration::from_secs(5));
    assert!(!ev_pre.bridge.failures.is_empty());
    assert_eq!(ev_pre.bridge.failures[0].hresult, E_FAIL.0);
    assert!(!ops_fail.has_outstanding_work());
    assert_eq!(ops_fail.pending_history_token_count(), 0);
    assert!(pre_file.is_file());

    // Enqueue AFTER failed startup also settles immediately without stranding work.
    ops_fail.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Rename,
        sources: vec![pre_file.to_string_lossy().into_owned()],
        destination: String::new(),
        new_name: "never_created_2.txt".to_owned(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });
    let ev_post = host_fail.wait_for_file_op_terminal(&ops_fail, Duration::from_secs(5));
    assert!(!ev_post.bridge.failures.is_empty());
    assert_eq!(ev_post.bridge.failures[0].hresult, E_FAIL.0);
    assert!(!ops_fail.has_outstanding_work());
    assert_eq!(ops_fail.pending_history_token_count(), 0);
    assert!(pre_file.is_file());

    // 2. O1 + O2: Failed worker wakes (PostThreadMessageW fails) + failed terminal posts
    //    (PostMessageW fails twice then succeeds) + duplicate delivery convergence.
    let host_ok = TestHostWindow::new(ConflictChoice::Cancel);
    let ops_ok = FileOperations::new();
    let wake_fails = Arc::new(AtomicU32::new(2));
    let terminal_fails = Arc::new(AtomicU32::new(2));
    ops_ok.set_test_hooks(FileOpsTestHooks {
        fail_worker_wakes: Some(Arc::clone(&wake_fails)),
        fail_terminal_posts: Some(Arc::clone(&terminal_fails)),
        ..Default::default()
    });
    assert!(ops_ok.start(host_ok.bridge_hwnd()));

    let src = dir.path().join("wake_recover_src.txt");
    let dst = dir.path().join("wake_recover_dst.txt");
    fs::write(&src, b"RECOVER_PAYLOAD").expect("write src");
    ops_ok.enqueue(BridgeFileOpRequest {
        kind: BridgeFileOpKind::Rename,
        sources: vec![src.to_string_lossy().into_owned()],
        destination: String::new(),
        new_name: "wake_recover_dst.txt".to_owned(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    });

    // Worker recovers from failed PostThreadMessageW via kernel wake event, executes rename ONCE,
    // retries failed terminal PostMessageW twice, and delivers the terminal outcome to UI.
    let ev_ren = host_ok.wait_for_file_op_terminal(&ops_ok, Duration::from_secs(10));
    assert!(
        ev_ren.bridge.failures.is_empty(),
        "rename failed: {:?}",
        ev_ren.bridge.failures
    );
    assert_eq!(wake_fails.load(Ordering::SeqCst), 1);
    assert_eq!(terminal_fails.load(Ordering::SeqCst), 0);
    assert!(!src.exists() && dst.is_file());
    assert_eq!(fs::read(&dst).expect("read dst"), b"RECOVER_PAYLOAD");
    assert!(!ops_ok.has_retained_progress());
    assert_eq!(ops_ok.pending_terminal_count(), 0);
    assert_eq!(ops_ok.undo_history_snapshot().len(), 1);
    assert!(!ops_ok.has_outstanding_work());

    // Duplicate delivery of the exact same terminal event is idempotent and never duplicates history
    // or re-executes filesystem mutations.
    ops_ok.record_completed_event(&ev_ren);
    ops_ok.record_completed_event(&ev_ren);
    assert_eq!(ops_ok.undo_history_snapshot().len(), 1);

    // Undo also recovers from failed worker wake + failed terminal post and advances redo ONCE.
    terminal_fails.store(2, Ordering::SeqCst);
    assert!(ops_ok.execute_undo());
    let ev_undo = host_ok.wait_for_file_op_terminal(&ops_ok, Duration::from_secs(10));
    assert!(
        ev_undo.bridge.failures.is_empty(),
        "undo failed: {:?}",
        ev_undo.bridge.failures
    );
    assert_eq!(wake_fails.load(Ordering::SeqCst), 0);
    assert_eq!(terminal_fails.load(Ordering::SeqCst), 0);
    assert!(src.is_file() && !dst.exists());
    assert_eq!(
        fs::read(&src).expect("read restored src"),
        b"RECOVER_PAYLOAD"
    );
    assert!(!ops_ok.can_undo());
    assert!(ops_ok.can_redo());
    assert_eq!(ops_ok.redo_history_snapshot().len(), 1);
    assert_eq!(ops_ok.pending_history_token_count(), 0);

    // Replaying undo terminal event twice has no effect.
    assert!(!ops_ok.record_completed_event(&ev_undo).consumed);
    assert!(!ops_ok.record_completed_event(&ev_undo).consumed);
    assert_eq!(ops_ok.redo_history_snapshot().len(), 1);

    ops_ok.stop();
}

#[test]
fn sta_batch_rename_o3_blocked_rollback_and_partial_commit_identity_reporting() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Blocked rollback: cancel after Phase 1 staging while a new sentinel occupies the
    //    original path. The sentinel must survive, the real file must remain recoverable at the
    //    reported `.ff_batch_*.tmp` path, and Undo retry MUST NOT target the occupant.
    let sub1 = dir.path().join("blocked_cancel");
    fs::create_dir_all(&sub1).expect("mkdir sub1");
    let a = sub1.join("a.txt");
    let b = sub1.join("b.txt");
    fs::write(&a, b"ORIGINAL_A").expect("write a");
    fs::write(&b, b"ORIGINAL_B").expect("write b");

    let host1 = TestHostWindow::new(ConflictChoice::Cancel);
    let ops1 = Arc::new(FileOperations::new());
    assert!(ops1.start(host1.bridge_hwnd()));

    // First do a clean swap `a <-> b` with history so we can test Undo rollback suppression!
    ops1.enqueue_batch_rename(
        vec![
            (a.to_string_lossy().into_owned(), "b.txt".to_owned()),
            (b.to_string_lossy().into_owned(), "a.txt".to_owned()),
        ],
        true,
        0,
    );
    let ev_swap = host1.wait_for_file_op_terminal(&ops1, Duration::from_secs(10));
    assert!(ev_swap.bridge.failures.is_empty());
    assert_eq!(fs::read(&a).expect("a swapped"), b"ORIGINAL_B");
    assert_eq!(fs::read(&b).expect("b swapped"), b"ORIGINAL_A");
    assert!(ops1.can_undo());

    // Now install a Phase 1 hook that creates a new external sentinel at `b.txt` (whose real
    // content `ORIGINAL_A` was just staged) and cancels the Undo operation!
    let ops1_for_hook = Arc::clone(&ops1);
    let captured_staging: Arc<Mutex<Vec<(String, String, String)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_staging);
    let b_for_hook = b.clone();
    ops1.set_test_hooks(FileOpsTestHooks {
        after_batch_rename_phase1: Some(Arc::new(move |triples| {
            *captured_clone.lock() = triples.to_vec();
            fs::write(&b_for_hook, b"NEW_EXTERNAL_OCCUPANT").expect("write occupant at b");
            ops1_for_hook.cancel_current();
        })),
        ..Default::default()
    });

    assert!(ops1.execute_undo());
    let ev_blocked = host1.wait_for_file_op_terminal(&ops1, Duration::from_secs(10));
    assert_eq!(ev_blocked.bridge.kind, BridgeFileOpEventKind::Cancelled);

    // Find the staging path that held `b.txt` (`ORIGINAL_A`).
    let staged_b = captured_staging
        .lock()
        .iter()
        .find(|(src, _, _)| src.ends_with("b.txt"))
        .map(|(_, stg, _)| stg.clone())
        .expect("b.txt was staged");

    // New occupant at `b.txt` survives untouched; `a.txt` was restored cleanly; original `b.txt`
    // (`ORIGINAL_A`) remains recoverable at the exact reported staging path!
    assert_eq!(
        fs::read(&b).expect("external occupant intact"),
        b"NEW_EXTERNAL_OCCUPANT"
    );
    assert_eq!(fs::read(&a).expect("a restored cleanly"), b"ORIGINAL_B");
    assert_eq!(
        fs::read(&staged_b).expect("staged original recoverable"),
        b"ORIGINAL_A"
    );
    assert!(
        ev_blocked
            .bridge
            .failures
            .iter()
            .any(|f| f.path == staged_b && f.cleanup_hresult < 0 && f.details.contains(&staged_b)),
        "failures must report actual recovery staging path and cleanup error: {:?}",
        ev_blocked.bridge.failures
    );

    // Undo stack MUST retain ONLY retryable `a.txt` (NOT `b.txt` which is now occupied by an
    // external writer!), preventing retry against the occupant!
    assert_eq!(ops1.pending_history_token_count(), 0);
    let remaining_undo = ops1.undo_history_snapshot();
    assert_eq!(remaining_undo.len(), 1);
    assert_eq!(remaining_undo.peek().unwrap().paths.len(), 1);
    assert!(
        remaining_undo.peek().unwrap().paths[0]
            .resulting_path
            .ends_with("a.txt"),
        "blocked b.txt must be excluded from retryable undo stack: {:?}",
        remaining_undo.peek().unwrap().paths
    );
    ops1.stop();

    // 2. Partial commit in Phase 2 of a cyclic rename (`x -> y`, `y -> z`, `z -> x`):
    //    After `x -> y` commits, an external writer occupies `z` (causing `y -> z` to fail) AND
    //    uncommitting `x -> y` is blocked (`ERROR_SHARING_VIOLATION`), so `x -> y` remains
    //    committed at `y` while `y`'s original remains recoverable at its `.ff_batch_*.tmp` path
    //    and `z` restores cleanly to `z`? Wait: `z` is occupied by external sentinel so `z` is
    //    also stranded at its staging path! Every reported committed & recoverable identity must
    //    agree 100% with the actual files on disk.
    let sub2 = dir.path().join("partial_cycle");
    fs::create_dir_all(&sub2).expect("mkdir sub2");
    let x = sub2.join("x.txt");
    let y = sub2.join("y.txt");
    let z = sub2.join("z.txt");
    fs::write(&x, b"PAYLOAD_X").expect("write x");
    fs::write(&y, b"PAYLOAD_Y").expect("write y");
    fs::write(&z, b"PAYLOAD_Z").expect("write z");

    let host2 = TestHostWindow::new(ConflictChoice::Cancel);
    let ops2 = FileOperations::new();
    assert!(ops2.start(host2.bridge_hwnd()));

    let staged_cycle: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let staged_cycle_clone = Arc::clone(&staged_cycle);
    let z_for_hook = z.clone();
    ops2.set_test_hooks(FileOpsTestHooks {
        after_batch_rename_phase1: Some(Arc::new(move |triples| {
            *staged_cycle_clone.lock() = triples.to_vec();
        })),
        after_batch_rename_phase2_commit: Some(Arc::new(move |idx, _src, _stg, _tgt| {
            if idx == 0 {
                // External writer creates a conflicting file at `z.txt`, causing step 1 (`y -> z`)
                // to fail AND blocking `z`'s rollback!
                fs::write(&z_for_hook, b"EXTERNAL_AT_Z").expect("write external z");
            }
        })),
        before_batch_rename_uncommit: Some(Arc::new(|idx, _tgt, _stg| {
            if idx == 0 {
                // Simulate external handle locking committed `y.txt` so uncommit fails.
                Some(E_FAIL.0)
            } else {
                None
            }
        })),
        ..Default::default()
    });

    ops2.enqueue_batch_rename(
        vec![
            (x.to_string_lossy().into_owned(), "y.txt".to_owned()),
            (y.to_string_lossy().into_owned(), "z.txt".to_owned()),
            (z.to_string_lossy().into_owned(), "x.txt".to_owned()),
        ],
        true,
        0,
    );
    let ev_partial = host2.wait_for_file_op_terminal(&ops2, Duration::from_secs(10));

    let triples = staged_cycle.lock().clone();
    let stg_y = triples[1].1.clone();
    let stg_z = triples[2].1.clone();

    // Actual files on disk:
    // - `y.txt` holds `PAYLOAD_X` (committed `x -> y`, uncommit blocked)
    // - `z.txt` holds `EXTERNAL_AT_Z` (external writer survived!)
    // - `stg_y` holds `PAYLOAD_Y` (blocked because `y.txt` is occupied by committed `x -> y`)
    // - `stg_z` holds `PAYLOAD_Z` (blocked because `z.txt` is occupied by external writer)
    assert_eq!(fs::read(&y).expect("y holds committed x"), b"PAYLOAD_X");
    assert_eq!(fs::read(&z).expect("z external occupant"), b"EXTERNAL_AT_Z");
    assert_eq!(fs::read(&stg_y).expect("stg_y holds y"), b"PAYLOAD_Y");
    assert_eq!(fs::read(&stg_z).expect("stg_z holds z"), b"PAYLOAD_Z");
    assert!(!x.exists());

    // Reported committed history agrees 100% with the single actually committed file (`x -> y`).
    assert_eq!(ev_partial.bridge.completed, 1);
    let undo_partial = ops2
        .undo_history_snapshot()
        .peek()
        .cloned()
        .expect("committed x->y recorded");
    assert_eq!(undo_partial.paths.len(), 1);
    assert_eq!(undo_partial.paths[0].original_path, x.to_string_lossy());
    assert_eq!(undo_partial.paths[0].resulting_path, y.to_string_lossy());

    // Both stranded files (`stg_y` and `stg_z`) are explicitly reported with recovery paths.
    assert!(
        ev_partial
            .bridge
            .failures
            .iter()
            .any(|f| f.path == stg_y && f.cleanup_hresult < 0),
        "stg_y missing from failures: {:?}",
        ev_partial.bridge.failures
    );
    assert!(
        ev_partial
            .bridge
            .failures
            .iter()
            .any(|f| f.path == stg_z && f.cleanup_hresult < 0),
        "stg_z missing from failures: {:?}",
        ev_partial.bridge.failures
    );

    ops2.stop();
}

fn make_test_hbitmap(px: i32) -> ff_ui_win32::guards::OwnedHbitmap {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS,
    };
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: px,
            biHeight: -px,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: Creating a 32bpp DIB section of dimensions `px x px` owned by `OwnedHbitmap`.
    let raw = unsafe {
        CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &raw mut bits, None, 0)
            .expect("CreateDIBSection")
    };
    ff_ui_win32::guards::OwnedHbitmap::from_raw(raw).expect("OwnedHbitmap")
}

fn make_test_hicon() -> ff_ui_win32::guards::OwnedHicon {
    use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};
    let color = make_test_hbitmap(16);
    let mask = make_test_hbitmap(16);
    let info = ICONINFO {
        fIcon: windows_core::BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask.as_raw(),
        hbmColor: color.as_raw(),
    };
    // SAFETY: Creating an independent `HICON` from temporary owned bitmaps.
    let raw = unsafe { CreateIconIndirect(&info).expect("CreateIconIndirect") };
    ff_ui_win32::guards::OwnedHicon::from_raw(raw).expect("OwnedHicon")
}

#[test]
fn shell_image_caches_bounded_churn_dedup_coalesce_replacement_and_placeholder_h1_h3() {
    use ff_ui_win32::d2d_renderer::D2DRenderer;
    use ff_ui_win32::guards::CoInitGuard;

    let _co = CoInitGuard::sta();

    // 1. H1: Scroll forward through hundreds of unique keys at multiple thumbnail sizes (64, 128,
    // 256, 512 px) while holding conversion; verify pending handles & bytes plateau within budget,
    // visible item still loads at capacity, and teardown releases every handle once.
    // (Process-wide GDI/USER handle plateau & recovery is asserted in the isolated
    // `window_shell_handle_stability` binary where sibling tests cannot pollute handle counts.)
    for size_px in [64u32, 128, 256, 512] {
        let budget = ThumbnailCacheBudget {
            max_queued: 64,
            max_pending_handles: 24,
            max_pending_bytes: 2 * 1024 * 1024, // 2 MiB
            max_converted_bitmaps: 32,
            max_failed_entries: 64,
        };
        let tc = ThumbnailCache::with_budget_and_resolver(
            HWND::default(),
            budget,
            Some(Arc::new(move |_path, px, _rev, _cancel| {
                Some(make_test_hbitmap(px as i32))
            })),
        );
        // Feed 240 unique keys in batches so multiple cache turnovers occur while holding conversion.
        for batch in 0..8 {
            for i in 0..30 {
                let id = batch * 30 + i;
                tc.prefetch_with_revision(
                    &format!("C:\\scroll\\size_{size_px}\\img_{id:04}.png"),
                    size_px,
                    ContentRevision {
                        size_bytes: 1024 + id as u64,
                        modified_time: 100,
                        ..Default::default()
                    },
                );
            }
            assert!(wait_until(Duration::from_secs(3), || {
                let m = tc.metrics();
                m.queued_count == 0 && m.active_count == 0
            }));
        }
        // Visible item requested at capacity must still resolve and become pending.
        let visible_path = format!("C:\\scroll\\size_{size_px}\\visible_now.png");
        let visible_rev = ContentRevision {
            size_bytes: 9999,
            modified_time: 200,
            ..Default::default()
        };
        tc.prefetch_with_revision(&visible_path, size_px, visible_rev);
        assert!(wait_until(Duration::from_secs(2), || {
            let m = tc.metrics();
            m.queued_count == 0 && m.active_count == 0
        }));
        assert!(
            tc.take_pending_handle_for_test(&visible_path, size_px, visible_rev),
            "Visible item at capacity must still complete and be consumable"
        );

        let m = tc.metrics();
        eprintln!(
            "AFTER_H1_THUMB size={size_px}px peak_q={} peak_pending={} peak_bytes={} evicted_handles={}",
            m.peak_queued_count,
            m.peak_pending_count,
            m.peak_pending_bytes,
            m.evicted_pending_handles,
        );
        assert!(m.peak_queued_count <= budget.max_queued);
        assert!(m.peak_pending_count <= budget.max_pending_handles);
        assert!(
            m.peak_pending_bytes
                <= budget
                    .max_pending_bytes
                    .max((size_px as usize) * (size_px as usize) * 4),
            "peak_pending_bytes={} exceeded cap for {size_px}px",
            m.peak_pending_bytes
        );
        assert!(m.evicted_pending_handles > 0);

        tc.flush();
        let mf = tc.metrics();
        assert_eq!(mf.pending_count, 0);
        assert_eq!(mf.pending_bytes, 0);
        assert_eq!(mf.native_acquired, mf.native_released);
        drop(tc);
    }

    // IconCache H1 churn with held conversion: verify queued & pending USER handles stay bounded.
    {
        let budget = IconCacheBudget {
            max_queued: 48,
            max_pending_handles: 20,
            max_converted_bitmaps: 64,
            max_failed_entries: 64,
        };
        let ic = IconCache::with_budget_and_resolver(
            HWND::default(),
            budget,
            Some(Arc::new(|_key, _cancel| Some(make_test_hicon()))),
        );
        for batch in 0..6 {
            for i in 0..30 {
                ic.prefetch(&format!(".churn_{:04}", batch * 30 + i));
            }
            assert!(wait_until(Duration::from_secs(3), || {
                let m = ic.metrics();
                m.queued_count == 0 && m.active_count == 0
            }));
        }
        let m = ic.metrics();
        eprintln!(
            "AFTER_H1_ICON peak_q={} peak_pending={} evicted_handles={}",
            m.peak_queued_count, m.peak_pending_count, m.evicted_pending_handles
        );
        assert!(m.peak_queued_count <= budget.max_queued);
        assert!(m.peak_pending_count <= budget.max_pending_handles);
        assert!(m.evicted_pending_handles > 0);
        ic.flush();
        let mf = ic.metrics();
        assert_eq!(mf.pending_count, 0);
        assert_eq!(mf.native_acquired, mf.native_released);
        drop(ic);
    }

    // 2. H1/H2: Reverse-scroll hit rate on real D2D converted bitmaps + coalesced ready signal.
    {
        let host_cls = to_wide_null("STATIC");
        let host_title = to_wide_null("");
        // SAFETY: Creating a temporary hidden 256x256 HWND for real D2D bitmap upload testing.
        let raw_d2d_hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(host_cls.as_ptr()),
                PCWSTR(host_title.as_ptr()),
                windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW,
                0,
                0,
                256,
                256,
                None,
                None,
                None,
                None,
            )
            .expect("CreateWindowExW D2D host")
        };
        let d2d_hwnd = OwnedHwnd::from_raw(raw_d2d_hwnd).expect("d2d hwnd");
        let mut renderer = D2DRenderer::new();
        assert!(
            renderer.initialize(d2d_hwnd.as_raw()),
            "D2DRenderer::initialize must succeed for real D2D conversion hit-rate test"
        );
        let ctx = renderer.device_context().cloned().expect("D2D context");
        {
            let budget = ThumbnailCacheBudget {
                max_queued: 64,
                max_pending_handles: 32,
                max_pending_bytes: 8 * 1024 * 1024,
                max_converted_bitmaps: 64,
                max_failed_entries: 64,
            };
            let mut tc = ThumbnailCache::with_budget_and_resolver(
                d2d_hwnd.as_raw(),
                budget,
                Some(Arc::new(|_path, px, _rev, _cancel| {
                    Some(make_test_hbitmap(px as i32))
                })),
            );
            let rev = ContentRevision {
                size_bytes: 512,
                modified_time: 10,
                ..Default::default()
            };
            // Forward scroll through 48 items, converting recent 32 into D2D LRU.
            for i in 0..48 {
                let p = format!("C:\\revscroll\\item_{i:03}.png");
                tc.prefetch_with_revision(&p, 64, rev);
            }
            assert!(wait_until(Duration::from_secs(3), || {
                let m = tc.metrics();
                m.queued_count == 0 && m.active_count == 0
            }));
            // Coalesced ready signal: 48 completions before ack -> 1 ready post!
            let m_before_ack = tc.metrics();
            assert_eq!(m_before_ack.ready_posts, 1);
            assert!(m_before_ack.ready_coalesced >= 15);
            assert!(tc.acknowledge_ready_signal());

            // Convert recent 32 visible items into D2D LRU.
            let mut converted = 0usize;
            for i in (16..48).rev() {
                let p = format!("C:\\revscroll\\item_{i:03}.png");
                if tc.get_with_revision(&ctx, &p, 64, rev).is_some() {
                    converted += 1;
                }
            }
            assert!(converted > 0);
            let hits_before = tc.metrics().cache_hits;
            // Reverse scroll back across those converted items -> 100% cache hits!
            let mut rev_hits = 0usize;
            for i in 16..48 {
                let p = format!("C:\\revscroll\\item_{i:03}.png");
                if tc.get_with_revision(&ctx, &p, 64, rev).is_some() {
                    rev_hits += 1;
                }
            }
            let hits_after = tc.metrics().cache_hits;
            let hit_rate_pct = (hits_after - hits_before) * 100 / (converted as u64).max(1);
            eprintln!(
                "AFTER_H1_REVERSE_SCROLL converted={converted} rev_hits={rev_hits} hit_rate_pct={hit_rate_pct}%"
            );
            assert_eq!(hits_after - hits_before, converted as u64);
            tc.flush();
            let mf = tc.metrics();
            assert_eq!(mf.native_acquired, mf.native_released);
        }
        drop(ctx);
        drop(renderer);
        drop(d2d_hwnd);
    }

    // 3. H2: Slow extraction across repeated paints deduplicates active key (1 extraction),
    // and flush / failed notification races release every discarded native resource once.
    {
        let (start_tx, start_rx) = crossbeam_channel::unbounded();
        let (rel_tx, rel_rx) = crossbeam_channel::unbounded();
        let rel_rx = Arc::new(Mutex::new(rel_rx));
        let rel_rx_c = Arc::clone(&rel_rx);

        let tc = ThumbnailCache::with_budget_and_resolver(
            HWND::default(),
            ThumbnailCacheBudget::default(),
            Some(Arc::new(move |path, px, _rev, _cancel| {
                let _ = start_tx.send(path.to_owned());
                let _ = rel_rx_c.lock().recv_timeout(Duration::from_secs(3));
                Some(make_test_hbitmap(px as i32))
            })),
        );
        let rev = ContentRevision {
            size_bytes: 123,
            modified_time: 1,
            ..Default::default()
        };
        tc.prefetch_with_revision("C:\\slow\\photo.png", 128, rev);
        let started = start_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("started slow extraction");
        assert_eq!(started, "C:\\slow\\photo.png");

        // Simulate 15 repeated repaints while key is actively resolving in-flight.
        for _ in 0..15 {
            tc.prefetch_with_revision("C:\\slow\\photo.png", 128, rev);
        }
        let _ = rel_tx.send(());
        assert!(wait_until(Duration::from_secs(2), || {
            let m = tc.metrics();
            m.queued_count == 0 && m.active_count == 0
        }));
        let m = tc.metrics();
        assert_eq!(
            m.resolutions_started, 1,
            "Repeated paints must run only ONE extraction per key+revision"
        );
        assert!(m.duplicate_suppressed >= 15);
        assert!(tc.take_pending_handle_for_test("C:\\slow\\photo.png", 128, rev));

        // Flush racing an active completion discards the retired HBITMAP once without installing.
        let rev2 = ContentRevision {
            size_bytes: 456,
            modified_time: 2,
            ..Default::default()
        };
        tc.prefetch_with_revision("C:\\slow\\flush_race.png", 128, rev2);
        let _ = start_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("start");
        tc.flush();
        let _ = rel_tx.send(());
        assert!(wait_until(Duration::from_secs(2), || {
            let m = tc.metrics();
            m.active_count == 0 && m.native_acquired == m.native_released
        }));
        let mf = tc.metrics();
        assert_eq!(
            mf.pending_count, 0,
            "Retired post-flush result must not install"
        );
        assert_eq!(mf.native_acquired, mf.native_released);

        // Failed notification hook drains dead-owner pending handles cleanly once.
        tc.set_notify_hook(Some(Arc::new(|_gen| false)));
        let rev3 = ContentRevision {
            size_bytes: 789,
            modified_time: 3,
            ..Default::default()
        };
        tc.prefetch_with_revision("C:\\slow\\post_fail.png", 128, rev3);
        let _ = start_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("start");
        let _ = rel_tx.send(());
        assert!(wait_until(Duration::from_secs(2), || {
            let m = tc.metrics();
            m.ready_post_failures >= 1 && m.native_acquired == m.native_released
        }));
        let mp = tc.metrics();
        assert_eq!(mp.pending_count, 0);
        assert_eq!(mp.native_acquired, mp.native_released);
    }

    // IconCache H2: repeated paints during slow extraction run only 1 resolution + coalesced wake.
    {
        let (start_tx, start_rx) = crossbeam_channel::unbounded();
        let (rel_tx, rel_rx) = crossbeam_channel::unbounded();
        let rel_rx = Arc::new(Mutex::new(rel_rx));
        let rel_rx_c = Arc::clone(&rel_rx);
        let ic = IconCache::with_budget_and_resolver(
            HWND::default(),
            IconCacheBudget::default(),
            Some(Arc::new(move |key, _cancel| {
                let _ = start_tx.send(key.to_owned());
                let _ = rel_rx_c.lock().recv_timeout(Duration::from_secs(3));
                Some(make_test_hicon())
            })),
        );
        ic.prefetch(".slowext");
        let _ = start_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("start");
        for _ in 0..12 {
            ic.prefetch(".slowext");
        }
        let _ = rel_tx.send(());
        assert!(wait_until(Duration::from_secs(2), || {
            let m = ic.metrics();
            m.queued_count == 0 && m.active_count == 0
        }));
        let m = ic.metrics();
        assert_eq!(m.resolutions_started, 1);
        assert!(m.duplicate_suppressed >= 12);
        drop(ic);
    }

    // 4. H3: Same-path replacement after failure AND while old extraction is pending, plus
    // inspector preview revision invalidation and cloud-placeholder no-recall protection.
    {
        let (start_tx, start_rx) = crossbeam_channel::unbounded();
        let (rel_tx, rel_rx) = crossbeam_channel::unbounded();
        let rel_rx = Arc::new(Mutex::new(rel_rx));
        let rel_rx_c = Arc::clone(&rel_rx);
        let fail_first_rev = Arc::new(AtomicBool::new(true));
        let fail_c = Arc::clone(&fail_first_rev);

        let tc = ThumbnailCache::with_budget_and_resolver(
            HWND::default(),
            ThumbnailCacheBudget::default(),
            Some(Arc::new(move |path, px, rev, _cancel| {
                let _ = start_tx.send((path.to_owned(), rev));
                if rev.modified_time == 1 && fail_c.load(Ordering::Acquire) {
                    return None; // Failed decode on rev 1
                }
                if rev.modified_time == 2 {
                    // Hold rev 2 so rev 3 can supersede it in-flight!
                    let _ = rel_rx_c.lock().recv_timeout(Duration::from_secs(3));
                }
                Some(make_test_hbitmap(px as i32))
            })),
        );

        let same_path = "C:\\replace\\avatar.png";
        let rev1 = ContentRevision {
            size_bytes: 10,
            modified_time: 1,
            ..Default::default()
        };
        let rev2 = ContentRevision {
            size_bytes: 200,
            modified_time: 2,
            ..Default::default()
        };
        let rev3 = ContentRevision {
            size_bytes: 400,
            modified_time: 3,
            ..Default::default()
        };

        // Rev 1 fails -> recorded as failed.
        tc.prefetch_with_revision(same_path, 128, rev1);
        let _ = start_rx.recv_timeout(Duration::from_secs(2)).expect("rev1");
        assert!(wait_until(Duration::from_secs(2), || {
            let m = tc.metrics();
            m.failed_count == 1 && m.active_count == 0
        }));

        // Replace file at same path with rev 2 -> negative entry invalidated, retry starts!
        tc.prefetch_with_revision(same_path, 128, rev2);
        let (_, started_rev) = start_rx.recv_timeout(Duration::from_secs(2)).expect("rev2");
        assert_eq!(started_rev, rev2);

        // While rev 2 is still in-flight, replace file AGAIN with rev 3!
        tc.prefetch_with_revision(same_path, 128, rev3);
        let _ = rel_tx.send(()); // Release stale rev 2
        let (_, started_rev3) = start_rx.recv_timeout(Duration::from_secs(2)).expect("rev3");
        assert_eq!(started_rev3, rev3);
        assert!(wait_until(Duration::from_secs(2), || {
            let m = tc.metrics();
            m.queued_count == 0 && m.active_count == 0
        }));
        // Stale rev 2 must NOT be installed; rev 3 MUST be present!
        assert!(!tc.take_pending_handle_for_test(same_path, 128, rev2));
        assert!(tc.take_pending_handle_for_test(same_path, 128, rev3));

        // Cloud placeholder must NEVER invoke resolver (zero recall!).
        let calls_before_cloud = tc.metrics().resolutions_started;
        for attr in [
            FILE_ATTRIBUTE_OFFLINE,
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        ] {
            tc.prefetch_with_revision(
                "C:\\onedrive\\dehydrated.png",
                128,
                ContentRevision {
                    attributes: attr,
                    size_bytes: 1024,
                    modified_time: 50,
                    ..Default::default()
                },
            );
        }
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            tc.metrics().resolutions_started,
            calls_before_cloud,
            "Dehydrated cloud placeholders must never be extracted or recalled"
        );
        let mf = tc.metrics();
        assert_eq!(mf.native_acquired, mf.native_released);
    }

    // 5. H3: Inspector pane & PreviewDeliverySlot invalidate stale preview on same-path replacement.
    {
        let mut inspector = ExplorerInspectorPane::new();
        let item_v1 = ExplorerFileItem {
            name: "doc.txt".to_owned(),
            full_path: "C:\\work\\doc.txt".to_owned(),
            size_bytes: 100,
            modified_time: 1000,
            frn: 11,
            volume_row_id: 1,
            ..Default::default()
        };
        let item_v2 = ExplorerFileItem {
            size_bytes: 250,
            modified_time: 2000,
            frn: 22,
            ..item_v1.clone()
        };
        inspector.set_selection_summary(
            Some(item_v1.clone()),
            None,
            "work",
            1,
            100,
            true,
            "C:\\work",
        );
        inspector.set_preview_result(BridgePreviewResult {
            kind: BridgePreviewKind::Text,
            state: BridgePreviewState::Ready,
            text: "OLD_V1_CONTENT".to_owned(),
            ..Default::default()
        });
        assert!(inspector.has_preview_result());

        // Same path, new content revision -> stale preview cleared immediately!
        inspector.set_selection_summary(
            Some(item_v2.clone()),
            None,
            "work",
            1,
            250,
            true,
            "C:\\work",
        );
        assert!(
            !inspector.has_preview_result(),
            "Same-path replacement must clear stale inspector preview"
        );

        // PreviewDeliverySlot rejects late old-revision delivery for the same path.
        let slot = PreviewDeliverySlot::new_open(BridgeHwnd(0), 0, 1);
        let rev_v1 = ContentRevision::from_item(&item_v1).fingerprint();
        let rev_v2 = ContentRevision::from_item(&item_v2).fingerprint();
        slot.set_active_request_with_revision(2, &item_v2.full_path, rev_v2);
        assert!(!slot.publish(PreviewDelivery {
            window_generation: 1,
            request_id: 2,
            target_path: item_v1.full_path.clone(),
            content_revision: rev_v1,
            result: BridgePreviewResult {
                kind: BridgePreviewKind::Text,
                state: BridgePreviewState::Ready,
                text: "LATE_OLD_REV".to_owned(),
                ..Default::default()
            },
        }));
        assert!(slot.publish(PreviewDelivery {
            window_generation: 1,
            request_id: 2,
            target_path: item_v2.full_path.clone(),
            content_revision: rev_v2,
            result: BridgePreviewResult {
                kind: BridgePreviewKind::Text,
                state: BridgePreviewState::Ready,
                text: "FRESH_V2_CONTENT".to_owned(),
                ..Default::default()
            },
        }));
        let got = slot
            .take_ready_with_revision(1, 2, &item_v2.full_path, rev_v2)
            .expect("v2 delivery");
        assert_eq!(got.result.text, "FRESH_V2_CONTENT");
    }
}

fn simple_request(
    kind: BridgeFileOpKind,
    source: &Path,
    destination: &Path,
    new_name: &str,
) -> BridgeFileOpRequest {
    BridgeFileOpRequest {
        kind,
        sources: vec![source.to_string_lossy().into_owned()],
        destination: destination.to_string_lossy().into_owned(),
        new_name: new_name.to_owned(),
        recycle: false,
        record_history: true,
        clears_cut_clipboard: false,
        cut_clipboard_sequence: 0,
        undo_token: 0,
        batch_rename_pairs: Vec::new(),
    }
}

/// Folder names whose characters take 2, 3 or 4 bytes shift every later byte offset, so
/// a prefix check that cuts at another path's length can land inside a character.
#[test]
fn folders_move_next_to_non_ascii_siblings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let host = TestHostWindow::new(ConflictChoice::Cancel);
    let ops = FileOperations::new();
    assert!(ops.start(host.bridge_hwnd()));
    for (source_name, dest_name) in [
        ("abc", "日本語"),
        ("abcd", "写真"),
        ("ab", "éé"),
        ("отчёты", "Документы"),
        ("x", "📁📁"),
    ] {
        let source = dir.path().join(source_name);
        let dest = dir.path().join(dest_name);
        fs::create_dir(&source).expect("source folder");
        fs::write(source.join("payload.txt"), source_name).expect("payload");
        fs::create_dir(&dest).expect("destination folder");
        ops.enqueue(simple_request(BridgeFileOpKind::Move, &source, &dest, ""));
        let done = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
        assert!(
            done.bridge.failures.is_empty(),
            "{source_name} -> {dest_name}: {:?}",
            done.bridge.failures
        );
        assert!(!source.exists());
        assert!(dest.join(source_name).join("payload.txt").is_file());
    }
}

#[test]
fn a_panicking_request_is_reported_and_the_worker_keeps_running() {
    let dir = tempfile::tempdir().expect("tempdir");
    let host = TestHostWindow::new(ConflictChoice::Cancel);
    let ops = FileOperations::new();
    ops.set_test_hooks(FileOpsTestHooks {
        panic_in_requests: Some(Arc::new(AtomicU32::new(1))),
        ..Default::default()
    });
    assert!(ops.start(host.bridge_hwnd()));
    let source = dir.path().join("before.txt");
    fs::write(&source, b"payload").expect("source");

    let request = || BridgeFileOpRequest {
        destination: String::new(),
        ..simple_request(
            BridgeFileOpKind::Rename,
            &source,
            Path::new(""),
            "after.txt",
        )
    };
    ops.enqueue(request());
    let failed = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert_eq!(failed.bridge.failures.len(), 1);
    assert!(source.is_file());

    ops.enqueue(request());
    let done = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
    assert!(
        done.bridge.failures.is_empty(),
        "{:?}",
        done.bridge.failures
    );
    assert!(dir.path().join("after.txt").is_file());
    assert!(!ops.has_outstanding_work());
}

fn write_exact(path: &str, content: &[u8]) {
    fs::write(extended_length_path(path), content).expect("write exact name");
}

fn read_exact(path: &str) -> Option<Vec<u8>> {
    fs::read(extended_length_path(path)).ok()
}

/// Win32 drops a trailing period or space from a name, so `note.txt.` opened the usual way
/// is `note.txt`. Every operation must act on the entry that was selected.
#[test]
fn names_with_a_trailing_dot_or_space_never_act_on_their_neighbour() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_string_lossy().into_owned();
    let host = TestHostWindow::new(ConflictChoice::Cancel);
    let ops = FileOperations::new();
    assert!(ops.start(host.bridge_hwnd()));
    let run = |request: BridgeFileOpRequest| {
        ops.enqueue(request);
        host.wait_for_file_op_terminal(&ops, Duration::from_secs(10))
    };
    let dest = format!(r"{root}\dest");
    fs::create_dir(&dest).expect("dest");

    for odd_leaf in ["note.txt.", "note.txt ", "note.txt. ."] {
        let odd = format!(r"{root}\{odd_leaf}");
        let plain = format!(r"{root}\note.txt");
        write_exact(&odd, b"chosen");
        write_exact(&plain, b"neighbour");
        let request = |kind, destination: &str, recycle| BridgeFileOpRequest {
            recycle,
            ..simple_request(kind, Path::new(&odd), Path::new(destination), "")
        };

        let recycled = run(request(BridgeFileOpKind::Delete, "", true));
        assert_eq!(read_exact(&odd).as_deref(), Some(&b"chosen"[..]));
        assert_eq!(read_exact(&plain).as_deref(), Some(&b"neighbour"[..]));
        assert_eq!(recycled.bridge.failures.len(), 1, "{odd_leaf:?}");
        assert!(
            recycled.bridge.failures[0].details.contains("Recycle Bin"),
            "{:?}",
            recycled.bridge.failures
        );

        let landed = format!(r"{dest}\{odd_leaf}");
        let copied = run(request(BridgeFileOpKind::Copy, &dest, false));
        assert!(
            copied.bridge.failures.is_empty(),
            "{odd_leaf:?}: {:?}",
            copied.bridge.failures
        );
        assert_eq!(read_exact(&landed).as_deref(), Some(&b"chosen"[..]));
        fs::remove_file(extended_length_path(&landed)).expect("clear copy");

        let moved = run(request(BridgeFileOpKind::Move, &dest, false));
        assert!(
            moved.bridge.failures.is_empty(),
            "{odd_leaf:?}: {:?}",
            moved.bridge.failures
        );
        assert_eq!(read_exact(&landed).as_deref(), Some(&b"chosen"[..]));
        assert_eq!(read_exact(&odd), None);
        assert!(ops.execute_undo());
        let undone = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
        assert!(
            undone.bridge.failures.is_empty(),
            "{odd_leaf:?}: {:?}",
            undone.bridge.failures
        );
        assert_eq!(read_exact(&odd).as_deref(), Some(&b"chosen"[..]));

        let linked = run(request(BridgeFileOpKind::Link, &dest, false));
        assert_eq!(linked.bridge.failures.len(), 1, "{odd_leaf:?}");
        assert_eq!(fs::read_dir(&dest).expect("dest").count(), 0);

        let deleted = run(request(BridgeFileOpKind::Delete, "", false));
        assert!(
            deleted.bridge.failures.is_empty(),
            "{odd_leaf:?}: {:?}",
            deleted.bridge.failures
        );
        assert_eq!(read_exact(&odd), None);
        assert_eq!(read_exact(&plain).as_deref(), Some(&b"neighbour"[..]));
    }

    // The same holds for the folder an operation reads from or writes to.
    for odd_folder in ["box.", "box "] {
        let odd = format!(r"{root}\{odd_folder}");
        let plain = format!(r"{root}\box");
        fs::create_dir(extended_length_path(&odd)).expect("odd folder");
        fs::create_dir_all(&plain).expect("plain folder");
        write_exact(&format!(r"{odd}\a.txt"), b"chosen");
        write_exact(&format!(r"{plain}\a.txt"), b"neighbour");
        write_exact(&format!(r"{root}\in.txt"), b"incoming");

        let into = run(simple_request(
            BridgeFileOpKind::Copy,
            Path::new(&format!(r"{root}\in.txt")),
            Path::new(&odd),
            "",
        ));
        assert!(
            into.bridge.failures.is_empty(),
            "{:?}",
            into.bridge.failures
        );
        assert_eq!(
            read_exact(&format!(r"{odd}\in.txt")).as_deref(),
            Some(&b"incoming"[..])
        );
        assert_eq!(read_exact(&format!(r"{plain}\in.txt")), None);

        let inner = run(simple_request(
            BridgeFileOpKind::Delete,
            Path::new(&format!(r"{odd}\a.txt")),
            Path::new(""),
            "",
        ));
        assert!(
            inner.bridge.failures.is_empty(),
            "{:?}",
            inner.bridge.failures
        );
        assert_eq!(read_exact(&format!(r"{odd}\a.txt")), None);
        assert_eq!(
            read_exact(&format!(r"{plain}\a.txt")).as_deref(),
            Some(&b"neighbour"[..])
        );
        fs::remove_dir_all(extended_length_path(&odd)).expect("clear odd folder");
    }
    ops.stop();
}

/// A file another program holds open stops its own move only. The result is a failure that
/// names it, and what did move can be undone.
#[test]
fn a_locked_file_is_reported_as_a_failure_and_the_rest_can_be_undone() {
    use std::os::windows::fs::OpenOptionsExt;

    for locked_index in 0..3 {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = TestHostWindow::new(ConflictChoice::Cancel);
        let ops = FileOperations::new();
        assert!(ops.start(host.bridge_hwnd()));
        let dest = dir.path().join("dest");
        fs::create_dir(&dest).expect("dest");
        let paths: Vec<_> = ["a.txt", "b.txt", "c.txt"]
            .iter()
            .map(|name| dir.path().join(name))
            .collect();
        for path in &paths {
            fs::write(path, b"payload").expect("source");
        }
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&paths[locked_index])
            .expect("lock");

        ops.enqueue(BridgeFileOpRequest {
            sources: paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            ..simple_request(BridgeFileOpKind::Move, &paths[0], &dest, "")
        });
        let done = host.wait_for_file_op_terminal(&ops, Duration::from_secs(20));
        drop(lock);
        assert_eq!(done.bridge.kind, BridgeFileOpEventKind::Completed);
        let locked = paths[locked_index].to_string_lossy();
        let failure = done
            .bridge
            .failures
            .iter()
            .find(|f| f.path.eq_ignore_ascii_case(&locked))
            .expect("the locked file is named");
        assert!(
            describe_file_operation_failure(failure.hresult).contains("in use"),
            "{failure:?}"
        );
        assert!(paths[locked_index].is_file());
        let moved = paths.iter().filter(|p| !p.exists()).count();
        assert_eq!(done.bridge.completed as usize, moved);
        assert_eq!(
            moved + done.bridge.failures.len(),
            paths.len(),
            "every item is either moved or reported: {:?}",
            done.bridge.failures
        );
        assert_eq!(ops.can_undo(), moved > 0);
        if moved > 0 {
            assert!(ops.execute_undo());
            let undone = host.wait_for_file_op_terminal(&ops, Duration::from_secs(20));
            assert!(
                undone.bridge.failures.is_empty(),
                "{:?}",
                undone.bridge.failures
            );
        }
        assert!(paths.iter().all(|p| p.is_file()));
        ops.stop();
    }
}

/// A folder dropped into itself is refused, and that must still be reported when the other
/// items are skipped or the conflict question is cancelled.
#[test]
fn a_folder_moved_into_itself_is_reported_when_the_rest_is_skipped_or_cancelled() {
    for choice in [ConflictChoice::Skip, ConflictChoice::Cancel] {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = TestHostWindow::new(choice);
        let ops = FileOperations::new();
        assert!(ops.start(host.bridge_hwnd()));
        let dest = dir.path().join("dest");
        fs::create_dir(&dest).expect("dest");
        let file = dir.path().join("a.txt");
        fs::write(&file, b"new").expect("source");
        fs::write(dest.join("a.txt"), b"old").expect("existing");

        ops.enqueue(BridgeFileOpRequest {
            sources: vec![
                dest.to_string_lossy().into_owned(),
                file.to_string_lossy().into_owned(),
            ],
            ..simple_request(BridgeFileOpKind::Move, &file, &dest, "")
        });
        let done = host.wait_for_file_op_terminal(&ops, Duration::from_secs(10));
        assert_eq!(done.bridge.failures.len(), 1, "{:?}", done.bridge);
        assert_eq!(done.bridge.failures[0].path, dest.to_string_lossy());
        assert_eq!(done.bridge.total, 2);
        assert_ne!(done.bridge.percent, 100);
        ops.stop();
    }
}

/// A network folder has no Recycle Bin. The Shell then deletes for good without asking, so a
/// request to recycle must stop before it does.
#[test]
fn nothing_is_deleted_for_good_when_there_is_no_recycle_bin() {
    let dir = tempfile::tempdir().expect("tempdir");
    let files: Vec<_> = ["a.txt", "b.txt"].map(|n| dir.path().join(n)).to_vec();
    for file in &files {
        fs::write(file, b"payload").expect("file");
    }
    // The administrative share of the local drive is the one network path every PC may have.
    let shared: Vec<String> = files
        .iter()
        .map(|f| {
            let path = f.to_string_lossy();
            let (drive, rest) = path.split_once(':').expect("drive path");
            format!(r"\\localhost\{drive}${rest}")
        })
        .collect();
    if !Path::new(&shared[0]).is_file() {
        eprintln!("skipped: no administrative share");
        return;
    }
    let host = TestHostWindow::new(ConflictChoice::Cancel);
    let ops = FileOperations::new();
    assert!(ops.start(host.bridge_hwnd()));
    ops.enqueue(BridgeFileOpRequest {
        sources: shared.clone(),
        recycle: true,
        ..simple_request(BridgeFileOpKind::Delete, &files[0], Path::new(""), "")
    });
    let done = host.wait_for_file_op_terminal(&ops, Duration::from_secs(20));
    assert!(files.iter().all(|f| f.is_file()), "{:?}", done.bridge);
    assert_eq!(done.bridge.kind, BridgeFileOpEventKind::Completed);
    assert_eq!(done.bridge.completed, 0);
    let reported: Vec<_> = done.bridge.failures.iter().map(|f| &f.path).collect();
    assert_eq!(reported, shared.iter().collect::<Vec<_>>());
    assert!(
        done.bridge.failures[0].details.contains("no Recycle Bin"),
        "{:?}",
        done.bridge.failures
    );
    ops.stop();
}

/// A window can show more thumbnails than the cache budget holds. They must all settle in the
/// cache instead of evicting each other on every repaint.
#[test]
fn more_visible_thumbnails_than_the_budget_are_extracted_once() {
    const BUDGET: usize = 8;
    const VISIBLE: usize = 24;
    let _co = ff_ui_win32::guards::CoInitGuard::sta();
    let class = ff_ui_win32::util::to_wide_null("STATIC");
    // SAFETY: Creating a hidden host window of a system class.
    let raw = unsafe {
        windows::Win32::UI::WindowsAndMessaging::CreateWindowExW(
            Default::default(),
            windows::core::PCWSTR(class.as_ptr()),
            windows::core::PCWSTR::null(),
            Default::default(),
            0,
            0,
            64,
            64,
            None,
            None,
            None,
            None,
        )
        .expect("host window")
    };
    let hwnd = OwnedHwnd::from_raw(raw).expect("host window");
    let mut renderer = ff_ui_win32::d2d_renderer::D2DRenderer::new();
    assert!(renderer.initialize(hwnd.as_raw()));
    let ctx = renderer.device_context().cloned().expect("D2D context");
    let mut cache = ThumbnailCache::with_budget_and_resolver(
        hwnd.as_raw(),
        ThumbnailCacheBudget {
            max_converted_bitmaps: BUDGET,
            ..Default::default()
        },
        Some(Arc::new(|_path, px, _rev, _cancel| {
            Some(make_test_hbitmap(px as i32))
        })),
    );
    let rev = ContentRevision {
        size_bytes: 1,
        ..Default::default()
    };
    let paint = |cache: &mut ThumbnailCache, count: usize| {
        cache.begin_frame();
        let mut drawn = 0;
        for i in 0..count {
            let path = format!(r"C:\many\{i}.png");
            cache.prefetch_with_revision(&path, 32, rev);
            drawn += usize::from(cache.get_with_revision(&ctx, &path, 32, rev).is_some());
        }
        assert!(wait_until(Duration::from_secs(3), || {
            let m = cache.metrics();
            m.queued_count == 0 && m.active_count == 0
        }));
        drawn
    };
    for _ in 0..4 {
        paint(&mut cache, VISIBLE);
    }
    assert_eq!(paint(&mut cache, VISIBLE), VISIBLE);
    assert_eq!(cache.metrics().resolutions_started, VISIBLE as u64);
    // The memory is given back when fewer are shown.
    paint(&mut cache, 2);
    paint(&mut cache, 2);
    assert_eq!(cache.metrics().converted_count, BUDGET);
}
