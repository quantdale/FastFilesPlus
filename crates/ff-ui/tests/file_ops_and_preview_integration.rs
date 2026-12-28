//! Windows integration tests for `FileOperations` (STA `IFileOperation` + Undo/Redo),
//! `NewFileWriter` (`CREATE_NEW` + `IStream`), `BatchRename` (swap/cycle/rollback), and
//! `PreviewController` (Text/Archive/Image + cloud-placeholder safety).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ff_ui::features::file_operations::{
    FileOpPostedEvent, FileOperations, K_WM_APP_FILE_OPERATION_CONFLICT,
    K_WM_APP_FILE_OPERATION_EVENT, format_file_op_terminal_status,
};
use ff_ui::features::{NewFileWriter, PreviewController};
use ff_ui::shell_bridge::{
    BridgeFileOpEvent, BridgeFileOpEventKind, BridgeFileOpKind, BridgeFileOpRequest, BridgeHwnd,
    BridgePreviewDescriptor, BridgePreviewKind, BridgePreviewState, FileOpsHost, PreviewHost,
};
use ff_ui_core::file_ops::{
    ConflictChoice, ConflictDecision, HistoryItemOutcome, HistoryRootOutcome, ReversibleOperation,
    ReversibleOperationKind, ReversiblePath,
};
use ff_ui_core::preview_model::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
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

const K_WM_APP_TEST_PREVIEW_READY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 61;

struct TestHostWindow {
    hwnd: OwnedHwnd,
    state: Box<TestHostState>,
}

struct TestHostState {
    file_op_events: Mutex<VecDeque<FileOpPostedEvent>>,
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
            if msg == K_WM_APP_TEST_PREVIEW_READY && lparam.0 != 0 {
                let boxed =
                    Box::from_raw(lparam.0 as *mut (u64, ff_ui::shell_bridge::BridgePreviewResult));
                st.preview_events.lock().push_back(*boxed);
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
        let state = Box::new(TestHostState {
            file_op_events: Mutex::new(VecDeque::new()),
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
    let ctrl = PreviewController::new(host.bridge_hwnd(), K_WM_APP_TEST_PREVIEW_READY);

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
