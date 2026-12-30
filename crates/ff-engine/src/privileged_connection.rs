//! Engine-to-Service (`\\.\pipe\FastFiles.Svc.Ctrl`) connection state machine,
//! mutual authentication (with `ERROR_ACCESS_DENIED` query-only SCM fallback and
//! handle-bound `WinVerifyTrust`), heartbeat revalidation, and idle/reset control.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ff_ipc::handle::{EventGuard, OwnedHandle};
use ff_ipc::pipe_framing::{
    FrameReadStatus, ReceivedFrame, read_frame_overlapped_detailed_with_validator,
    write_frame_overlapped, write_frame_overlapped_empty,
};
use ff_protocol::commands::{
    HandshakeAckPayload, HandshakeRequest, JournalRecordBatchHeader, JournalRecordBatchV2Header,
    JournalRecordBatchV3Header, JournalResumeInvalidPayload, MessageType,
    ScanAttemptStartedPayload, ScanCompletePayload, ScanFailedPayload, ScanRecordBatchHeader,
    ScanRecordBatchV2Header, UsnJournalOpenedPayload, VolumeId, VolumeInfo, VolumeList,
};
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::frame::validate_frame;
use ff_protocol::records::{
    MftRecordV1, MftRecordV2, UsnDeltaV2, UsnDeltaV3, parse_mft_batch, parse_mft_batch_v2,
    parse_usn_delta_batch, parse_usn_delta_v2_batch, parse_usn_delta_v3_batch,
    upgrade_usn_delta_v1,
};
use ff_protocol::version::{K_CURRENT_PROTOCOL_VERSION, ProtocolVersion, is_version_compatible};
use ff_setup::authenticode::verify_pinned_signature;
use ff_setup::identifiers::{
    CTRL_PIPE_NAME, INDEX_SVC_EXE_NAME, SERVICE_NAME, SERVICE_VIRTUAL_ACCOUNT_NAME,
};
use ff_setup::peer_image_match::is_expected_installed_binary;
use ff_setup::pinned_signatures::INDEX_SVC_THUMBPRINT;
use parking_lot::{Condvar, Mutex};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_DATA, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT,
    ERROR_UNHANDLED_EXCEPTION, GetLastError, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::System::Pipes::{
    GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, SetNamedPipeHandleState, WaitNamedPipeW,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatusEx,
    SC_HANDLE, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_QUERY_CONFIG,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS_PROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

use crate::win32_util::to_wide_nul;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenSCManagerW(
        lp_machine_name: *const u16,
        lp_database_name: *const u16,
        dw_desired_access: u32,
    ) -> SC_HANDLE;
    fn OpenServiceW(
        h_sc_manager: SC_HANDLE,
        lp_service_name: *const u16,
        dw_desired_access: u32,
    ) -> SC_HANDLE;
}

const K_HANDSHAKE_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const K_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const K_REVALIDATION_INTERVAL: Duration = Duration::from_secs(20);
const K_HEARTBEAT_ACK_TIMEOUT: Duration = Duration::from_secs(10);
const K_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const K_MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A connection the service ends sooner than this counts as refused, for example because the engine
/// of another signed-in user already follows the same drives.
const K_REFUSED_CONNECTION_LIFETIME: Duration = Duration::from_secs(60);
/// Every attempt interrupts the engine's own crawl, so refusals end in rare attempts.
const K_MAX_REFUSED_BACKOFF: Duration = Duration::from_secs(15 * 60);

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected = 0,
    Connecting = 1,
    Handshaking = 2,
    Active = 3,
}

impl ConnectionState {
    const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Connecting,
            2 => Self::Handshaking,
            3 => Self::Active,
            _ => Self::Disconnected,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    None,
    ServiceNotRunning,
    UnverifiedServiceIdentity,
    HandshakeRejected,
    IncompatibleProtocolVersion,
    IdleDropped,
}

pub type StateChangeCallback = Arc<dyn Fn(ConnectionState, UnavailableReason) + Send + Sync>;
pub type VolumeListCallback = Arc<dyn Fn(Vec<VolumeInfo>) + Send + Sync>;
pub type ScanBatchCallback = Arc<dyn Fn(VolumeId, Vec<u8>, Vec<MftRecordV1>) + Send + Sync>;
pub type ScanBatchV2Callback = Arc<dyn Fn(VolumeId, Vec<u8>, Vec<MftRecordV2>) + Send + Sync>;
pub type ScanCompleteCallback = Arc<dyn Fn(VolumeId) + Send + Sync>;
pub type ScanFailedCallback = Arc<dyn Fn(VolumeId) + Send + Sync>;
pub type ScanAttemptStartedCallback = Arc<dyn Fn(VolumeId) + Send + Sync>;
pub type JournalOpenedCallback = Arc<dyn Fn(VolumeId, u64, u64) + Send + Sync>;
pub type JournalBatchCallback = Arc<dyn Fn(VolumeId, u64, Vec<UsnDeltaV2>) + Send + Sync>;
pub type JournalBatchV3Callback = Arc<dyn Fn(VolumeId, u64, Vec<UsnDeltaV3>) + Send + Sync>;
pub type JournalResumeInvalidCallback = Arc<dyn Fn(VolumeId) + Send + Sync>;
pub type ServiceIdentityVerifier = Arc<dyn Fn(HANDLE) -> bool + Send + Sync>;

#[derive(Default)]
struct ConnectionCallbacks {
    on_state_change: Option<StateChangeCallback>,
    volume_list: Option<VolumeListCallback>,
    scan_batch: Option<ScanBatchCallback>,
    scan_batch_v2: Option<ScanBatchV2Callback>,
    scan_complete: Option<ScanCompleteCallback>,
    scan_failed: Option<ScanFailedCallback>,
    scan_attempt_started: Option<ScanAttemptStartedCallback>,
    journal_opened: Option<JournalOpenedCallback>,
    journal_batch: Option<JournalBatchCallback>,
    journal_batch_v3: Option<JournalBatchV3Callback>,
    journal_resume_invalid: Option<JournalResumeInvalidCallback>,
    testing_verifier: Option<ServiceIdentityVerifier>,
    testing_pipe_name: Option<String>,
}

struct ScHandleGuard(SC_HANDLE);

impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid SCM/service handle owned solely by this guard.
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

struct SharedState {
    install_dir: Mutex<PathBuf>,
    callbacks: Mutex<ConnectionCallbacks>,
    state: AtomicU8,
    running: AtomicBool,
    idle_dropped: AtomicBool,
    /// The engine itself ended the connection in order to open a new one.
    reconnect_now: AtomicBool,
    negotiated_major: AtomicU16,
    negotiated_minor: AtomicU16,
    write_mutex: Mutex<()>,
    pipe_state_mutex: Mutex<()>,
    active_pipe: Mutex<Option<Arc<OwnedHandle>>>,
    connecting_pipe: Mutex<Option<Arc<OwnedHandle>>>,
    shutdown_event: EventGuard,
    wake_mutex: Mutex<bool>,
    wake_cv: Condvar,
}

/// Manages the engine's connection to `FastFilesIndexSvc` (`\\.\pipe\FastFiles.Svc.Ctrl`).
pub struct PrivilegedConnection {
    shared: Arc<SharedState>,
    lifecycle_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for PrivilegedConnection {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PrivilegedConnection {
    fn drop(&mut self) {
        self.stop();
    }
}

impl PrivilegedConnection {
    #[must_use]
    pub fn new() -> Self {
        let shutdown_event =
            EventGuard::new_manual_reset(false).expect("failed to create shutdown event");
        Self {
            shared: Arc::new(SharedState {
                install_dir: Mutex::new(PathBuf::new()),
                callbacks: Mutex::new(ConnectionCallbacks::default()),
                state: AtomicU8::new(ConnectionState::Disconnected as u8),
                running: AtomicBool::new(false),
                idle_dropped: AtomicBool::new(false),
                reconnect_now: AtomicBool::new(false),
                negotiated_major: AtomicU16::new(0),
                negotiated_minor: AtomicU16::new(0),
                write_mutex: Mutex::new(()),
                pipe_state_mutex: Mutex::new(()),
                active_pipe: Mutex::new(None),
                connecting_pipe: Mutex::new(None),
                shutdown_event,
                wake_mutex: Mutex::new(false),
                wake_cv: Condvar::new(),
            }),
            lifecycle_thread: Mutex::new(None),
        }
    }

    pub fn set_volume_list_callback(&self, cb: VolumeListCallback) {
        self.shared.callbacks.lock().volume_list = Some(cb);
    }

    pub fn set_scan_batch_callback(&self, cb: ScanBatchCallback) {
        self.shared.callbacks.lock().scan_batch = Some(cb);
    }

    pub fn set_scan_batch_v2_callback(&self, cb: ScanBatchV2Callback) {
        self.shared.callbacks.lock().scan_batch_v2 = Some(cb);
    }

    pub fn set_scan_complete_callback(&self, cb: ScanCompleteCallback) {
        self.shared.callbacks.lock().scan_complete = Some(cb);
    }

    pub fn set_scan_failed_callback(&self, cb: ScanFailedCallback) {
        self.shared.callbacks.lock().scan_failed = Some(cb);
    }

    pub fn set_scan_attempt_started_callback(&self, cb: ScanAttemptStartedCallback) {
        self.shared.callbacks.lock().scan_attempt_started = Some(cb);
    }

    pub fn set_journal_opened_callback(&self, cb: JournalOpenedCallback) {
        self.shared.callbacks.lock().journal_opened = Some(cb);
    }

    pub fn set_journal_batch_callback(&self, cb: JournalBatchCallback) {
        self.shared.callbacks.lock().journal_batch = Some(cb);
    }

    pub fn set_journal_batch_v3_callback(&self, cb: JournalBatchV3Callback) {
        self.shared.callbacks.lock().journal_batch_v3 = Some(cb);
    }

    pub fn set_journal_resume_invalid_callback(&self, cb: JournalResumeInvalidCallback) {
        self.shared.callbacks.lock().journal_resume_invalid = Some(cb);
    }

    #[doc(hidden)]
    pub fn set_service_identity_verifier_for_testing(&self, verifier: ServiceIdentityVerifier) {
        self.shared.callbacks.lock().testing_verifier = Some(verifier);
    }

    #[doc(hidden)]
    pub fn set_control_pipe_name_for_testing(&self, pipe_name: String) {
        self.shared.callbacks.lock().testing_pipe_name = Some(pipe_name);
    }

    #[doc(hidden)]
    pub fn dispatch_frame_for_testing(&self, frame: &ReceivedFrame) -> bool {
        let ack_pending = AtomicBool::new(false);
        let ack_mutex = Mutex::new(());
        let ack_cv = Condvar::new();
        let violation = AtomicBool::new(false);
        dispatch_received_frame(
            &self.shared,
            frame,
            &ack_pending,
            &ack_mutex,
            &ack_cv,
            &violation,
        );
        !violation.load(Ordering::Acquire)
    }

    pub fn start(&self, install_dir: PathBuf, on_state_change: StateChangeCallback) {
        self.stop();
        *self.shared.install_dir.lock() = install_dir;
        self.shared.callbacks.lock().on_state_change = Some(on_state_change);
        let _ = self.shared.shutdown_event.reset();
        self.shared.idle_dropped.store(false, Ordering::Release);
        self.shared.running.store(true, Ordering::Release);

        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name("ff-priv-conn".to_owned())
            .spawn(move || run_loop(&shared))
            .ok();
        *self.lifecycle_thread.lock() = handle;
    }

    pub fn stop(&self) {
        if !self.shared.running.swap(false, Ordering::AcqRel) {
            return;
        }
        let _ = self.shared.shutdown_event.set();
        let (connecting, active) = {
            let _g = self.shared.pipe_state_mutex.lock();
            (
                self.shared.connecting_pipe.lock().clone(),
                self.shared.active_pipe.lock().clone(),
            )
        };
        if let Some(p) = connecting {
            // SAFETY: `p` retains the pipe handle via `Arc` across `CancelIoEx`.
            unsafe {
                let _ = CancelIoEx(p.as_raw(), ptr::null());
            }
        }
        if let Some(p) = active {
            // SAFETY: `p` retains the pipe handle via `Arc` across `CancelIoEx`.
            unsafe {
                let _ = CancelIoEx(p.as_raw(), ptr::null());
            }
        }
        self.request_reconnect();
        if let Some(handle) = self.lifecycle_thread.lock().take() {
            let _ = handle.join();
        }
    }

    #[must_use]
    pub fn current_state(&self) -> ConnectionState {
        ConnectionState::from_u8(self.shared.state.load(Ordering::Acquire))
    }

    #[must_use]
    pub fn negotiated_version(&self) -> ProtocolVersion {
        ProtocolVersion::new(
            self.shared.negotiated_major.load(Ordering::Acquire),
            self.shared.negotiated_minor.load(Ordering::Acquire),
        )
    }

    pub fn send_request(&self, message_type: u16, payload: &[u8]) -> bool {
        let _write_lock = self.shared.write_mutex.lock();
        let pipe = {
            let _g = self.shared.pipe_state_mutex.lock();
            self.shared.active_pipe.lock().clone()
        };
        let Some(pipe) = pipe else {
            return false;
        };
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        if payload.is_empty() {
            write_frame_overlapped_empty(
                &*pipe,
                message_type,
                Some(&self.shared.shutdown_event),
                deadline,
            )
        } else {
            write_frame_overlapped(
                &*pipe,
                message_type,
                payload,
                Some(&self.shared.shutdown_event),
                deadline,
            )
        }
    }

    pub fn drop_for_idle(&self) {
        self.shared.idle_dropped.store(true, Ordering::Release);
        let _ = self.shared.shutdown_event.set();
        set_state(
            &self.shared,
            ConnectionState::Disconnected,
            UnavailableReason::IdleDropped,
        );
        wake_loop(&self.shared);
    }

    pub fn reset_for_scan_authority(&self) {
        self.shared.reconnect_now.store(true, Ordering::Release);
        self.shared.idle_dropped.store(false, Ordering::Release);
        let _ = self.shared.shutdown_event.set();
        set_state(
            &self.shared,
            ConnectionState::Disconnected,
            UnavailableReason::None,
        );
        wake_loop(&self.shared);
    }

    pub fn request_reconnect(&self) {
        self.shared.idle_dropped.store(false, Ordering::Release);
        wake_loop(&self.shared);
    }

    #[must_use]
    pub fn parse_service_binary_path(command_line: &str) -> Option<String> {
        let trimmed = command_line.trim_matches([' ', '\t']);
        if trimmed.is_empty() {
            return None;
        }
        if let Some(after_quote) = trimmed.strip_prefix('"') {
            let close = after_quote.find('"')?;
            if close == 0 {
                return None;
            }
            let rest = &after_quote[close + 1..];
            if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
                return None;
            }
            return Some(after_quote[..close].to_owned());
        }

        let lower = trimmed.to_ascii_lowercase();
        for (idx, _) in lower.match_indices(".exe") {
            let end = idx + 4;
            if end == trimmed.len() || matches!(trimmed.as_bytes().get(end), Some(b' ' | b'\t')) {
                let candidate = &trimmed[..end];
                if candidate.contains('"') {
                    return None;
                }
                return Some(candidate.to_owned());
            }
        }

        let token_end = trimmed.find([' ', '\t']).unwrap_or(trimmed.len());
        let token = &trimmed[..token_end];
        if token.is_empty() || token.contains('"') {
            return None;
        }
        Some(token.to_owned())
    }

    #[must_use]
    pub fn is_allowed_service_start_name(start_name: &str) -> bool {
        if start_name.is_empty() {
            return false;
        }
        start_name.eq_ignore_ascii_case("LocalSystem")
            || start_name.eq_ignore_ascii_case(r"NT AUTHORITY\SYSTEM")
            || start_name.eq_ignore_ascii_case(SERVICE_VIRTUAL_ACCOUNT_NAME)
    }
}

fn wake_loop(shared: &SharedState) {
    *shared.wake_mutex.lock() = true;
    shared.wake_cv.notify_all();
}

fn set_state(shared: &SharedState, state: ConnectionState, reason: UnavailableReason) {
    shared.state.store(state as u8, Ordering::Release);
    let cb = shared.callbacks.lock().on_state_change.clone();
    if let Some(cb) = cb {
        cb(state, reason);
    }
}

fn get_process_image_path(process_handle: HANDLE) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    // SAFETY: `process_handle` is a valid `PROCESS_QUERY_LIMITED_INFORMATION` handle and
    // `buf` has capacity `size` UTF-16 code units.
    let ok =
        unsafe { QueryFullProcessImageNameW(process_handle, 0, buf.as_mut_ptr(), &raw mut size) };
    if ok == 0 || size == 0 {
        return None;
    }
    Some(
        OsString::from_wide(&buf[..size as usize])
            .to_string_lossy()
            .into_owned(),
    )
}

fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: `ptr` is a NUL-terminated UTF-16 string inside `QUERY_SERVICE_CONFIGW` buffer.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        OsString::from_wide(std::slice::from_raw_parts(ptr, len))
            .to_string_lossy()
            .into_owned()
    }
}

fn resolve_running_service_image_path_via_scm(
    expected_server_pid: u32,
) -> Result<String, (&'static str, u32)> {
    // SAFETY: Opening local SCM with `SC_MANAGER_CONNECT`.
    let raw_scm = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) };
    if raw_scm.is_null() {
        // SAFETY: `GetLastError` reads thread-local last error.
        return Err(("service-identity-scm-open", unsafe { GetLastError() }));
    }
    let scm = ScHandleGuard(raw_scm);

    let service_wide = to_wide_nul(SERVICE_NAME);
    // SAFETY: `scm.0` is open and `service_wide` is NUL-terminated.
    let raw_service = unsafe {
        OpenServiceW(
            scm.0,
            service_wide.as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
        )
    };
    if raw_service.is_null() {
        // SAFETY: `GetLastError` reads thread-local last error.
        return Err(("service-identity-service-open", unsafe { GetLastError() }));
    }
    let service = ScHandleGuard(raw_service);

    let mut ssp = SERVICE_STATUS_PROCESS::default();
    let mut status_needed: u32 = 0;
    // SAFETY: `service.0` is open with `SERVICE_QUERY_STATUS` and `ssp` is writable.
    let status_ok = unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            (&raw mut ssp).cast(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &raw mut status_needed,
        )
    };
    if status_ok == 0 {
        // SAFETY: `GetLastError` reads thread-local last error.
        return Err(("service-identity-service-status", unsafe { GetLastError() }));
    }
    if ssp.dwCurrentState != SERVICE_RUNNING
        || ssp.dwProcessId == 0
        || ssp.dwProcessId != expected_server_pid
    {
        return Err(("service-identity-service-pid-mismatch", ERROR_INVALID_DATA));
    }

    let mut config_needed: u32 = 0;
    // SAFETY: Probing required `QUERY_SERVICE_CONFIGW` buffer size.
    let _ = unsafe { QueryServiceConfigW(service.0, ptr::null_mut(), 0, &raw mut config_needed) };
    // SAFETY: `GetLastError` reads thread-local last error.
    let probe_err = unsafe { GetLastError() };
    if probe_err != 122 {
        // ERROR_INSUFFICIENT_BUFFER
        return Err(("service-identity-service-config-size", probe_err));
    }
    if config_needed < size_of::<QUERY_SERVICE_CONFIGW>() as u32 || config_needed > 64 * 1024 {
        return Err(("service-identity-service-config-size", ERROR_INVALID_DATA));
    }

    let mut buf = vec![0u64; (config_needed as usize).div_ceil(size_of::<u64>())];
    let qsc_ptr = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
    // SAFETY: `qsc_ptr` points to 8-byte aligned buffer of `config_needed` bytes.
    let cfg_ok =
        unsafe { QueryServiceConfigW(service.0, qsc_ptr, config_needed, &raw mut config_needed) };
    if cfg_ok == 0 {
        // SAFETY: `GetLastError` reads thread-local last error.
        return Err(("service-identity-service-config", unsafe { GetLastError() }));
    }

    // SAFETY: `QueryServiceConfigW` populated `qsc_ptr` with valid strings inside `buf`.
    let qsc = unsafe { &*qsc_ptr };
    let start_name = wide_ptr_to_string(qsc.lpServiceStartName);
    if !PrivilegedConnection::is_allowed_service_start_name(&start_name) {
        return Err((
            "service-identity-service-account-mismatch",
            ERROR_INVALID_DATA,
        ));
    }
    let bin_cmd = wide_ptr_to_string(qsc.lpBinaryPathName);
    PrivilegedConnection::parse_service_binary_path(&bin_cmd)
        .ok_or(("service-identity-service-binary-path", ERROR_INVALID_DATA))
}

fn verify_service_identity(shared: &SharedState, pipe: HANDLE) -> bool {
    if let Some(verifier) = shared.callbacks.lock().testing_verifier.clone() {
        return verifier(pipe);
    }

    let reject = |stage: &str, error: u32| -> bool {
        let ev = DiagnosticEvent::new(
            DiagnosticCategory::VolumeStateTransition,
            DiagnosticCode::EngineConnectFailed,
            "",
            "",
            stage,
            error,
            0,
        );
        let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
        false
    };

    let mut server_pid: u32 = 0;
    // SAFETY: `pipe` is an open named-pipe client handle.
    let got_pid = unsafe { GetNamedPipeServerProcessId(pipe, &raw mut server_pid) };
    if got_pid == 0 || server_pid == 0 {
        // SAFETY: `GetLastError` reads thread-local last error.
        let err = unsafe { GetLastError() };
        return reject(
            "service-identity-server-pid",
            if err != 0 { err } else { ERROR_INVALID_DATA },
        );
    }

    // SAFETY: Opening server process with `PROCESS_QUERY_LIMITED_INFORMATION`.
    let raw_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
    let image_path = if !raw_proc.is_null() {
        // SAFETY: `raw_proc` was returned by `OpenProcess`.
        let proc_guard = unsafe { OwnedHandle::from_raw(raw_proc) };
        let Some(guard) = proc_guard else {
            return reject("service-identity-open-process", ERROR_INVALID_DATA);
        };
        match get_process_image_path(guard.as_raw()) {
            Some(p) => p,
            None => {
                // SAFETY: `GetLastError` reads thread-local last error.
                return reject("service-identity-image-path", unsafe { GetLastError() });
            }
        }
    } else {
        // SAFETY: `GetLastError` reads thread-local last error.
        let open_err = unsafe { GetLastError() };
        if open_err != ERROR_ACCESS_DENIED {
            return reject("service-identity-open-process", open_err);
        }
        match resolve_running_service_image_path_via_scm(server_pid) {
            Ok(p) => p,
            Err((stage, err)) => return reject(stage, err),
        }
    };

    let install_dir = shared.install_dir.lock().clone();
    if !is_expected_installed_binary(Path::new(&image_path), &install_dir, INDEX_SVC_EXE_NAME) {
        return reject("service-identity-image-path-mismatch", ERROR_INVALID_DATA);
    }

    if !verify_pinned_signature(Path::new(&image_path), &INDEX_SVC_THUMBPRINT) {
        return reject("service-identity-signature", ERROR_INVALID_DATA);
    }

    true
}

fn connect_verify_and_handshake(shared: &SharedState) -> Option<Arc<OwnedHandle>> {
    set_state(shared, ConnectionState::Connecting, UnavailableReason::None);

    let control_pipe_name = shared
        .callbacks
        .lock()
        .testing_pipe_name
        .clone()
        .unwrap_or_else(|| CTRL_PIPE_NAME.to_owned());
    let pipe_wide = to_wide_nul(&control_pipe_name);

    let mut connected_pipe: Option<Arc<OwnedHandle>> = None;
    while shared.running.load(Ordering::Acquire) {
        // SAFETY: `pipe_wide` is a valid NUL-terminated UTF-16 pipe path.
        let raw_pipe = unsafe {
            CreateFileW(
                pipe_wide.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        // SAFETY: `CreateFileW` returns a newly created handle or `INVALID_HANDLE_VALUE`.
        if let Some(owned) = unsafe { OwnedHandle::from_raw(raw_pipe) } {
            let arc_pipe = Arc::new(owned);
            let _g = shared.pipe_state_mutex.lock();
            *shared.connecting_pipe.lock() = Some(Arc::clone(&arc_pipe));
            connected_pipe = Some(arc_pipe);
            break;
        }
        // SAFETY: `GetLastError` reads thread-local last error.
        if unsafe { GetLastError() } != ERROR_PIPE_BUSY {
            set_state(
                shared,
                ConnectionState::Disconnected,
                UnavailableReason::ServiceNotRunning,
            );
            return None;
        }

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        let mut pipe_ready = false;
        while shared.running.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            // SAFETY: `pipe_wide` is a valid NUL-terminated UTF-16 pipe path.
            if unsafe { WaitNamedPipeW(pipe_wide.as_ptr(), 50) } != 0 {
                pipe_ready = true;
                break;
            }
            // SAFETY: `GetLastError` reads thread-local last error.
            let wait_err = unsafe { GetLastError() };
            if wait_err != ERROR_SEM_TIMEOUT && wait_err != ERROR_PIPE_BUSY {
                break;
            }
            if shared.shutdown_event.wait(20) == WAIT_OBJECT_0 {
                break;
            }
        }
        if !shared.running.load(Ordering::Acquire) {
            break;
        }
        if !pipe_ready {
            set_state(
                shared,
                ConnectionState::Disconnected,
                UnavailableReason::ServiceNotRunning,
            );
            return None;
        }
    }

    let clear_connecting = |pipe_ref: &Arc<OwnedHandle>| {
        let _g = shared.pipe_state_mutex.lock();
        let mut cp = shared.connecting_pipe.lock();
        if cp.as_ref().is_some_and(|p| Arc::ptr_eq(p, pipe_ref)) {
            *cp = None;
        }
    };

    let pipe = connected_pipe?;
    if !shared.running.load(Ordering::Acquire) {
        clear_connecting(&pipe);
        return None;
    }

    let mode = PIPE_READMODE_BYTE;
    // SAFETY: `pipe` is a valid named pipe handle and `mode` is a stack `u32`.
    unsafe {
        let _ = SetNamedPipeHandleState(pipe.as_raw(), &mode, ptr::null(), ptr::null());
    }

    if !verify_service_identity(shared, pipe.as_raw()) {
        clear_connecting(&pipe);
        set_state(
            shared,
            ConnectionState::Disconnected,
            UnavailableReason::UnverifiedServiceIdentity,
        );
        return None;
    }

    set_state(
        shared,
        ConnectionState::Handshaking,
        UnavailableReason::None,
    );

    let req = HandshakeRequest {
        client_version: K_CURRENT_PROTOCOL_VERSION,
    }
    .to_le_bytes();
    let deadline = Instant::now() + K_HANDSHAKE_REPLY_TIMEOUT;
    if !write_frame_overlapped(
        &*pipe,
        MessageType::Handshake.to_u16(),
        &req,
        None,
        Some(deadline),
    ) {
        clear_connecting(&pipe);
        set_state(
            shared,
            ConnectionState::Disconnected,
            UnavailableReason::ServiceNotRunning,
        );
        return None;
    }

    let (status, reply_opt) =
        read_frame_overlapped_detailed_with_validator(&*pipe, None, Some(deadline), validate_frame);
    let Some(reply) = (if status == FrameReadStatus::Ok {
        reply_opt
    } else {
        None
    }) else {
        clear_connecting(&pipe);
        set_state(
            shared,
            ConnectionState::Disconnected,
            UnavailableReason::ServiceNotRunning,
        );
        return None;
    };

    let Some(msg_type) = MessageType::from_u16(reply.header.message_type) else {
        clear_connecting(&pipe);
        set_state(
            shared,
            ConnectionState::Disconnected,
            UnavailableReason::HandshakeRejected,
        );
        return None;
    };

    match msg_type {
        MessageType::HandshakeAck => {
            let Some(ack) = HandshakeAckPayload::decode(&reply.payload) else {
                clear_connecting(&pipe);
                set_state(
                    shared,
                    ConnectionState::Disconnected,
                    UnavailableReason::HandshakeRejected,
                );
                return None;
            };
            if !is_version_compatible(K_CURRENT_PROTOCOL_VERSION, ack.negotiated_version)
                || ack.negotiated_version.major > K_CURRENT_PROTOCOL_VERSION.major
            {
                clear_connecting(&pipe);
                set_state(
                    shared,
                    ConnectionState::Disconnected,
                    UnavailableReason::IncompatibleProtocolVersion,
                );
                return None;
            }
            shared
                .negotiated_major
                .store(ack.negotiated_version.major, Ordering::Release);
            shared
                .negotiated_minor
                .store(ack.negotiated_version.minor, Ordering::Release);
            clear_connecting(&pipe);
            Some(pipe)
        }
        MessageType::IncompatibleVersion => {
            clear_connecting(&pipe);
            set_state(
                shared,
                ConnectionState::Disconnected,
                UnavailableReason::IncompatibleProtocolVersion,
            );
            None
        }
        _ => {
            clear_connecting(&pipe);
            set_state(
                shared,
                ConnectionState::Disconnected,
                UnavailableReason::HandshakeRejected,
            );
            None
        }
    }
}

fn dispatch_received_frame(
    shared: &SharedState,
    frame: &ReceivedFrame,
    heartbeat_ack_pending: &AtomicBool,
    ack_mutex: &Mutex<()>,
    ack_cv: &Condvar,
    protocol_violation: &AtomicBool,
) {
    if ConnectionState::from_u8(shared.state.load(Ordering::Acquire)) != ConnectionState::Active {
        protocol_violation.store(true, Ordering::Release);
        return;
    }
    let Some(msg_type) = MessageType::from_u16(frame.header.message_type) else {
        protocol_violation.store(true, Ordering::Release);
        return;
    };

    match msg_type {
        MessageType::HeartbeatAck => {
            let _g = ack_mutex.lock();
            heartbeat_ack_pending.store(false, Ordering::Release);
            ack_cv.notify_all();
        }
        MessageType::VolumeList => {
            let Some(list) = VolumeList::decode(&frame.payload) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().volume_list.clone();
            if let Some(cb) = cb {
                cb(list.volumes);
            }
        }
        MessageType::ScanRecordBatch => {
            if frame.payload.len() < ScanRecordBatchHeader::WIRE_SIZE {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let Some(header) =
                ScanRecordBatchHeader::decode(&frame.payload[..ScanRecordBatchHeader::WIRE_SIZE])
            else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cursor_end = ScanRecordBatchHeader::WIRE_SIZE + header.resume_cursor_len as usize;
            if frame.payload.len() < cursor_end {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let cursor = frame.payload[ScanRecordBatchHeader::WIRE_SIZE..cursor_end].to_vec();
            let Some(records) = parse_mft_batch(&frame.payload[cursor_end..], header.record_count)
            else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().scan_batch.clone();
            if let Some(cb) = cb {
                cb(header.volume_id, cursor, records);
            }
        }
        MessageType::ScanRecordBatchV2 => {
            if frame.payload.len() < ScanRecordBatchV2Header::WIRE_SIZE {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let Some(header) = ScanRecordBatchV2Header::decode(
                &frame.payload[..ScanRecordBatchV2Header::WIRE_SIZE],
            ) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            if header.record_format_version != 2 {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let cursor_end = ScanRecordBatchV2Header::WIRE_SIZE + header.resume_cursor_len as usize;
            if frame.payload.len() < cursor_end {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let cursor = frame.payload[ScanRecordBatchV2Header::WIRE_SIZE..cursor_end].to_vec();
            let Some(records) =
                parse_mft_batch_v2(&frame.payload[cursor_end..], header.record_count)
            else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().scan_batch_v2.clone();
            if let Some(cb) = cb {
                cb(header.volume_id, cursor, records);
            }
        }
        MessageType::ScanComplete => {
            let Some(payload) = ScanCompletePayload::decode(&frame.payload) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().scan_complete.clone();
            if let Some(cb) = cb {
                cb(payload.volume_id);
            }
        }
        MessageType::ScanFailed => {
            let Some(payload) = ScanFailedPayload::decode(&frame.payload) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().scan_failed.clone();
            if let Some(cb) = cb {
                cb(payload.volume_id);
            }
        }
        MessageType::ScanAttemptStarted => {
            let Some(payload) = ScanAttemptStartedPayload::decode(&frame.payload) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().scan_attempt_started.clone();
            if let Some(cb) = cb {
                cb(payload.volume_id);
            }
        }
        MessageType::UsnJournalOpened => {
            let Some(payload) = UsnJournalOpenedPayload::decode(&frame.payload) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().journal_opened.clone();
            if let Some(cb) = cb {
                cb(payload.volume_id, payload.journal_id.0, payload.current_usn);
            }
        }
        MessageType::JournalResumeInvalid => {
            let Some(payload) = JournalResumeInvalidPayload::decode(&frame.payload) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().journal_resume_invalid.clone();
            if let Some(cb) = cb {
                cb(payload.volume_id);
            }
        }
        MessageType::JournalRecordBatch => {
            if frame.payload.len() < JournalRecordBatchHeader::WIRE_SIZE {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let Some(header) = JournalRecordBatchHeader::decode(
                &frame.payload[..JournalRecordBatchHeader::WIRE_SIZE],
            ) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let Some(records) = parse_usn_delta_batch(
                &frame.payload[JournalRecordBatchHeader::WIRE_SIZE..],
                header.record_count,
            ) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().journal_batch.clone();
            if let Some(cb) = cb {
                let upgraded: Vec<UsnDeltaV2> = records.iter().map(upgrade_usn_delta_v1).collect();
                cb(header.volume_id, header.latest_usn, upgraded);
            }
        }
        MessageType::JournalRecordBatchV2 => {
            if frame.payload.len() < JournalRecordBatchV2Header::WIRE_SIZE {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let Some(header) = JournalRecordBatchV2Header::decode(
                &frame.payload[..JournalRecordBatchV2Header::WIRE_SIZE],
            ) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            if header.record_format_version != 2 {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let Some(records) = parse_usn_delta_v2_batch(
                &frame.payload[JournalRecordBatchV2Header::WIRE_SIZE..],
                header.record_count,
            ) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().journal_batch.clone();
            if let Some(cb) = cb {
                cb(header.volume_id, header.latest_usn, records);
            }
        }
        MessageType::JournalRecordBatchV3 => {
            if frame.payload.len() < JournalRecordBatchV3Header::WIRE_SIZE {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let Some(header) = JournalRecordBatchV3Header::decode(
                &frame.payload[..JournalRecordBatchV3Header::WIRE_SIZE],
            ) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            if header.record_format_version != 3 {
                protocol_violation.store(true, Ordering::Release);
                return;
            }
            let Some(records) = parse_usn_delta_v3_batch(
                &frame.payload[JournalRecordBatchV3Header::WIRE_SIZE..],
                header.record_count,
            ) else {
                protocol_violation.store(true, Ordering::Release);
                return;
            };
            let cb = shared.callbacks.lock().journal_batch_v3.clone();
            if let Some(cb) = cb {
                cb(header.volume_id, header.latest_usn, records);
            }
        }
        _ => {
            protocol_violation.store(true, Ordering::Release);
        }
    }
}

fn active_loop(shared: &Arc<SharedState>, pipe: &Arc<OwnedHandle>) {
    {
        let _g = shared.pipe_state_mutex.lock();
        *shared.active_pipe.lock() = Some(Arc::clone(pipe));
    }
    let _ = shared.shutdown_event.reset();
    set_state(shared, ConnectionState::Active, UnavailableReason::None);

    let heartbeat_ack_pending = Arc::new(AtomicBool::new(false));
    let protocol_violation = Arc::new(AtomicBool::new(false));
    let ack_mutex = Arc::new(Mutex::new(()));
    let ack_cv = Arc::new(Condvar::new());

    let reader_shared = Arc::clone(shared);
    let reader_pipe = Arc::clone(pipe);
    let reader_ack_pending = Arc::clone(&heartbeat_ack_pending);
    let reader_ack_mutex = Arc::clone(&ack_mutex);
    let reader_ack_cv = Arc::clone(&ack_cv);
    let reader_violation = Arc::clone(&protocol_violation);

    let reader = thread::Builder::new()
        .name("ff-priv-reader".to_owned())
        .spawn(move || {
            loop {
                if !reader_shared.running.load(Ordering::Acquire)
                    || reader_shared.idle_dropped.load(Ordering::Acquire)
                {
                    break;
                }
                let (status, frame_opt) = read_frame_overlapped_detailed_with_validator(
                    &*reader_pipe,
                    Some(&reader_shared.shutdown_event),
                    None,
                    validate_frame,
                );
                let Some(frame) = (if status == FrameReadStatus::Ok {
                    frame_opt
                } else {
                    None
                }) else {
                    reader_violation.store(true, Ordering::Release);
                    reader_ack_cv.notify_all();
                    break;
                };

                let res = catch_unwind(AssertUnwindSafe(|| {
                    dispatch_received_frame(
                        &reader_shared,
                        &frame,
                        &reader_ack_pending,
                        &reader_ack_mutex,
                        &reader_ack_cv,
                        &reader_violation,
                    );
                }));
                if res.is_err() {
                    let ev = DiagnosticEvent::new(
                        DiagnosticCategory::IndexingError,
                        DiagnosticCode::EngineDisconnected,
                        "",
                        "",
                        "active-frame-dispatch-exception",
                        ERROR_UNHANDLED_EXCEPTION,
                        0,
                    );
                    let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
                    reader_violation.store(true, Ordering::Release);
                    reader_ack_cv.notify_all();
                    break;
                }
                if reader_violation.load(Ordering::Acquire) {
                    reader_ack_cv.notify_all();
                    break;
                }
            }
            // Ends the wait between heartbeats, so that a lost connection is noticed at once.
            let _wake = reader_shared.wake_mutex.lock();
            reader_shared.wake_cv.notify_all();
        })
        .ok();

    while shared.running.load(Ordering::Acquire)
        && !shared.idle_dropped.load(Ordering::Acquire)
        && !protocol_violation.load(Ordering::Acquire)
    {
        {
            let _g = ack_mutex.lock();
            heartbeat_ack_pending.store(true, Ordering::Release);
        }
        let send_ok = {
            let _w = shared.write_mutex.lock();
            write_frame_overlapped_empty(
                &**pipe,
                MessageType::Heartbeat.to_u16(),
                Some(&shared.shutdown_event),
                Some(Instant::now() + K_HEARTBEAT_ACK_TIMEOUT),
            )
        };
        if !send_ok {
            break;
        }

        let ack_ok = {
            let mut g = ack_mutex.lock();
            let deadline = Instant::now() + K_HEARTBEAT_ACK_TIMEOUT;
            while heartbeat_ack_pending.load(Ordering::Acquire)
                && !protocol_violation.load(Ordering::Acquire)
            {
                if ack_cv.wait_until(&mut g, deadline).timed_out() {
                    break;
                }
            }
            !heartbeat_ack_pending.load(Ordering::Acquire)
                && !protocol_violation.load(Ordering::Acquire)
        };
        if !ack_ok {
            break;
        }

        if !verify_service_identity(shared, pipe.as_raw()) {
            let ev = DiagnosticEvent::new(
                DiagnosticCategory::VolumeStateTransition,
                DiagnosticCode::EngineDisconnected,
                "",
                "",
                "heartbeat-service-identity-revalidation",
                ERROR_INVALID_DATA,
                0,
            );
            let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
            break;
        }

        let last_verified_at = Instant::now();
        let wait_dur = K_HEARTBEAT_INTERVAL.min(
            (last_verified_at + K_REVALIDATION_INTERVAL)
                .saturating_duration_since(last_verified_at),
        );
        let mut wake = shared.wake_mutex.lock();
        let deadline = Instant::now() + wait_dur;
        while !*wake
            && shared.running.load(Ordering::Acquire)
            && !protocol_violation.load(Ordering::Acquire)
        {
            if shared.wake_cv.wait_until(&mut wake, deadline).timed_out() {
                break;
            }
        }
        *wake = false;
    }

    {
        let _g = shared.pipe_state_mutex.lock();
        let mut ap = shared.active_pipe.lock();
        if ap.as_ref().is_some_and(|p| Arc::ptr_eq(p, pipe)) {
            *ap = None;
        }
    }

    // SAFETY: `pipe` is kept alive via `Arc` during `CancelIoEx`.
    unsafe {
        let _ = CancelIoEx(pipe.as_raw(), ptr::null());
    }
    let _ = shared.shutdown_event.set();
    if let Some(handle) = reader {
        let _ = handle.join();
    }

    let was_idle_dropped = shared.idle_dropped.load(Ordering::Acquire);
    {
        let _w = shared.write_mutex.lock();
        // SAFETY: `pipe` is still valid until dropped.
        unsafe {
            let _ = CancelIoEx(pipe.as_raw(), ptr::null());
        }
    }

    if was_idle_dropped {
        set_state(
            shared,
            ConnectionState::Disconnected,
            UnavailableReason::IdleDropped,
        );
    } else {
        set_state(
            shared,
            ConnectionState::Disconnected,
            UnavailableReason::ServiceNotRunning,
        );
    }
}

/// Waits until `delay` has passed or the loop is woken. Returns whether it was woken.
fn wait_before_connecting(shared: &SharedState, delay: Duration) -> bool {
    let mut wake = shared.wake_mutex.lock();
    let deadline = Instant::now() + delay;
    while !*wake && shared.running.load(Ordering::Acquire) {
        if shared.wake_cv.wait_until(&mut wake, deadline).timed_out() {
            break;
        }
    }
    std::mem::take(&mut *wake)
}

fn run_loop(shared: &Arc<SharedState>) {
    let mut backoff = K_INITIAL_BACKOFF;
    let mut refused_backoff = K_INITIAL_BACKOFF;
    while shared.running.load(Ordering::Acquire) {
        if shared.idle_dropped.load(Ordering::Acquire) {
            let mut wake = shared.wake_mutex.lock();
            while !*wake && shared.running.load(Ordering::Acquire) {
                shared.wake_cv.wait(&mut wake);
            }
            *wake = false;
            continue;
        }

        let Some(pipe) = connect_verify_and_handshake(shared) else {
            if !shared.running.load(Ordering::Acquire) {
                break;
            }
            backoff = if wait_before_connecting(shared, backoff) {
                K_INITIAL_BACKOFF
            } else {
                (backoff * 2).min(K_MAX_BACKOFF)
            };
            continue;
        };

        backoff = K_INITIAL_BACKOFF;
        shared.reconnect_now.store(false, Ordering::Release);
        let connected_at = Instant::now();
        active_loop(shared, &pipe);
        drop(pipe);

        if shared.idle_dropped.load(Ordering::Acquire)
            || shared.reconnect_now.swap(false, Ordering::AcqRel)
        {
            continue;
        }
        if connected_at.elapsed() >= K_REFUSED_CONNECTION_LIFETIME {
            refused_backoff = K_INITIAL_BACKOFF;
        }
        refused_backoff = if wait_before_connecting(shared, refused_backoff) {
            K_INITIAL_BACKOFF
        } else {
            (refused_backoff * 2).min(K_MAX_REFUSED_BACKOFF)
        };
    }

    set_state(
        shared,
        ConnectionState::Disconnected,
        UnavailableReason::None,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_service_binary_paths_and_start_names() {
        assert_eq!(
            PrivilegedConnection::parse_service_binary_path(
                r#""C:\Program Files\FastFiles\FastFilesIndexSvc.exe" --service"#
            ),
            Some(r"C:\Program Files\FastFiles\FastFilesIndexSvc.exe".to_owned())
        );
        assert_eq!(
            PrivilegedConnection::parse_service_binary_path(
                r"C:\Program Files\FastFiles\FastFilesIndexSvc.exe --service"
            ),
            Some(r"C:\Program Files\FastFiles\FastFilesIndexSvc.exe".to_owned())
        );
        assert!(PrivilegedConnection::is_allowed_service_start_name(
            "LocalSystem"
        ));
        assert!(PrivilegedConnection::is_allowed_service_start_name(
            r"NT AUTHORITY\SYSTEM"
        ));
        assert!(PrivilegedConnection::is_allowed_service_start_name(
            r"NT SERVICE\FastFilesIndexSvc"
        ));
        assert!(!PrivilegedConnection::is_allowed_service_start_name(
            r"NT AUTHORITY\NetworkService"
        ));
    }
}
