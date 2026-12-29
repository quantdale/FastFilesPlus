//! `FastFilesIndexSvc.exe`: SCM `LocalSystem` broker entrypoint.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use ff_indexsvc::connection_registry::ConnectionRegistry;
use ff_indexsvc::diagnostics_hardening::{
    ensure_admin_only_log_directory, harden_crash_dump_handling, write_service_lifecycle_log,
};
use ff_indexsvc::dll_hardening::harden_dll_search_path;
use ff_indexsvc::privilege_verification::{
    log_startup_token_diagnostic, verify_backup_privilege_sufficiency,
};
use ff_indexsvc::service_connection::run_ctrl_connection;
use ff_indexsvc::staleness_monitor::{
    capture_loaded_binary_hash, start_staleness_monitor, stop_staleness_monitor,
};
use ff_ipc::pipe_listener::PipeListener;
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_setup::identifiers::{AUTHORIZED_CLIENT_GROUP_NAME, CTRL_PIPE_NAME, SERVICE_NAME};
use ff_setup::security_descriptors::{build_pipe_security_descriptor, lookup_account_sid};
use ff_setup::{IS_RELEASE_TEST_BUILD, are_pinned_signatures_configured};
use parking_lot::Mutex;
use windows_sys::Win32::Foundation::ERROR_SERVICE_SPECIFIC_ERROR;
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerW, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_STOP, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING,
    SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
    StartServiceCtrlDispatcherW,
};

struct ServiceGlobals {
    status_handle: Mutex<SERVICE_STATUS_HANDLE>,
    status: Mutex<SERVICE_STATUS>,
    registry: Arc<ConnectionRegistry>,
    ctrl_listener: Arc<PipeListener>,
    args: Mutex<Vec<OsString>>,
}

// SAFETY: `SERVICE_STATUS_HANDLE` is an opaque SCM token valid across threads for process lifetime.
unsafe impl Send for ServiceGlobals {}
// SAFETY: All interior fields are synchronized via `Mutex` or thread-safe `Arc`.
unsafe impl Sync for ServiceGlobals {}

static GLOBALS: OnceLock<ServiceGlobals> = OnceLock::new();

fn globals() -> &'static ServiceGlobals {
    GLOBALS.get_or_init(|| ServiceGlobals {
        status_handle: Mutex::new(std::ptr::null_mut()),
        status: Mutex::new(SERVICE_STATUS::default()),
        registry: Arc::new(ConnectionRegistry::new()),
        ctrl_listener: Arc::new(PipeListener::new()),
        args: Mutex::new(Vec::new()),
    })
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn get_own_directory() -> PathBuf {
    let mut buf = vec![0u16; 32768];
    // SAFETY: `GetModuleFileNameW` writes up to `buf.len()` UTF-16 code units.
    let len =
        unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return PathBuf::new();
    }
    use std::os::windows::ffi::OsStringExt;
    let exe = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
    exe.parent().map_or_else(PathBuf::new, PathBuf::from)
}

fn set_service_state(state: u32, exit_code: u32) {
    let g = globals();
    let handle = *g.status_handle.lock();
    if handle.is_null() {
        return;
    }
    let mut status = g.status.lock();
    status.dwCurrentState = state;
    status.dwWin32ExitCode = exit_code;
    // SAFETY: `handle` was returned by `RegisterServiceCtrlHandlerW` and `status` is valid.
    unsafe {
        let _ = SetServiceStatus(handle, &*status);
    }
}

fn stop_everything() {
    let g = globals();
    g.ctrl_listener.stop();
    stop_staleness_monitor();
}

unsafe extern "system" fn service_ctrl_handler(control: u32) {
    if control == SERVICE_CONTROL_STOP {
        set_service_state(SERVICE_STOP_PENDING, 0);
        write_service_lifecycle_log("service stop requested");
        stop_everything();
        write_service_lifecycle_log("service stopped");
        set_service_state(SERVICE_STOPPED, 0);
    }
}

#[cfg(debug_assertions)]
mod candidate_matrix {
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;

    use ff_indexsvc::diagnostics_hardening::ensure_admin_only_log_directory;
    use ff_indexsvc::dll_hardening::harden_dll_search_path;
    use ff_indexsvc::privilege_verification::{
        CandidateMatrixRow, candidate_matrix_outcome_name, capture_candidate_matrix_row,
        format_group_context, log_candidate_matrix_row,
    };

    fn json_escape(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\x08' => out.push_str("\\b"),
                '\x0c' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out
    }

    fn write_matrix_row_json(path: &PathBuf, row: &CandidateMatrixRow) -> bool {
        let outcome = row.outcome.map_or("unknown", candidate_matrix_outcome_name);
        let group_ctx = format_group_context(&row.token_state.groups);
        let json = format!(
            "{{\n  \"candidateId\": \"{}\",\n  \"privilegeName\": \"{}\",\n  \"volumePath\": \"{}\",\n  \"accountName\": \"{}\",\n  \"accountSid\": \"{}\",\n  \"groupContext\": \"{}\",\n  \"privilegeHeld\": {},\n  \"privilegeEnabled\": {},\n  \"volumeOpened\": {},\n  \"volumeOpenError\": {},\n  \"journalQueried\": {},\n  \"journalQueryError\": {},\n  \"journalRead\": {},\n  \"journalReadError\": {},\n  \"registrationOrder\": {},\n  \"outcome\": \"{}\"\n}}\n",
            json_escape(&row.candidate_id),
            json_escape(&row.privilege_name),
            json_escape(&row.volume_path),
            json_escape(&row.token_state.account_name),
            json_escape(&row.token_state.account_sid),
            json_escape(&group_ctx),
            row.privilege_held,
            row.privilege_enabled,
            row.volume_opened,
            row.volume_open_error,
            row.journal_queried,
            row.journal_query_error,
            row.journal_read,
            row.journal_read_error,
            row.registration_order,
            outcome,
        );
        fs::write(path, json.as_bytes()).is_ok()
    }

    pub(super) fn is_matrix_mode(args: &[OsString]) -> bool {
        args.iter().skip(1).any(|a| a == "--run-candidate-matrix")
    }

    pub(super) fn run_candidate_matrix(args: &[OsString]) -> bool {
        let mut matrix_index: Option<usize> = None;
        let mut output_index: Option<usize> = None;
        for (i, arg) in args.iter().enumerate().skip(1) {
            if arg == "--run-candidate-matrix" {
                matrix_index = Some(i);
            } else if arg == "--matrix-output" {
                output_index = Some(i);
            }
        }
        let Some(mi) = matrix_index else {
            return false;
        };

        if mi + 4 >= args.len() || output_index.is_some_and(|oi| oi + 1 >= args.len()) {
            eprintln!(
                "FastFilesIndexSvc: usage: --run-candidate-matrix <candidateId> <privilegeName> <driveLetter> <regOrder> [--matrix-output <path>]"
            );
            return true;
        }

        let candidate_id = args[mi + 1].to_string_lossy().into_owned();
        let privilege_name = args[mi + 2].to_string_lossy().into_owned();
        let drive_letter = args[mi + 3].to_string_lossy().chars().next().unwrap_or('C');
        let reg_order: u32 = args[mi + 4].to_string_lossy().parse().unwrap_or(0);

        harden_dll_search_path();
        let _ = ensure_admin_only_log_directory();

        let row =
            capture_candidate_matrix_row(&candidate_id, &privilege_name, drive_letter, reg_order);
        log_candidate_matrix_row(&row);

        if let Some(oi) = output_index {
            let output_path = PathBuf::from(&args[oi + 1]);
            if !write_matrix_row_json(&output_path, &row) {
                eprintln!(
                    "FastFilesIndexSvc: failed to write matrix output to {}",
                    output_path.display()
                );
            }
        }

        let outcome = row.outcome.map_or("unknown", candidate_matrix_outcome_name);
        eprintln!(
            "FastFilesIndexSvc: candidate={candidate_id} privilege={privilege_name} outcome={outcome} volumeOpenError=0x{:X} journalQueryError=0x{:X} journalReadError=0x{:X}",
            row.volume_open_error, row.journal_query_error, row.journal_read_error
        );
        true
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let service_name_wide = to_wide_null(SERVICE_NAME);
    // SAFETY: `service_name_wide` is NUL-terminated and `service_ctrl_handler` matches `LPHANDLER_FUNCTION`.
    let handle = unsafe {
        RegisterServiceCtrlHandlerW(service_name_wide.as_ptr(), Some(service_ctrl_handler))
    };
    if handle.is_null() {
        return;
    }

    let g = globals();
    *g.status_handle.lock() = handle;
    {
        let mut status = g.status.lock();
        status.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
        status.dwControlsAccepted = 0;
    }
    set_service_state(SERVICE_START_PENDING, 0);

    #[cfg(debug_assertions)]
    {
        let args = g.args.lock().clone();
        if candidate_matrix::is_matrix_mode(&args) {
            set_service_state(SERVICE_RUNNING, 0);
            candidate_matrix::run_candidate_matrix(&args);
            set_service_state(SERVICE_STOPPED, 0);
            return;
        }
    }

    harden_dll_search_path();
    let _ = ensure_admin_only_log_directory();
    harden_crash_dump_handling();

    capture_loaded_binary_hash();
    start_staleness_monitor();

    verify_backup_privilege_sufficiency();
    log_startup_token_diagnostic();

    let install_dir = get_own_directory();
    let Some(client_group_sid) = lookup_account_sid(AUTHORIZED_CLIENT_GROUP_NAME) else {
        eprintln!(
            "FastFilesIndexSvc: authorized client group '{AUTHORIZED_CLIENT_GROUP_NAME}' not found -- refusing to start"
        );
        set_service_state(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR);
        return;
    };

    let Some(pipe_sd) = build_pipe_security_descriptor(client_group_sid.as_psid()) else {
        eprintln!(
            "FastFilesIndexSvc: failed to build pipe security descriptor -- refusing to start"
        );
        set_service_state(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR);
        return;
    };

    let sa = pipe_sd.as_security_attributes();
    let registry = Arc::clone(&g.registry);
    let started = g.ctrl_listener.start_with_shutdown(
        CTRL_PIPE_NAME,
        Some(&sa),
        ff_ipc::pipe_listener::DEFAULT_MAX_CONCURRENT_CONNECTIONS,
        move |pipe, shutdown| {
            run_ctrl_connection(pipe, Some(shutdown.as_ref()), &install_dir, &registry);
        },
    );

    if started.is_err() {
        stop_everything();
        set_service_state(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR);
        return;
    }

    {
        let mut status = g.status.lock();
        status.dwControlsAccepted = SERVICE_ACCEPT_STOP;
    }
    set_service_state(SERVICE_RUNNING, 0);
    write_service_lifecycle_log("service started");
}

fn main() {
    // First statement in main(): DLL search-order hardening before any COM/LoadLibrary call.
    harden_dll_search_path();
    ff_protocol::user_profile::enable();

    if !cfg!(debug_assertions) && !IS_RELEASE_TEST_BUILD && !are_pinned_signatures_configured() {
        let event = DiagnosticEvent::new(
            DiagnosticCategory::VolumeStateTransition,
            DiagnosticCode::AuthenticodePinsUnconfigured,
            "",
            "",
            "authenticode-pins-unconfigured",
            windows_sys::Win32::Foundation::ERROR_INVALID_DATA,
            0,
        );
        let _ = append_diagnostic(&event, DiagnosticFormat::Text);
        eprintln!(
            "FastFilesIndexSvc: refusing non-debug startup because Authenticode pins are not provisioned."
        );
        std::process::exit(1);
    }

    let args: Vec<OsString> = std::env::args_os().collect();
    *globals().args.lock() = args.clone();

    let mut service_name_wide: Vec<u16> = SERVICE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: service_name_wide.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];

    // SAFETY: `table` is terminated by a null entry and `service_name_wide` outlives the call.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } != 0 {
        return;
    }

    #[cfg(debug_assertions)]
    {
        if candidate_matrix::run_candidate_matrix(&args) {
            return;
        }
    }

    #[cfg(not(debug_assertions))]
    {
        if args.iter().skip(1).any(|a| a == "--run-candidate-matrix") {
            eprintln!("FastFilesIndexSvc: --run-candidate-matrix is excluded from Release builds.");
            std::process::exit(1);
        }
    }

    std::process::exit(1);
}
