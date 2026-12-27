//! Windows integration tests for `OleDragDrop` COM `IDataObject`/`IDropTarget`,
//! `ShortcutMap` + `CommandPalette`, `SettingsDialog` + `EngineControlBridge`,
//! and `EngineDiscovery` TOCTOU lock & junction rejection.

use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ff_ui::features::{CommandPalette, OleDragDrop, SettingsDialog};
use ff_ui::shell::engine_discovery::{
    EngineExecutableValidationStatus, engine_discovery_candidates,
    is_local_ui_or_sibling_candidate, is_valid_engine_executable,
    validate_and_lock_engine_executable, validate_engine_executable,
};
use ff_ui::shell_bridge::{
    BridgeCommandContext, BridgeConnectionState, BridgeForgetVolumeResult, BridgeHwnd,
    BridgeUnavailableVolume, BridgeVolumeStatusRecord, CommandPaletteHost, EngineControlBridge,
    SettingsDialogHost,
};
use ff_ui_core::commands::{
    KeyChord, KeyModifiers, RebindResult, ShortcutMap, ShortcutScope, noop_handler,
    register_baseline_commands, vk,
};
use ff_ui_win32::guards::{GlobalLockGuard, OleInitGuard, OwnedHwnd};
use ff_ui_win32::util::{from_wide, to_wide_null};
use parking_lot::Mutex;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINTL, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget, ReleaseStgMedium,
};
use windows::Win32::System::Threading::{
    CreateMutexW, INFINITE, ReleaseMutex, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOW,
    SetForegroundWindow, ShowWindow, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows_core::{HRESULT, IUnknown_Vtbl, Interface, PCWSTR};

const K_MK_CONTROL: u32 = 0x0008;

static PROCESS_WINDOW_GUARD: Mutex<()> = Mutex::new(());

struct CrossProcessWindowGuard {
    named_mutex: HANDLE,
    _process_guard: parking_lot::MutexGuard<'static, ()>,
}

impl Drop for CrossProcessWindowGuard {
    fn drop(&mut self) {
        if !self.named_mutex.is_invalid() && !self.named_mutex.0.is_null() {
            // SAFETY: `self.named_mutex` was acquired by `WaitForSingleObject` on this thread.
            unsafe {
                let _ = ReleaseMutex(self.named_mutex);
                let _ = CloseHandle(self.named_mutex);
            }
        }
    }
}

fn acquire_ui_test_window_guard() -> CrossProcessWindowGuard {
    let process_guard = PROCESS_WINDOW_GUARD.lock();
    let name_w = to_wide_null(r"Local\FastFiles.UiTestWindowGuard");
    // SAFETY: Creating/opening cross-process named Win32 mutex and waiting for exclusive ownership.
    let named_mutex = unsafe {
        let h = CreateMutexW(None, false, PCWSTR(name_w.as_ptr())).expect("CreateMutexW");
        let wait_res = WaitForSingleObject(h, INFINITE);
        assert!(
            wait_res == WAIT_OBJECT_0 || wait_res == WAIT_ABANDONED,
            "WaitForSingleObject failed: {:?}",
            wait_res
        );
        h
    };
    CrossProcessWindowGuard {
        named_mutex,
        _process_guard: process_guard,
    }
}

#[repr(C)]
struct RawDropTargetVtbl {
    base: IUnknown_Vtbl,
    drag_enter: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        u32,
        POINTL,
        *mut DROPEFFECT,
    ) -> HRESULT,
    drag_over: unsafe extern "system" fn(*mut c_void, u32, POINTL, *mut DROPEFFECT) -> HRESULT,
    drag_leave: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    drop_fn: unsafe extern "system" fn(
        *mut c_void,
        *mut c_void,
        u32,
        POINTL,
        *mut DROPEFFECT,
    ) -> HRESULT,
}

unsafe fn drop_target_vtbl(target: &IDropTarget) -> (*mut c_void, &RawDropTargetVtbl) {
    let raw = target.as_raw();
    // SAFETY: `raw` is a valid COM `IDropTarget` pointer whose first field is its vtable pointer.
    let vtbl = unsafe { &**(raw.cast::<*const RawDropTargetVtbl>()) };
    (raw, vtbl)
}

unsafe extern "system" fn dummy_owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Forwarding messages on our hidden test owner window.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_hidden_owner_window() -> OwnedHwnd {
    let class_name = to_wide_null("FastFilesTestFeatureOwnerWnd");
    // SAFETY: Querying process module handle.
    let instance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(dummy_owner_wnd_proc),
        hInstance: instance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: Registering window class once per process.
    unsafe {
        let _ = RegisterClassW(&wc);
    }
    let title = to_wide_null("TestOwner");
    // SAFETY: Creating a hidden top-level owner window (`!WS_VISIBLE`) so child popups/dialogs
    // can anchor and receive focus cleanly without flashing UI.
    let raw = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            100,
            100,
            900,
            700,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .expect("CreateWindowExW hidden owner")
    };
    OwnedHwnd::from_raw(raw).expect("valid OwnedHwnd")
}

fn pump_thread_messages() {
    let mut msg = MSG::default();
    // SAFETY: Draining queued messages on current test thread.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
            windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
        }
    }
}

#[test]
fn ole_drag_drop_com_data_object_and_drop_target_round_trip() {
    let _win_guard = acquire_ui_test_window_guard();
    let _ole = OleInitGuard::new().expect("OleInitialize");

    let paths = vec![
        r"C:\Alpha\first.txt".to_owned(),
        r"C:\Alpha\second.bin".to_owned(),
    ];
    let obj = OleDragDrop::create_file_data_object(paths.clone(), DROPEFFECT_MOVE.0)
        .expect("data object");

    // 1. Verify `CF_HDROP` extraction via COM `IDataObject::GetData`.
    let fmt = FORMATETC {
        cfFormat: 15, // CF_HDROP
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    // SAFETY: Querying and reading `CF_HDROP` `STGMEDIUM` returned by `FileDataObject`.
    unsafe {
        assert!(obj.QueryGetData(&fmt).is_ok());
        let mut med = obj.GetData(&fmt).expect("GetData CF_HDROP");
        let lock = GlobalLockGuard::lock(med.u.hGlobal).expect("GlobalLockGuard");
        let hdrop = HDROP(lock.as_ptr().cast_mut());
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        assert_eq!(count, 2);
        let mut extracted = Vec::new();
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None);
            let mut buf = vec![0u16; (len as usize) + 1];
            let n = DragQueryFileW(hdrop, i, Some(&mut buf));
            extracted.push(from_wide(&buf[..n as usize]));
        }
        drop(lock);
        ReleaseStgMedium(&raw mut med);
        assert_eq!(extracted, paths);

        // EnumFormatEtc(DATADIR_GET = 1) must succeed.
        let enum_fmt = obj.EnumFormatEtc(1).expect("EnumFormatEtc");
        let mut fetched = 0u32;
        let mut out_fmt = [FORMATETC::default(); 4];
        let _ = enum_fmt.Next(&mut out_fmt, Some(&raw mut fetched));
        assert!(fetched >= 2);
    }

    // 2. Drive COM `IDropTarget` (`DragEnter` -> `DragOver` -> `Drop` -> `DragLeave`).
    type DroppedRecords = Arc<Mutex<Vec<(Vec<String>, u32, String)>>>;
    let dropped: DroppedRecords = Arc::new(Mutex::new(Vec::new()));
    let dropped_cb = Arc::clone(&dropped);
    let feedbacks: Arc<Mutex<Vec<(bool, u32)>>> = Arc::new(Mutex::new(Vec::new()));
    let fb_cb = Arc::clone(&feedbacks);

    let target = OleDragDrop::create_file_drop_target(
        Box::new(|_pt| r"C:\Beta".to_owned()),
        Box::new(move |p, eff, dst| {
            dropped_cb.lock().push((p, eff, dst));
        }),
        Some(Box::new(move |active, _pt, eff| {
            fb_cb.lock().push((active, eff));
        })),
    );

    let pt = POINTL { x: 100, y: 120 };
    // SAFETY: Exercising COM `IDropTarget` lifecycle on the STA thread.
    unsafe {
        let (raw_target, vtbl) = drop_target_vtbl(&target);

        // Same-drive (`C:` -> `C:`) with no modifier negotiates `DROPEFFECT_MOVE`,
        // but `Drop` reports `DROPEFFECT_NONE` in `*pdweffect` + `Performed DropEffect`
        // so async move never lets Explorer delete source files prematurely!
        let mut eff = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0);
        (vtbl.drag_enter)(raw_target, obj.as_raw(), 0, pt, &raw mut eff)
            .ok()
            .expect("DragEnter");
        assert_eq!(eff, DROPEFFECT_MOVE);

        let mut over_eff = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0);
        (vtbl.drag_over)(raw_target, 0, pt, &raw mut over_eff)
            .ok()
            .expect("DragOver");
        assert_eq!(over_eff, DROPEFFECT_MOVE);

        let mut drop_eff = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0);
        (vtbl.drop_fn)(raw_target, obj.as_raw(), 0, pt, &raw mut drop_eff)
            .ok()
            .expect("Drop move");
        assert_eq!(drop_eff, DROPEFFECT_NONE);
        assert_eq!(
            OleDragDrop::performed_drop_effect_from_data_object(&obj),
            Some(DROPEFFECT_NONE.0)
        );

        // Ctrl-forced copy (`MK_CONTROL`) negotiates and reports `DROPEFFECT_COPY`.
        let obj_copy: IDataObject =
            OleDragDrop::create_file_data_object(paths.clone(), DROPEFFECT_COPY.0).expect("obj2");
        let mut copy_eff = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0);
        (vtbl.drag_enter)(
            raw_target,
            obj_copy.as_raw(),
            K_MK_CONTROL,
            pt,
            &raw mut copy_eff,
        )
        .ok()
        .expect("DragEnter copy");
        assert_eq!(copy_eff, DROPEFFECT_COPY);

        let mut copy_drop = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0);
        (vtbl.drop_fn)(
            raw_target,
            obj_copy.as_raw(),
            K_MK_CONTROL,
            pt,
            &raw mut copy_drop,
        )
        .ok()
        .expect("Drop copy");
        assert_eq!(copy_drop, DROPEFFECT_COPY);
        assert_eq!(
            OleDragDrop::performed_drop_effect_from_data_object(&obj_copy),
            Some(DROPEFFECT_COPY.0)
        );

        (vtbl.drag_leave)(raw_target).ok().expect("DragLeave");
    }

    let drops = dropped.lock();
    assert_eq!(drops.len(), 2);
    assert_eq!(
        drops[0],
        (paths.clone(), DROPEFFECT_MOVE.0, r"C:\Beta".to_owned())
    );
    assert_eq!(drops[1], (paths, DROPEFFECT_COPY.0, r"C:\Beta".to_owned()));
    assert!(feedbacks.lock().last().is_some_and(|&(active, _)| !active));
}

#[test]
fn shortcut_map_and_command_palette_lifecycle() {
    let _win_guard = acquire_ui_test_window_guard();
    let owner = create_hidden_owner_window();
    // SAFETY: Showing & activating owner before `CommandPalette::show()` prevents Windows from
    // rejecting popup activation or firing immediate `WM_ACTIVATE(WA_INACTIVE)`.
    unsafe {
        let _ = ShowWindow(owner.as_raw(), SW_SHOW);
        let _ = SetForegroundWindow(owner.as_raw());
    }
    pump_thread_messages();

    let executed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let exec_cb = Arc::clone(&executed);
    let mut palette = CommandPalette::new(
        BridgeHwnd(owner.as_raw().0 as isize),
        Box::new(move |id| {
            exec_cb.lock().push(id.to_owned());
        }),
    );

    // 1. Verify baseline command catalog + ShortcutMap conflict detection + JSON round-trip.
    let mut reg = ff_ui_core::commands::CommandRegistry::new();
    assert!(register_baseline_commands(&mut reg, &|_| noop_handler()));
    assert!(palette.registry().commands().len() >= 48);

    let mut shortcuts = palette.shortcuts().clone();
    // Binding a chord already held by another command without reassign must return Conflict.
    let existing_chord = shortcuts
        .find_by_command("navigation.refresh")
        .expect("refresh binding")
        .chord;
    assert_eq!(
        shortcuts.rebind("app.command-palette", existing_chord, false),
        RebindResult::Conflict
    );

    let custom_chord = KeyChord::new(vk::F9, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
    assert_eq!(
        shortcuts.rebind("app.command-palette", custom_chord, false),
        RebindResult::Applied
    );
    assert_eq!(
        shortcuts
            .find_by_chord(custom_chord, ShortcutScope::Global)
            .map(|b| b.command_id.as_str()),
        Some("app.command-palette")
    );
    let json = shortcuts.save_json_str().expect("save_json_str");
    let mut restored = ShortcutMap::new();
    restored.reset_defaults(&reg);
    assert!(restored.load_json_str(&json, &reg, |_| {}));
    assert_eq!(
        restored
            .find_by_command("app.command-palette")
            .map(|b| b.chord),
        Some(custom_chord)
    );

    // 2. Drive CommandPalette Win32 host lifecycle.
    palette.set_shortcuts(restored);
    palette.set_dark_theme(true);
    palette.show(BridgeCommandContext {
        has_selection: true,
        selection_count: 1,
        in_folder_view: true,
        can_go_back: true,
        can_paste: true,
        ..Default::default()
    });
    pump_thread_messages();
    assert!(palette.is_visible());

    palette.update_context(BridgeCommandContext {
        has_selection: false,
        selection_count: 0,
        in_folder_view: true,
        ..Default::default()
    });
    palette.set_dark_theme(false);
    palette.on_dpi_changed();
    palette.reposition();
    palette.hide();
    pump_thread_messages();
    assert!(!palette.is_visible());

    drop(palette);
    pump_thread_messages();
}

struct MockEngineBridge {
    reloaded: AtomicBool,
    paused_calls: Mutex<Vec<(u8, bool)>>,
}

impl EngineControlBridge for MockEngineBridge {
    fn connection_state(&self) -> BridgeConnectionState {
        BridgeConnectionState::Connected
    }

    fn is_privileged_path_active(&self) -> bool {
        false
    }

    fn reload_indexing_config(&self) {
        self.reloaded.store(true, Ordering::Release);
    }

    fn set_indexing_paused(&self, scope: u8, paused: bool) {
        self.paused_calls.lock().push((scope, paused));
    }

    fn request_volume_status(
        &self,
        callback: Box<dyn FnOnce(Vec<BridgeVolumeStatusRecord>) + Send>,
    ) {
        callback(vec![BridgeVolumeStatusRecord {
            drive_letter: b'C',
            condition_flags: 0x01,
            entry_count: 1234,
            last_usn: 42,
            is_paused: false,
            is_scanning: false,
            last_error: 0,
        }]);
    }

    fn request_unavailable_volumes(
        &self,
        callback: Box<dyn FnOnce(Vec<BridgeUnavailableVolume>) + Send>,
    ) {
        callback(Vec::new());
    }

    fn forget_unavailable_volume(
        &self,
        volume_row_id: i64,
        callback: Box<dyn FnOnce(BridgeForgetVolumeResult) + Send>,
    ) {
        callback(BridgeForgetVolumeResult {
            volume_row_id,
            succeeded: true,
            error_code: 0,
        });
    }

    fn request_directory(&self, _path: &str) {}

    fn release_directory_watches(&self, _paths: &[String], _timeout_ms: u32) -> u32 {
        0
    }
}

#[test]
fn settings_dialog_lifecycle_with_mock_engine_bridge() {
    let _win_guard = acquire_ui_test_window_guard();
    let owner = create_hidden_owner_window();
    let bridge = Arc::new(MockEngineBridge {
        reloaded: AtomicBool::new(false),
        paused_calls: Mutex::new(Vec::new()),
    });

    let mut dlg = SettingsDialog::new(BridgeHwnd(owner.as_raw().0 as isize));
    dlg.set_engine_bridge(Some(Arc::clone(&bridge) as Arc<dyn EngineControlBridge>));
    dlg.set_dark_theme(true);
    dlg.show();
    pump_thread_messages();
    assert!(dlg.is_visible());

    dlg.set_engine_active(true);
    dlg.set_dark_theme(false);
    dlg.on_dpi_changed();
    pump_thread_messages();

    dlg.hide();
    pump_thread_messages();
    assert!(!dlg.is_visible());

    drop(dlg);
    pump_thread_messages();
}

fn create_junction(junction: &Path, target: &Path) -> bool {
    Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[test]
fn engine_discovery_candidates_and_toctou_lock_and_junction_rejection() {
    // 1. Deterministic candidate paths (never searches PATH).
    let ui_exe = r"C:\Apps\FastFiles\Debug\FastFiles.exe";
    let candidates = engine_discovery_candidates(ui_exe);
    assert!(candidates[0].eq_ignore_ascii_case(r"C:\Apps\FastFiles\Debug\FastFilesEngine.exe"));
    assert!(
        candidates
            .iter()
            .any(|c| c.eq_ignore_ascii_case(r"C:\Apps\FastFiles\engine\FastFilesEngine.exe"))
    );
    assert!(
        candidates
            .iter()
            .any(|c| c.eq_ignore_ascii_case(r"C:\Apps\engine\Debug\FastFilesEngine.exe"))
    );
    assert!(is_local_ui_or_sibling_candidate(ui_exe, &candidates[0]));
    assert!(!is_local_ui_or_sibling_candidate(
        ui_exe,
        r"D:\Rogue\FastFilesEngine.exe"
    ));

    // 2. Non-existent & directory rejection.
    let dir = tempfile::tempdir().expect("tempdir");
    let real_dir = dir.path().join("real_bin");
    fs::create_dir_all(&real_dir).expect("mkdir real_bin");

    assert!(!is_valid_engine_executable(&real_dir.to_string_lossy()));
    assert_eq!(
        validate_engine_executable(&real_dir.to_string_lossy()).status,
        EngineExecutableValidationStatus::NotRegularFile
    );

    let missing = real_dir.join("FastFilesEngine.exe");
    assert_eq!(
        validate_engine_executable(&missing.to_string_lossy()).status,
        EngineExecutableValidationStatus::NotRegularFile
    );

    // 3. Regular unsigned file validates canonical path & locks TOCTOU handle (`FILE_SHARE_READ`).
    fs::write(&missing, b"MZ-not-signed").expect("write dummy exe");
    assert!(is_valid_engine_executable(&missing.to_string_lossy()));

    let val = validate_engine_executable(&missing.to_string_lossy());
    assert_eq!(val.status, EngineExecutableValidationStatus::Unsigned);
    assert!(!val.accepted());
    assert!(!val.canonical_path.is_empty());

    let (locked_val, locked_handle) =
        validate_and_lock_engine_executable(&missing.to_string_lossy());
    assert_eq!(
        locked_val.status,
        EngineExecutableValidationStatus::Unsigned
    );
    let handle = locked_handle.expect("locked handle retained");

    // While `handle` holds `FILE_SHARE_READ` (no write/delete share), opening for write must fail!
    let write_attempt = OpenOptions::new().write(true).open(&missing);
    assert!(
        write_attempt.is_err(),
        "TOCTOU lock must block concurrent write access while handle is held"
    );
    drop(handle);

    // Now write succeeds after handle release.
    assert!(OpenOptions::new().write(true).open(&missing).is_ok());

    // 4. Junction in path resolves via `GetFinalPathNameByHandleW` to a different path -> CanonicalPathRejected!
    let junc_dir = dir.path().join("junc_bin");
    assert!(create_junction(&junc_dir, &real_dir), "mklink /J failed");
    let junc_exe = junc_dir.join("FastFilesEngine.exe");
    let junc_val = validate_engine_executable(&junc_exe.to_string_lossy());
    assert_eq!(
        junc_val.status,
        EngineExecutableValidationStatus::CanonicalPathRejected
    );
    let (junc_locked_val, junc_locked_handle) =
        validate_and_lock_engine_executable(&junc_exe.to_string_lossy());
    assert_eq!(
        junc_locked_val.status,
        EngineExecutableValidationStatus::CanonicalPathRejected
    );
    assert!(junc_locked_handle.is_none());
}
