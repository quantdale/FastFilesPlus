#![windows_subsystem = "windows"]

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ff_engine::background_crawler::BackgroundVolumeCrawler;
use ff_engine::directory_watcher::DirectoryWatcher;
use ff_engine::idle_manager::IdleManager;
use ff_engine::index_pipeline::IndexPipeline;
use ff_engine::privileged_connection::{ConnectionState, PrivilegedConnection, UnavailableReason};
use ff_engine::snapshot_publisher::SnapshotPublisher;
use ff_engine::ui_server::UiServer;
use ff_engine::volume_session_manager::VolumeSessionManager;
use ff_ipc::handle::OwnedHandle;
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::settings::load_settings;
use ff_protocol::ui_protocol::PrivilegedPathStatus;
use ff_setup::pinned_signatures::{IS_RELEASE_TEST_BUILD, are_pinned_signatures_configured};
use ff_setup::scheduled_task::register_engine_scheduled_task;
use parking_lot::{Condvar, Mutex};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, GetLastError, HWND, LPARAM, LRESULT, MAX_PATH, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WPARAM,
};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleW, LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PostMessageW, TranslateMessage, WM_ENDSESSION, WM_QUERYENDSESSION, WM_QUIT, WNDPROC,
};

#[repr(C)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: WNDPROC,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: *mut c_void,
    h_icon: *mut c_void,
    h_cursor: *mut c_void,
    hbr_background: *mut c_void,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: *mut c_void,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
}

const K_SQLITE_OPEN_MAX_ATTEMPTS: usize = 3;
const K_SQLITE_OPEN_RETRY_DELAY: Duration = Duration::from_millis(500);
const K_UI_OWNED_ZERO_CLIENT_GRACE: Duration = Duration::from_secs(2);
const K_CONSOLE_CTRL_DRAIN_WAIT: Duration = Duration::from_millis(4500);
const K_TEARDOWN_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(10);
const K_TH32CS_SNAPPROCESS: u32 = 0x0000_0002;

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
    fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
}

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_COMPLETED: AtomicBool = AtomicBool::new(false);
static MESSAGE_WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);
static SHUTDOWN_LOCK: Mutex<()> = Mutex::new(());
static SHUTDOWN_CV: Condvar = Condvar::new();
static TEARDOWN_DONE_LOCK: Mutex<()> = Mutex::new(());
static TEARDOWN_DONE_CV: Condvar = Condvar::new();

#[derive(Debug, Default)]
struct CliOptions {
    ui_owned_pid: Option<u32>,
    data_dir_override: Option<PathBuf>,
    ui_pipe_override: Option<String>,
    snapshot_prefix_override: Option<String>,
}

fn parse_cli_options() -> CliOptions {
    let mut opts = CliOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--ui-owned" {
            if let Some(pid_str) = args.next()
                && let Ok(pid) = pid_str.parse::<u32>()
                && pid != 0
            {
                opts.ui_owned_pid = Some(pid);
            }
        } else if let Some(pid_str) = arg.strip_prefix("--ui-owned=") {
            if let Ok(pid) = pid_str.parse::<u32>()
                && pid != 0
            {
                opts.ui_owned_pid = Some(pid);
            }
        } else if arg == "--data-dir" {
            if let Some(dir) = args.next()
                && !dir.is_empty()
            {
                opts.data_dir_override = Some(PathBuf::from(dir));
            }
        } else if let Some(dir) = arg.strip_prefix("--data-dir=") {
            if !dir.is_empty() {
                opts.data_dir_override = Some(PathBuf::from(dir));
            }
        } else if arg == "--ui-pipe" {
            if let Some(p) = args.next()
                && !p.is_empty()
            {
                opts.ui_pipe_override = Some(p);
            }
        } else if let Some(p) = arg.strip_prefix("--ui-pipe=") {
            if !p.is_empty() {
                opts.ui_pipe_override = Some(p.to_owned());
            }
        } else if arg == "--snapshot-prefix" {
            if let Some(p) = args.next()
                && !p.is_empty()
            {
                opts.snapshot_prefix_override = Some(p);
            }
        } else if let Some(p) = arg.strip_prefix("--snapshot-prefix=")
            && !p.is_empty()
        {
            opts.snapshot_prefix_override = Some(p.to_owned());
        }
    }
    opts
}

fn request_shutdown() {
    if !SHUTDOWN_REQUESTED.swap(true, Ordering::AcqRel) {
        let hwnd = MESSAGE_WINDOW_HWND.load(Ordering::Acquire);
        if hwnd != 0 {
            // SAFETY: `hwnd` is the active hidden message window owned by this process.
            unsafe {
                let _ = PostMessageW(hwnd as HWND, WM_QUIT, 0, 0);
            }
        }
        let _guard = SHUTDOWN_LOCK.lock();
        SHUTDOWN_CV.notify_all();
    }
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    request_shutdown();
    if matches!(
        ctrl_type,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        let mut guard = TEARDOWN_DONE_LOCK.lock();
        let deadline = Instant::now() + K_CONSOLE_CTRL_DRAIN_WAIT;
        while !SHUTDOWN_COMPLETED.load(Ordering::Acquire) {
            if TEARDOWN_DONE_CV
                .wait_until(&mut guard, deadline)
                .timed_out()
            {
                break;
            }
        }
    }
    1
}

unsafe extern "system" fn message_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                request_shutdown();
            }
            0
        }
        _ => {
            // SAFETY: Standard Win32 default window procedure forwarding.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

fn run_hidden_message_loop() {
    let class_name: Vec<u16> = "FastFilesEngineShutdownWindow\0".encode_utf16().collect();
    // SAFETY: `GetModuleHandleW(null)` retrieves current module instance handle.
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };

    let wc = WndClassExW {
        cb_size: size_of::<WndClassExW>() as u32,
        style: 0,
        lpfn_wnd_proc: Some(message_wnd_proc),
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance: hinstance,
        h_icon: ptr::null_mut(),
        h_cursor: ptr::null_mut(),
        hbr_background: ptr::null_mut(),
        lpsz_menu_name: ptr::null(),
        lpsz_class_name: class_name.as_ptr(),
        h_icon_sm: ptr::null_mut(),
    };
    // SAFETY: `wc` is fully initialized with static `'static`-lifetime window procedure.
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    // SAFETY: Creates a hidden `HWND_MESSAGE` window for logoff/shutdown notifications.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        )
    };
    if hwnd.is_null() {
        return;
    }
    MESSAGE_WINDOW_HWND.store(hwnd as isize, Ordering::Release);

    let mut msg = MSG::default();
    while !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        // SAFETY: `msg` points to valid stack `MSG` storage for current thread.
        let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        // SAFETY: Standard Win32 message dispatch.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    MESSAGE_WINDOW_HWND.store(0, Ordering::Release);
    // SAFETY: `hwnd` was created on this thread and is no longer referenced.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

fn current_exe_path() -> Option<PathBuf> {
    let mut buf = vec![0u16; MAX_PATH as usize * 4];
    // SAFETY: Queries current executable path into `buf`.
    let len = unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(
        &buf[..len as usize],
    )))
}

fn current_session_id() -> u32 {
    let mut sid = 0u32;
    // SAFETY: Queries session ID of current process.
    unsafe {
        let pid = GetCurrentProcessId();
        let _ = ProcessIdToSessionId(pid, &mut sid);
    }
    sid
}

fn default_data_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
    {
        return PathBuf::from(local).join("FastFiles");
    }
    std::env::temp_dir().join("FastFiles")
}

fn open_pipeline_with_retries(pipeline: &IndexPipeline, db_path: &Path) -> bool {
    let db_utf8 = db_path.to_string_lossy();
    let mut integrity_failed = false;

    for attempt in 0..K_SQLITE_OPEN_MAX_ATTEMPTS {
        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
            return false;
        }
        integrity_failed = false;
        if pipeline.open(&db_utf8, Some(&mut integrity_failed)) {
            return true;
        }
        if integrity_failed {
            break;
        }
        if attempt + 1 < K_SQLITE_OPEN_MAX_ATTEMPTS {
            thread::sleep(K_SQLITE_OPEN_RETRY_DELAY);
        }
    }

    if integrity_failed && !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        let _ = std::fs::remove_file(db_path);
        let wal = PathBuf::from(format!("{}.wal", db_path.display()));
        let shm = PathBuf::from(format!("{}.shm", db_path.display()));
        let db_wal = PathBuf::from(format!("{}-wal", db_path.display()));
        let db_shm = PathBuf::from(format!("{}-shm", db_path.display()));
        let _ = std::fs::remove_file(wal);
        let _ = std::fs::remove_file(shm);
        let _ = std::fs::remove_file(db_wal);
        let _ = std::fs::remove_file(db_shm);
        return pipeline.open(&db_utf8, None);
    }

    false
}

fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: Requests query/wait access on `pid` to check parent UI process liveness.
    let raw = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    // SAFETY: `raw` is returned by `OpenProcess` and immediately wrapped by `OwnedHandle`.
    if let Some(guard) = unsafe { OwnedHandle::from_raw(raw) } {
        // SAFETY: Valid process handle checked with zero-timeout poll.
        return unsafe { WaitForSingleObject(guard.as_raw(), 0) == WAIT_TIMEOUT };
    }
    // SAFETY: Reads thread-local error from failed `OpenProcess`.
    if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
        // Fallback process snapshot check when ACL prevents opening the peer process.
        // SAFETY: `CreateToolhelp32Snapshot` returns a process snapshot handle or INVALID_HANDLE_VALUE.
        let raw_snap = unsafe { CreateToolhelp32Snapshot(K_TH32CS_SNAPPROCESS, 0) };
        // SAFETY: `raw_snap` was returned by `CreateToolhelp32Snapshot` and is uniquely owned.
        let Some(snap) = (unsafe { OwnedHandle::from_raw(raw_snap) }) else {
            return true;
        };
        let mut entry = ProcessEntry32W {
            dw_size: size_of::<ProcessEntry32W>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0u16; 260],
        };
        // SAFETY: `entry` has `dw_size` initialized and `snap` is a valid toolhelp snapshot.
        let mut ok = unsafe { Process32FirstW(snap.as_raw(), &mut entry) };
        while ok != 0 {
            if entry.th32_process_id == pid {
                return true;
            }
            // SAFETY: Advances toolhelp enumeration.
            ok = unsafe { Process32NextW(snap.as_raw(), &mut entry) };
        }
        return false;
    }
    false
}

fn privileged_path_status_from_connection(
    conn_state: ConnectionState,
    _reason: UnavailableReason,
) -> PrivilegedPathStatus {
    match conn_state {
        ConnectionState::Active => PrivilegedPathStatus::Active,
        ConnectionState::Connecting
        | ConnectionState::Handshaking
        | ConnectionState::Disconnected => PrivilegedPathStatus::Unavailable,
    }
}

fn main() {
    // First statement: harden DLL search order before any delayed/COM/crypto DLL loads.
    // SAFETY: Configures process-wide safe DLL search directories at startup.
    unsafe {
        let _ = SetDefaultDllDirectories(
            LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
        );
    }

    if !cfg!(debug_assertions) && !IS_RELEASE_TEST_BUILD && !are_pinned_signatures_configured() {
        let _ = append_diagnostic(
            &DiagnosticEvent {
                category: DiagnosticCategory::IndexingError,
                code: DiagnosticCode::AuthenticodePinsUnconfigured,
                state: "process=FastFilesEngine".to_owned(),
                ..Default::default()
            },
            DiagnosticFormat::Text,
        );
        std::process::exit(1);
    }

    let opts = parse_cli_options();
    let exe_path = current_exe_path();
    let install_dir = exe_path
        .as_deref()
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);

    // Self-register logon scheduled task in normal installed mode only
    // (skipped in `--ui-owned`, isolated test flag overrides, and release-test builds).
    if opts.ui_owned_pid.is_none()
        && opts.data_dir_override.is_none()
        && opts.ui_pipe_override.is_none()
        && opts.snapshot_prefix_override.is_none()
        && !IS_RELEASE_TEST_BUILD
        && let Some(ref exe) = exe_path
    {
        let exe_str = exe.to_string_lossy().into_owned();
        let _ = thread::Builder::new()
            .name("ff-task-reg".to_owned())
            .spawn(move || {
                let _ = register_engine_scheduled_task(&exe_str);
            });
    }

    let data_dir = opts
        .data_dir_override
        .clone()
        .unwrap_or_else(default_data_dir);
    let _ = std::fs::create_dir_all(&data_dir);
    let db_path = data_dir.join("fastfiles.db");
    let compact_cache_path = data_dir.join("fastfiles.ffidx");

    let pipeline = Arc::new(IndexPipeline::new());
    // For fresh/small databases (< 1 MiB), open + rebuild synchronously (<15ms) so
    // immediate persisted-DB queries observe warm state deterministically. For larger
    // persisted databases (tens/hundreds of MiB), start the UI pipe first so the UI
    // connects in <50ms, immediately load the binary `fastfiles.ffidx` compact search
    // cache (~40ms) for instant sub-5ms search, and open SQLite in the background.
    let db_disk_size = std::fs::metadata(&db_path).map_or(0, |m| m.len());
    let open_sync = db_disk_size < 1024 * 1024;
    let mut db_opened = false;
    if open_sync {
        db_opened = open_pipeline_with_retries(&pipeline, &db_path);
        if !db_opened {
            let _ = append_diagnostic(
                &DiagnosticEvent {
                    category: DiagnosticCategory::DatabaseError,
                    code: DiagnosticCode::DatabaseOpenFailed,
                    path: db_path.display().to_string(),
                    state: "degraded-browsing-mode".to_owned(),
                    ..Default::default()
                },
                DiagnosticFormat::Text,
            );
        } else {
            pipeline.rebuild_all(|_| {});
            let _ = pipeline.rebuild_compact_index(Some(&compact_cache_path));
        }
    }

    let session_id = current_session_id();
    let snapshot_publisher = Arc::new(SnapshotPublisher::new());
    if !snapshot_publisher.start(session_id, opts.snapshot_prefix_override.as_deref()) {
        pipeline.close();
        std::process::exit(1);
    }

    let connection = Arc::new(PrivilegedConnection::new());
    let volume_manager = Arc::new(VolumeSessionManager::new(
        Arc::clone(&connection),
        Arc::clone(&pipeline),
    ));
    let background_crawler = Arc::new(BackgroundVolumeCrawler::new(
        Arc::clone(&pipeline),
        Arc::clone(&volume_manager),
    ));
    let watcher = Arc::new(DirectoryWatcher::new());
    let idle_manager = Arc::new(IdleManager::new());

    let ui_server = Arc::new(UiServer::new(
        Arc::clone(&pipeline),
        Arc::clone(&snapshot_publisher),
        Arc::clone(&watcher),
        Arc::clone(&volume_manager),
        Arc::clone(&background_crawler),
    ));

    // Wire callbacks cleanly across engine subsystems.
    {
        let srv = Arc::clone(&ui_server);
        volume_manager.set_snapshot_publish_callback(Some(Arc::new(move || {
            srv.publish_snapshot();
        })));
    }
    {
        let srv = Arc::clone(&ui_server);
        volume_manager.set_volume_status_change_callback(Some(Arc::new(move |statuses| {
            srv.broadcast_volume_status(statuses);
        })));
    }
    {
        volume_manager.set_maintenance_callback(Some(Arc::new(move |pipe| {
            let s = load_settings(false);
            pipe.run_store_maintenance(
                false,
                s.vacuum_interval_hours,
                s.vacuum_size_growth_percent,
                None,
            );
        })));
    }
    {
        let srv = Arc::clone(&ui_server);
        background_crawler.set_snapshot_publish_callback(Some(Arc::new(move || {
            srv.publish_snapshot();
        })));
    }
    {
        let idle = Arc::clone(&idle_manager);
        ui_server.set_activity_callback(Some(Arc::new(move || {
            idle.notify_activity();
        })));
    }

    let last_nonzero_client_tick = Arc::new(AtomicU32::new(1));
    let ui_owned_seen_client = Arc::new(AtomicBool::new(false));
    {
        let idle = Arc::clone(&idle_manager);
        let seen_client = Arc::clone(&ui_owned_seen_client);
        let zero_tick = Arc::clone(&last_nonzero_client_tick);
        ui_server.set_active_client_count_callback(Some(Arc::new(move |count| {
            idle.notify_active_clients(count);
            if count > 0 {
                seen_client.store(true, Ordering::Release);
                zero_tick.store(0, Ordering::Release);
            }
        })));
    }

    // Start IPC server AFTER SnapshotPublisher already published kFirstGeneration = 1.
    if !ui_server.start(session_id, opts.ui_pipe_override.as_deref()) {
        snapshot_publisher.stop();
        pipeline.close();
        std::process::exit(1);
    }

    ui_server.publish_snapshot();

    // Start background workers & privileged connection (or defer behind async DB open
    // for large persisted databases so the UI pipe is immediately responsive).
    let db_init_handle = if open_sync {
        volume_manager.start(install_dir);
        if db_opened {
            background_crawler.start();
        }
        None
    } else {
        let pipe_init = Arc::clone(&pipeline);
        let srv_init = Arc::clone(&ui_server);
        let vm_init = Arc::clone(&volume_manager);
        let crawler_init = Arc::clone(&background_crawler);
        let db_path_init = db_path.clone();
        let cache_path_init = compact_cache_path.clone();
        let install_dir_init = install_dir.clone();
        thread::Builder::new()
            .name("ff-db-init".to_owned())
            .spawn(move || {
                // Step 0 (~30-60ms): Load persisted UFFS-style binary compact search cache ONLY
                // when its 64-byte header freshness stamp matches `fastfiles.db` (size, mtime,
                // SQLite change_counter, clean WAL) so stale caches are never served.
                let cache_loaded =
                    pipe_init.load_compact_cache_if_fresh(&cache_path_init, &db_path_init);

                let opened = open_pipeline_with_retries(&pipe_init, &db_path_init);
                if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                    return;
                }
                if !opened {
                    let _ = append_diagnostic(
                        &DiagnosticEvent {
                            category: DiagnosticCategory::DatabaseError,
                            code: DiagnosticCode::DatabaseOpenFailed,
                            path: db_path_init.display().to_string(),
                            state: "degraded-browsing-mode".to_owned(),
                            ..Default::default()
                        },
                        DiagnosticFormat::Text,
                    );
                } else {
                    // Guardrail #3 low-RSS cold start: keep `Projection` cold on large persisted
                    // databases instead of duplicating ~170 MiB alongside `CompactSearchIndex`.
                    // Verify post-open DB digest; if cache was missing/stale/corrupt, stream
                    // `CompactSearchIndex::build_from_store` directly from SQLite and save `.ffidx`.
                    let cache_verified =
                        cache_loaded && pipe_init.verify_compact_cache_matches_open_store();
                    if !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                        if !cache_verified {
                            let _ = pipe_init.rebuild_compact_index(Some(&cache_path_init));
                        }
                        srv_init.publish_snapshot();
                    }
                }
                if !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                    vm_init.start(install_dir_init);
                    if opened {
                        crawler_init.start();
                    }
                }
            })
            .ok()
    };

    {
        let conn = Arc::clone(&connection);
        let pipe_maint = Arc::clone(&pipeline);
        let vm_for_idle = Arc::clone(&volume_manager);
        let srv_for_idle = Arc::clone(&ui_server);
        idle_manager.start(
            Duration::from_secs(10 * 60),
            move || {
                let s = load_settings(false);
                pipe_maint.run_store_maintenance(
                    true,
                    s.vacuum_interval_hours,
                    s.vacuum_size_growth_percent,
                    None,
                );
            },
            move || {
                vm_for_idle.on_idle_drop();
                srv_for_idle.broadcast_engine_status(PrivilegedPathStatus::Unavailable);
            },
            move || {
                conn.request_reconnect();
            },
        );
    }

    // Publish initial status update & keep idle manager synced with connection status.
    let status_monitor_stop = Arc::new(AtomicBool::new(false));
    let status_monitor_handle = {
        let stop_flag = Arc::clone(&status_monitor_stop);
        let conn = Arc::clone(&connection);
        let srv = Arc::clone(&ui_server);
        let vm = Arc::clone(&volume_manager);
        let pipe_mon = Arc::clone(&pipeline);
        let cache_mon = compact_cache_path.clone();
        thread::Builder::new()
            .name("ff-engine-status-mon".to_owned())
            .spawn(move || {
                const K_COMPACT_QUIESCE_DELAY: Duration = Duration::from_secs(3);
                const K_COMPACT_LARGE_REBUILD_COOLDOWN: Duration = Duration::from_secs(30);
                const K_COMPACT_SMALL_REBUILD_COOLDOWN: Duration = Duration::from_secs(2);
                const K_COMPACT_MAX_DIRTY_DELAY: Duration = Duration::from_secs(60);
                const K_COMPACT_DISK_PERSIST_INTERVAL: Duration = Duration::from_secs(10 * 60);
                const K_COMPACT_LARGE_RECORD_THRESHOLD: usize = 10_000;

                let mut last_conn = ConnectionState::Disconnected;
                let mut was_scanning = false;
                let mut last_compact_refresh = Instant::now();
                let mut last_disk_persist = Instant::now();
                let mut last_seen_mutations = 0u64;
                let mut mutations_quiet_since: Option<Instant> = None;
                let mut dirty_since: Option<Instant> = None;
                let mut disk_cache_dirty = false;

                while !stop_flag.load(Ordering::Acquire)
                    && !SHUTDOWN_REQUESTED.load(Ordering::Acquire)
                {
                    let cur = conn.current_state();
                    if cur != last_conn {
                        last_conn = cur;
                        let st =
                            privileged_path_status_from_connection(cur, UnavailableReason::None);
                        if !vm.is_privileged_active() && cur == ConnectionState::Disconnected {
                            srv.broadcast_engine_status(st);
                        } else if cur == ConnectionState::Active {
                            srv.broadcast_engine_status(PrivilegedPathStatus::Active);
                        }
                    }

                    let scanning = vm.has_active_scan();
                    let scan_just_finished = was_scanning && !scanning;
                    was_scanning = scanning;

                    let pending = pipe_mon.compact_pending_mutations();
                    if pending == 0 {
                        dirty_since = None;
                        mutations_quiet_since = None;
                        last_seen_mutations = 0;
                    } else {
                        dirty_since.get_or_insert_with(Instant::now);
                        if pending != last_seen_mutations {
                            last_seen_mutations = pending;
                            mutations_quiet_since = Some(Instant::now());
                        }
                        if scanning {
                            disk_cache_dirty = true;
                        }
                    }

                    // Defer heavy CompactSearchIndex rebuilds and `.ffidx` disk writes while an
                    // active MFT scan is streaming so we never starve scan batches or trigger a
                    // self-sustaining 1-second `.ffidx` rewrite loop. Rebuild + persist once on
                    // scan completion, and coalesce steady-state USN refreshes with cooldowns.
                    if scan_just_finished && (pending > 0 || disk_cache_dirty) {
                        let _ = pipe_mon.rebuild_compact_index(Some(&cache_mon));
                        let now = Instant::now();
                        last_compact_refresh = now;
                        last_disk_persist = now;
                        disk_cache_dirty = false;
                        dirty_since = None;
                        mutations_quiet_since = None;
                        last_seen_mutations = 0;
                    } else if !scanning && pending > 0 {
                        let cooldown = if pipe_mon.compact_record_count()
                            >= K_COMPACT_LARGE_RECORD_THRESHOLD
                        {
                            K_COMPACT_LARGE_REBUILD_COOLDOWN
                        } else {
                            K_COMPACT_SMALL_REBUILD_COOLDOWN
                        };
                        let quiet_ready = mutations_quiet_since
                            .is_some_and(|t| t.elapsed() >= K_COMPACT_QUIESCE_DELAY);
                        let max_delay_ready =
                            dirty_since.is_some_and(|t| t.elapsed() >= K_COMPACT_MAX_DIRTY_DELAY);
                        if last_compact_refresh.elapsed() >= cooldown
                            && (quiet_ready || max_delay_ready)
                        {
                            let persist_disk = last_disk_persist.elapsed()
                                >= K_COMPACT_DISK_PERSIST_INTERVAL
                                || !cache_mon.exists();
                            let persist_arg = if persist_disk {
                                Some(cache_mon.as_path())
                            } else {
                                None
                            };
                            let _ = pipe_mon.rebuild_compact_index(persist_arg);
                            let now = Instant::now();
                            last_compact_refresh = now;
                            if persist_disk {
                                last_disk_persist = now;
                                disk_cache_dirty = false;
                            } else {
                                disk_cache_dirty = true;
                            }
                            dirty_since = None;
                            mutations_quiet_since = None;
                            last_seen_mutations = 0;
                        }
                    } else if !scanning
                        && pending == 0
                        && disk_cache_dirty
                        && last_disk_persist.elapsed() >= K_COMPACT_DISK_PERSIST_INTERVAL
                    {
                        if pipe_mon.save_compact_cache_now(&cache_mon) {
                            last_disk_persist = Instant::now();
                            disk_cache_dirty = false;
                        }
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            })
            .ok()
    };

    // Install console ctrl handler and hidden shutdown window loop.
    // SAFETY: Registers process console control handler.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
    }
    let msg_thread = thread::Builder::new()
        .name("ff-msg-loop".to_owned())
        .spawn(run_hidden_message_loop)
        .ok();

    // Main wait loop: handles shutdown flag and `--ui-owned <pid>` liveness / 2s zero-client grace.
    let start_instant = Instant::now();
    let mut zero_client_since: Option<Instant> = None;
    while !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        if let Some(owner_pid) = opts.ui_owned_pid {
            if !is_process_alive(owner_pid) {
                request_shutdown();
                break;
            }
            if ui_server.active_client_count() == 0 {
                let seen = ui_owned_seen_client.load(Ordering::Acquire);
                let elapsed_since_start = start_instant.elapsed();
                if seen || elapsed_since_start >= K_UI_OWNED_ZERO_CLIENT_GRACE {
                    let since = zero_client_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= K_UI_OWNED_ZERO_CLIENT_GRACE {
                        request_shutdown();
                        break;
                    }
                }
            } else {
                zero_client_since = None;
            }
        }

        let mut guard = SHUTDOWN_LOCK.lock();
        if !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
            let _ = SHUTDOWN_CV.wait_for(&mut guard, Duration::from_millis(250));
        }
    }

    // 10s teardown watchdog so no hung pipe/Win32 handle can strand the session process.
    let teardown_done = Arc::new(AtomicBool::new(false));
    let in_pipeline_close = Arc::new(AtomicBool::new(false));
    {
        let done = Arc::clone(&teardown_done);
        let pipe_wd = Arc::clone(&pipeline);
        let in_close = Arc::clone(&in_pipeline_close);
        let path_str = exe_path
            .as_deref()
            .map_or_else(String::new, |p| p.display().to_string());
        let _ = thread::Builder::new()
            .name("ff-teardown-watchdog".to_owned())
            .spawn(move || {
                thread::sleep(K_TEARDOWN_WATCHDOG_TIMEOUT);
                if !done.load(Ordering::Acquire) {
                    let _ = append_diagnostic(
                        &DiagnosticEvent {
                            category: DiagnosticCategory::VolumeStateTransition,
                            code: DiagnosticCode::EngineParkEventFailed,
                            path: path_str,
                            state: "engine-teardown-watchdog-timeout".to_owned(),
                            ..Default::default()
                        },
                        DiagnosticFormat::Text,
                    );
                    if !in_close.load(Ordering::Acquire) {
                        pipe_wd.try_emergency_close();
                    }
                    // SAFETY: Force-terminates wedged process after bounded 10s teardown watchdog.
                    unsafe {
                        let _ = TerminateProcess(GetCurrentProcess(), 0);
                    }
                }
            });
    }

    status_monitor_stop.store(true, Ordering::Release);
    if let Some(h) = status_monitor_handle {
        let _ = h.join();
    }

    // Flush any pending live mutations into `CompactSearchIndex` before closing SQLite, then
    // capture the snapshot so we can stamp/save `fastfiles.ffidx` against the settled DB file
    // after `pipeline.close()` completes `PRAGMA optimize` + WAL TRUNCATE checkpoint.
    if pipeline.compact_refresh_due(1) {
        let _ = pipeline.rebuild_compact_index(None);
    }
    let compact_for_shutdown = pipeline.compact_index_snapshot();

    pipeline.begin_shutdown();
    if let Some(h) = db_init_handle {
        let _ = h.join();
    }
    idle_manager.stop();
    background_crawler.stop();
    ui_server.stop();
    volume_manager.stop();
    watcher.unwatch_all();
    snapshot_publisher.stop();
    in_pipeline_close.store(true, Ordering::Release);
    pipeline.close();
    in_pipeline_close.store(false, Ordering::Release);

    if let Some(compact_snap) = compact_for_shutdown {
        let _ = IndexPipeline::persist_compact_cache_settled(
            &compact_cache_path,
            &db_path,
            &compact_snap,
        );
    }

    if let Some(h) = msg_thread {
        let hwnd = MESSAGE_WINDOW_HWND.load(Ordering::Acquire);
        if hwnd != 0 {
            // SAFETY: Sends `WM_QUIT` to terminate the message loop thread cleanly.
            unsafe {
                let _ = PostMessageW(hwnd as HWND, WM_QUIT, 0, 0);
            }
        }
        let _ = h.join();
    }

    teardown_done.store(true, Ordering::Release);
    SHUTDOWN_COMPLETED.store(true, Ordering::Release);
    {
        let _done_guard = TEARDOWN_DONE_LOCK.lock();
        TEARDOWN_DONE_CV.notify_all();
    }
    let _ = WAIT_OBJECT_0;
}
