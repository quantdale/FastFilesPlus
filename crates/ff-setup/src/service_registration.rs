//! Transactional SCM registration, `SeBackupPrivilege` LSA provisioning,
//! failure actions, query-only DACL enforcement, and bounded stop/uninstall.

use std::mem::size_of;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_NOT_FOUND,
    ERROR_SERVICE_DOES_NOT_EXIST, GetLastError, NTSTATUS,
};
use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSID};
use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatusEx,
    SC_ACTION, SC_ACTION_NONE, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_MANAGER_CREATE_SERVICE, SC_STATUS_PROCESS_INFO, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
    SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, SERVICE_CONFIG_FAILURE_ACTIONS,
    SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONTROL_STOP, SERVICE_DELAYED_AUTO_START_INFO,
    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_FAILURE_ACTIONSW,
    SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_START, SERVICE_STATUS,
    SERVICE_STATUS_PROCESS, SERVICE_STOP, SERVICE_WIN32_OWN_PROCESS, SetServiceObjectSecurity,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::Sleep;

use crate::identifiers::{SERVICE_DISPLAY_NAME, SERVICE_NAME, SERVICE_VIRTUAL_ACCOUNT_NAME};
use crate::security_descriptors::{
    OwnedSid, build_service_object_security_descriptor, lookup_account_sid,
};
use crate::service_stop_policy::{
    MARKED_FOR_DELETE_RETRY_INTERVAL_MS, MARKED_FOR_DELETE_RETRY_MS, SERVICE_STOP_POLL_INTERVAL_MS,
    is_retryable_create_error, should_keep_waiting_for_service_stop,
};
use crate::setup_result::SetupResult;
use crate::win32_util::{to_wide_null, wide_null_to_string};

const POLICY_CREATE_ACCOUNT: u32 = 0x0010;
const POLICY_LOOKUP_NAMES: u32 = 0x0800;
const GRANTED_PRIVILEGE: &str = "SeBackupPrivilege";

#[repr(C)]
struct LsaUnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
#[derive(Default)]
struct LsaObjectAttributes {
    length: u32,
    root_directory: *mut core::ffi::c_void,
    object_name: *mut LsaUnicodeString,
    attributes: u32,
    security_descriptor: *mut core::ffi::c_void,
    security_quality_of_service: *mut core::ffi::c_void,
}

type LsaHandle = *mut core::ffi::c_void;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn LsaOpenPolicy(
        system_name: *const LsaUnicodeString,
        object_attributes: *const LsaObjectAttributes,
        desired_access: u32,
        policy_handle: *mut LsaHandle,
    ) -> NTSTATUS;
    fn LsaAddAccountRights(
        policy_handle: LsaHandle,
        account_sid: PSID,
        user_rights: *const LsaUnicodeString,
        count_of_rights: u32,
    ) -> NTSTATUS;
    fn LsaRemoveAccountRights(
        policy_handle: LsaHandle,
        account_sid: PSID,
        all_rights: u8,
        user_rights: *const LsaUnicodeString,
        count_of_rights: u32,
    ) -> NTSTATUS;
    fn LsaClose(object_handle: LsaHandle) -> NTSTATUS;
    fn LsaNtStatusToWinError(status: NTSTATUS) -> u32;
}

/// RAII guard for SCM / Service handles closed via `CloseServiceHandle`.
struct ScHandleGuard(SC_HANDLE);

impl ScHandleGuard {
    fn from_raw(handle: SC_HANDLE) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn as_raw(&self) -> SC_HANDLE {
        self.0
    }
}

impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an open SCM or service handle owned by this guard.
            unsafe {
                CloseServiceHandle(self.0);
            }
        }
    }
}

/// RAII guard for `LSA_HANDLE` closed via `LsaClose`.
struct LsaHandleGuard(LsaHandle);

impl LsaHandleGuard {
    fn open_for_privilege_grant() -> Option<Self> {
        let attrs = LsaObjectAttributes::default();
        let mut handle: LsaHandle = std::ptr::null_mut();
        // SAFETY: `attrs` is zero-initialized and `handle` receives the opened LSA policy.
        let status = unsafe {
            LsaOpenPolicy(
                std::ptr::null(),
                &attrs,
                POLICY_CREATE_ACCOUNT | POLICY_LOOKUP_NAMES,
                &mut handle,
            )
        };
        if status == 0 && !handle.is_null() {
            Some(Self(handle))
        } else {
            None
        }
    }

    fn as_raw(&self) -> LsaHandle {
        self.0
    }
}

impl Drop for LsaHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid LSA handle returned by `LsaOpenPolicy`.
            unsafe {
                LsaClose(self.0);
            }
        }
    }
}

/// Service identity selection for `FastFilesIndexSvc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceAccountType {
    /// `NT SERVICE\FastFilesIndexSvc` (legacy/dev virtual account).
    VirtualAccount,
    /// `LocalSystem` (selected constrained-broker production model).
    LocalSystem,
    /// `NT AUTHORITY\NetworkService`.
    NetworkService,
    /// `NT AUTHORITY\LocalService`.
    LocalService,
    /// Explicit user account managed by SCM.
    NamedUser,
}

/// Account selection and optional username for `ServiceAccountType::NamedUser`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAccountOptions {
    pub account_type: ServiceAccountType,
    pub user_name: String,
}

impl Default for ServiceAccountOptions {
    fn default() -> Self {
        Self {
            account_type: ServiceAccountType::LocalSystem,
            user_name: String::new(),
        }
    }
}

fn make_lsa_string(buf: &mut [u16]) -> LsaUnicodeString {
    // `buf` is NUL-terminated; `Length` excludes the trailing NUL in bytes.
    let char_len = buf.len().saturating_sub(1);
    let byte_len = (char_len * size_of::<u16>()) as u16;
    LsaUnicodeString {
        length: byte_len,
        maximum_length: byte_len.saturating_add(size_of::<u16>() as u16),
        buffer: buf.as_mut_ptr(),
    }
}

fn resolve_account_sid(options: &ServiceAccountOptions) -> Option<OwnedSid> {
    match options.account_type {
        ServiceAccountType::VirtualAccount => lookup_account_sid(SERVICE_VIRTUAL_ACCOUNT_NAME),
        ServiceAccountType::LocalSystem => lookup_account_sid(r"NT AUTHORITY\SYSTEM"),
        ServiceAccountType::NetworkService => lookup_account_sid(r"NT AUTHORITY\NetworkService"),
        ServiceAccountType::LocalService => lookup_account_sid(r"NT AUTHORITY\LocalService"),
        ServiceAccountType::NamedUser => {
            if options.user_name.is_empty() {
                None
            } else {
                lookup_account_sid(&options.user_name)
            }
        }
    }
}

/// Resolves the SCM `lpServiceStartName` for `options`.
/// Returns an empty string when `NamedUser` has an empty `user_name`.
pub fn resolve_service_start_name(options: &ServiceAccountOptions) -> String {
    match options.account_type {
        ServiceAccountType::VirtualAccount => SERVICE_VIRTUAL_ACCOUNT_NAME.to_owned(),
        ServiceAccountType::LocalSystem => "LocalSystem".to_owned(),
        ServiceAccountType::NetworkService => r"NT AUTHORITY\NetworkService".to_owned(),
        ServiceAccountType::LocalService => r"NT AUTHORITY\LocalService".to_owned(),
        ServiceAccountType::NamedUser => options.user_name.clone(),
    }
}

/// Grants `SeBackupPrivilege` to the account selected by `options`.
/// Skips `LocalSystem` (which inherently holds every privilege).
pub fn grant_service_account_privilege(options: &ServiceAccountOptions) -> SetupResult {
    if options.account_type == ServiceAccountType::LocalSystem {
        return SetupResult::ok();
    }
    let Some(account_sid) = resolve_account_sid(options) else {
        return SetupResult::from_last_error();
    };
    let Some(policy) = LsaHandleGuard::open_for_privilege_grant() else {
        return SetupResult::from_last_error();
    };

    let mut priv_buf = to_wide_null(GRANTED_PRIVILEGE);
    let privilege = make_lsa_string(&mut priv_buf);
    // SAFETY: `policy`, `account_sid`, and `privilege` (backed by `priv_buf`) are valid.
    let status =
        unsafe { LsaAddAccountRights(policy.as_raw(), account_sid.as_psid(), &privilege, 1) };
    if status != 0 {
        // SAFETY: `LsaNtStatusToWinError` converts NTSTATUS to Win32 error code.
        return SetupResult::failure(unsafe { LsaNtStatusToWinError(status) });
    }
    SetupResult::ok()
}

/// Revokes `SeBackupPrivilege` from the account selected by `options` (idempotent).
pub fn revoke_service_account_privilege(options: &ServiceAccountOptions) -> SetupResult {
    if options.account_type == ServiceAccountType::LocalSystem {
        return SetupResult::ok();
    }
    let Some(account_sid) = resolve_account_sid(options) else {
        return SetupResult::ok();
    };
    let Some(policy) = LsaHandleGuard::open_for_privilege_grant() else {
        return SetupResult::from_last_error();
    };

    let mut priv_buf = to_wide_null(GRANTED_PRIVILEGE);
    let privilege = make_lsa_string(&mut priv_buf);
    // SAFETY: `policy`, `account_sid`, and `privilege` are valid.
    let status =
        unsafe { LsaRemoveAccountRights(policy.as_raw(), account_sid.as_psid(), 0, &privilege, 1) };
    if status != 0 {
        // SAFETY: `LsaNtStatusToWinError` converts NTSTATUS to Win32 error code.
        let win_error = unsafe { LsaNtStatusToWinError(status) };
        if win_error != ERROR_NOT_FOUND {
            return SetupResult::failure(win_error);
        }
    }
    SetupResult::ok()
}

fn configure_failure_actions(service: SC_HANDLE) -> SetupResult {
    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 30000,
        },
        SC_ACTION {
            Type: SC_ACTION_NONE,
            Delay: 0,
        },
    ];
    let config = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 24 * 60 * 60,
        lpRebootMsg: std::ptr::null_mut(),
        lpCommand: std::ptr::null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `service` is open with `SERVICE_CHANGE_CONFIG | SERVICE_START` and `config` outlives call.
    if unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            (&raw const config) as *const core::ffi::c_void,
        )
    } == 0
    {
        return SetupResult::from_last_error();
    }

    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: 1,
    };
    // SAFETY: `service` is valid and `flag` matches `SERVICE_CONFIG_FAILURE_ACTIONS_FLAG`.
    if unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            (&raw const flag) as *const core::ffi::c_void,
        )
    } == 0
    {
        return SetupResult::from_last_error();
    }

    let delayed_start = SERVICE_DELAYED_AUTO_START_INFO {
        fDelayedAutostart: 1,
    };
    // SAFETY: `service` is valid and `delayed_start` matches `SERVICE_CONFIG_DELAYED_AUTO_START_INFO`.
    if unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
            (&raw const delayed_start) as *const core::ffi::c_void,
        )
    } == 0
    {
        return SetupResult::from_last_error();
    }

    SetupResult::ok()
}

fn apply_service_security_descriptor(service: SC_HANDLE, client_group_sid: PSID) -> SetupResult {
    let Some(descriptor) = build_service_object_security_descriptor(client_group_sid) else {
        return SetupResult::failure(ERROR_INVALID_PARAMETER);
    };
    // SAFETY: `service` is open with `WRITE_DAC` and `descriptor` outlives this call.
    if unsafe {
        SetServiceObjectSecurity(
            service,
            DACL_SECURITY_INFORMATION,
            descriptor.as_security_descriptor_ptr(),
        )
    } == 0
    {
        return SetupResult::from_last_error();
    }
    SetupResult::ok()
}

/// Transactionally registers `FastFilesIndexSvc` with SCM, grants `SeBackupPrivilege`,
/// configures failure actions + delayed auto-start, and applies the query-only client DACL.
/// Any post-create failure rolls back by deleting the service and revoking the privilege grant.
pub fn register_index_service(
    binary_path: &str,
    client_group_sid: PSID,
    options: &ServiceAccountOptions,
) -> SetupResult {
    // SAFETY: Opening local SCM with create-service access.
    let raw_scm = unsafe {
        OpenSCManagerW(
            std::ptr::null(),
            std::ptr::null(),
            SC_MANAGER_CREATE_SERVICE,
        )
    };
    let Some(scm) = ScHandleGuard::from_raw(raw_scm) else {
        return SetupResult::from_last_error();
    };

    let start_name = resolve_service_start_name(options);
    if start_name.is_empty() {
        return SetupResult::failure(ERROR_INVALID_PARAMETER);
    }
    let start_name_wide = to_wide_null(&start_name);
    let scm_start_name = if options.account_type == ServiceAccountType::LocalSystem {
        std::ptr::null()
    } else {
        start_name_wide.as_ptr()
    };

    let quoted_binary = format!("\"{binary_path}\"");
    let wide_service_name = to_wide_null(SERVICE_NAME);
    let wide_display_name = to_wide_null(SERVICE_DISPLAY_NAME);
    let wide_binary = to_wide_null(&quoted_binary);

    // SAFETY: `GetTickCount64` has no preconditions.
    let start_tick = unsafe { GetTickCount64() };
    let mut service_guard: Option<ScHandleGuard> = None;
    let mut create_error = 0u32;

    loop {
        // SAFETY: `scm` is valid and all string pointers are NUL-terminated UTF-16 buffers.
        let raw_service = unsafe {
            CreateServiceW(
                scm.as_raw(),
                wide_service_name.as_ptr(),
                wide_display_name.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                wide_binary.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                scm_start_name,
                std::ptr::null(),
            )
        };
        if let Some(guard) = ScHandleGuard::from_raw(raw_service) {
            service_guard = Some(guard);
            break;
        }
        // SAFETY: Thread-local `GetLastError` read.
        create_error = unsafe { GetLastError() };
        // SAFETY: `GetTickCount64` has no preconditions.
        let elapsed = unsafe { GetTickCount64() }.saturating_sub(start_tick);
        if !is_retryable_create_error(create_error) || elapsed >= MARKED_FOR_DELETE_RETRY_MS {
            break;
        }
        // SAFETY: Sleeping for retry interval.
        unsafe {
            Sleep(MARKED_FOR_DELETE_RETRY_INTERVAL_MS);
        }
    }

    let Some(service) = service_guard else {
        return SetupResult::failure(create_error);
    };

    let mut result = grant_service_account_privilege(options);
    if result.success {
        result = configure_failure_actions(service.as_raw());
    }
    if result.success {
        result = apply_service_security_descriptor(service.as_raw(), client_group_sid);
    }

    if !result.success {
        // SAFETY: Rolling back half-configured service inside transaction.
        unsafe {
            DeleteService(service.as_raw());
        }
        let _ = revoke_service_account_privilege(options);
    }

    result
}

fn options_from_start_name(start_name: &str) -> ServiceAccountOptions {
    if start_name == SERVICE_VIRTUAL_ACCOUNT_NAME {
        ServiceAccountOptions {
            account_type: ServiceAccountType::VirtualAccount,
            user_name: String::new(),
        }
    } else if start_name == r"NT AUTHORITY\NetworkService" {
        ServiceAccountOptions {
            account_type: ServiceAccountType::NetworkService,
            user_name: String::new(),
        }
    } else if start_name == r"NT AUTHORITY\LocalService" {
        ServiceAccountOptions {
            account_type: ServiceAccountType::LocalService,
            user_name: String::new(),
        }
    } else if start_name.is_empty() || start_name == "LocalSystem" {
        ServiceAccountOptions {
            account_type: ServiceAccountType::LocalSystem,
            user_name: String::new(),
        }
    } else {
        ServiceAccountOptions {
            account_type: ServiceAccountType::NamedUser,
            user_name: start_name.to_owned(),
        }
    }
}

/// Queries the live SCM configuration for the account `FastFilesIndexSvc` is
/// currently registered under, or `None` when not registered or unreadable.
pub fn query_index_service_account() -> Option<ServiceAccountOptions> {
    // SAFETY: Opening local SCM with connect permission.
    let raw_scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    let scm = ScHandleGuard::from_raw(raw_scm)?;

    let wide_service_name = to_wide_null(SERVICE_NAME);
    // SAFETY: Opening service with `SERVICE_QUERY_CONFIG`.
    let raw_service = unsafe {
        OpenServiceW(
            scm.as_raw(),
            wide_service_name.as_ptr(),
            SERVICE_QUERY_CONFIG,
        )
    };
    let service = ScHandleGuard::from_raw(raw_service)?;

    let mut needed = 0u32;
    // SAFETY: Probing `QueryServiceConfigW` required buffer size.
    let ok = unsafe { QueryServiceConfigW(service.as_raw(), std::ptr::null_mut(), 0, &mut needed) };
    // SAFETY: Thread-local `GetLastError` read.
    let err = unsafe { GetLastError() };
    if ok == 0 && err != ERROR_INSUFFICIENT_BUFFER {
        return None;
    }

    let word_count = (needed as usize)
        .max(size_of::<QUERY_SERVICE_CONFIGW>())
        .div_ceil(size_of::<u64>());
    let mut aligned_buf = vec![0u64; word_count];
    let buf_bytes = aligned_buf.len() * size_of::<u64>();

    // SAFETY: `aligned_buf` is 8-byte aligned and sized at least `needed` bytes.
    let queried = unsafe {
        QueryServiceConfigW(
            service.as_raw(),
            aligned_buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW,
            buf_bytes as u32,
            &mut needed,
        )
    };
    if queried == 0 {
        return None;
    }

    // SAFETY: `QueryServiceConfigW` populated `QUERY_SERVICE_CONFIGW` at the start of `aligned_buf`.
    let cfg = unsafe { &*(aligned_buf.as_ptr() as *const QUERY_SERVICE_CONFIGW) };
    let start_name = if cfg.lpServiceStartName.is_null() {
        String::new()
    } else {
        // SAFETY: `lpServiceStartName` is a valid NUL-terminated UTF-16 string inside `aligned_buf`.
        let len = unsafe {
            let mut p = cfg.lpServiceStartName;
            let mut count = 0usize;
            while *p != 0 && count < 4096 {
                p = p.add(1);
                count += 1;
            }
            std::slice::from_raw_parts(cfg.lpServiceStartName, count)
        };
        wide_null_to_string(len)
    };

    Some(options_from_start_name(&start_name))
}

/// Stops `FastFilesIndexSvc` (bounded 30s wait), deletes it from SCM, and
/// revokes `SeBackupPrivilege` from the configured account.
pub fn unregister_index_service() -> SetupResult {
    // SAFETY: Opening local SCM with connect permission.
    let raw_scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = ScHandleGuard::from_raw(raw_scm) else {
        return SetupResult::from_last_error();
    };

    let wide_service_name = to_wide_null(SERVICE_NAME);
    // SAFETY: Opening service for stop, delete, and status polling.
    let raw_service = unsafe {
        OpenServiceW(
            scm.as_raw(),
            wide_service_name.as_ptr(),
            SERVICE_STOP | DELETE | SERVICE_QUERY_STATUS,
        )
    };
    let Some(service) = ScHandleGuard::from_raw(raw_service) else {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        return if err == ERROR_SERVICE_DOES_NOT_EXIST {
            SetupResult::ok()
        } else {
            SetupResult::failure(err)
        };
    };

    let prior_options = query_index_service_account();

    let mut status = SERVICE_STATUS::default();
    // SAFETY: Sending stop control; failure (e.g., already stopped) is handled via polling below.
    unsafe {
        ControlService(service.as_raw(), SERVICE_CONTROL_STOP, &mut status);
    }

    // SAFETY: `GetTickCount64` has no preconditions.
    let start_tick = unsafe { GetTickCount64() };
    loop {
        // SAFETY: `GetTickCount64` has no preconditions.
        let elapsed = unsafe { GetTickCount64() }.saturating_sub(start_tick);
        if !should_keep_waiting_for_service_stop(status.dwCurrentState, elapsed) {
            break;
        }
        // SAFETY: Sleeping for poll interval.
        unsafe {
            Sleep(SERVICE_STOP_POLL_INTERVAL_MS);
        }
        let mut polled = SERVICE_STATUS_PROCESS::default();
        let mut bytes_needed = 0u32;
        // SAFETY: `polled` matches `SC_STATUS_PROCESS_INFO`.
        let ok = unsafe {
            QueryServiceStatusEx(
                service.as_raw(),
                SC_STATUS_PROCESS_INFO,
                (&raw mut polled) as *mut u8,
                size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut bytes_needed,
            )
        };
        if ok == 0 {
            break;
        }
        status.dwCurrentState = polled.dwCurrentState;
    }

    // SAFETY: `service` is open with `DELETE`.
    let deleted = unsafe { DeleteService(service.as_raw()) };
    if deleted == 0 {
        return SetupResult::from_last_error();
    }

    drop(service);
    drop(scm);

    if let Some(options) = prior_options {
        let _ = revoke_service_account_privilege(&options);
    }
    SetupResult::ok()
}

/// Re-applies failure actions and the query-only SCM security descriptor on upgrade.
pub fn reapply_index_service_security(client_group_sid: PSID) -> SetupResult {
    // SAFETY: Opening local SCM with connect permission.
    let raw_scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = ScHandleGuard::from_raw(raw_scm) else {
        return SetupResult::from_last_error();
    };

    let wide_service_name = to_wide_null(SERVICE_NAME);
    // `SERVICE_START` is required by Windows when setting `SC_ACTION_RESTART`.
    // SAFETY: Opening service for DACL and config updates.
    let raw_service = unsafe {
        OpenServiceW(
            scm.as_raw(),
            wide_service_name.as_ptr(),
            windows_sys::Win32::Storage::FileSystem::WRITE_DAC
                | SERVICE_CHANGE_CONFIG
                | SERVICE_START,
        )
    };
    let Some(service) = ScHandleGuard::from_raw(raw_service) else {
        return SetupResult::from_last_error();
    };

    let mut result = configure_failure_actions(service.as_raw());
    if result.success {
        result = apply_service_security_descriptor(service.as_raw(), client_group_sid);
    }
    result
}
