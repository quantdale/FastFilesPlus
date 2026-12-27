//! Process token privilege management (`SeBackupPrivilege`), token diagnostics,
//! and raw-volume / USN journal probes.

use std::mem::size_of;
use std::os::windows::io::AsRawHandle;

use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
    serialize_diagnostic_event,
};
use ff_setup::hardened_directory::{ensure_hardened_directory, open_confined_log_file};
use windows_sys::Win32::Foundation::{
    ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, GENERIC_READ, GetLastError, HANDLE, LUID, LocalFree,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LookupAccountSidW, LookupPrivilegeValueW,
    SE_BACKUP_NAME, SE_MANAGE_VOLUME_NAME, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SE_SECURITY_NAME,
    SID_NAME_USE, TOKEN_ADJUST_PRIVILEGES, TOKEN_GROUPS, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER,
    TokenGroups, TokenPrivileges, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    WriteFile,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::volume_enumeration::enumerate_fixed_ntfs_volumes;
use crate::win32_util::{
    Win32Handle, get_program_data_fastfiles_dir, to_wide_null, wide_null_to_string,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivilegeFlag {
    pub name: String,
    pub held: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenGroupContext {
    pub administrators: bool,
    pub local_system: bool,
    pub backup_operators: bool,
    pub authenticated_users: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenPrivilegeState {
    pub backup_privilege_held: bool,
    pub backup_privilege_enabled: bool,
    pub account_name: String,
    pub account_sid: String,
    pub groups: TokenGroupContext,
    pub privileges: Vec<PrivilegeFlag>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawVolumeOpenOutcome {
    PrivilegeAbsent,
    PrivilegePresentNotEnabled,
    EnabledButDenied,
    Succeeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateMatrixOutcome {
    PrivilegeAbsent,
    PrivilegePresentNotEnabled,
    OpenDenied,
    OpenSucceededJournalSucceeded,
    OpenSucceededJournalFailed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateMatrixRow {
    pub candidate_id: String,
    pub privilege_name: String,
    pub volume_path: String,
    pub token_state: TokenPrivilegeState,
    pub privilege_held: bool,
    pub privilege_enabled: bool,
    pub volume_opened: bool,
    pub volume_open_error: u32,
    pub journal_queried: bool,
    pub journal_query_error: u32,
    pub journal_read: bool,
    pub journal_read_error: u32,
    pub registration_order: u32,
    pub outcome: Option<CandidateMatrixOutcome>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackupPrivilegeProbeResult {
    pub privilege_enabled: bool,
    pub volume_found: bool,
    pub volume_opened: bool,
    pub journal_queried: bool,
    pub drive_letter: Option<char>,
    pub volume_open_error: u32,
    pub journal_query_error: u32,
}

/// Enables an arbitrary named privilege on the current process token.
pub fn ensure_privilege_enabled(privilege_name: &str) -> bool {
    let mut raw_token: HANDLE = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle; `raw_token` receives the token.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut raw_token,
        )
    } == 0
    {
        return false;
    }
    let Some(token) = Win32Handle::from_raw(raw_token) else {
        return false;
    };

    let wide_priv = to_wide_null(privilege_name);
    let mut luid = LUID::default();
    // SAFETY: `wide_priv` is NUL-terminated and `luid` is a valid out-pointer.
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), wide_priv.as_ptr(), &mut luid) } == 0 {
        return false;
    }

    let mut tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        ..Default::default()
    };
    tp.Privileges[0].Luid = luid;
    tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;

    // SAFETY: `token` is open with `TOKEN_ADJUST_PRIVILEGES`, `tp` has `PrivilegeCount == 1`.
    let adjusted = unsafe {
        AdjustTokenPrivileges(
            token.as_raw(),
            0,
            &tp,
            size_of::<TOKEN_PRIVILEGES>() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    // SAFETY: Thread-local `GetLastError` read.
    let err = unsafe { GetLastError() };
    adjusted != 0 && err != ERROR_NOT_ALL_ASSIGNED
}

/// Enables `SeBackupPrivilege` on the current process token.
pub fn ensure_backup_privilege_enabled() -> bool {
    ensure_privilege_enabled("SeBackupPrivilege")
}

fn wide_ptr_to_name(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: `SE_*_NAME` constants are static NUL-terminated UTF-16 strings.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        wide_null_to_string(std::slice::from_raw_parts(ptr, len + 1))
    }
}

/// Captures candidate privilege states, elevated-group context, and `TokenUser` SID/name.
pub fn capture_token_privilege_state() -> TokenPrivilegeState {
    let mut state = TokenPrivilegeState::default();

    let mut raw_token: HANDLE = std::ptr::null_mut();
    // SAFETY: Opening current process token with `TOKEN_QUERY`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
        return state;
    }
    let Some(token) = Win32Handle::from_raw(raw_token) else {
        return state;
    };

    let candidate_names = [
        wide_ptr_to_name(SE_BACKUP_NAME),
        wide_ptr_to_name(SE_RESTORE_NAME),
        wide_ptr_to_name(SE_MANAGE_VOLUME_NAME),
        wide_ptr_to_name(SE_SECURITY_NAME),
    ];
    let mut candidate_luids = [(LUID::default(), false); 4];
    for (idx, name) in candidate_names.iter().enumerate() {
        let wide = to_wide_null(name);
        let mut luid = LUID::default();
        // SAFETY: `wide` is NUL-terminated and `luid` is writable.
        let ok = unsafe { LookupPrivilegeValueW(std::ptr::null(), wide.as_ptr(), &mut luid) } != 0;
        candidate_luids[idx] = (luid, ok);
    }

    let mut priv_bytes = 0u32;
    // SAFETY: Probing required `TokenPrivileges` buffer length.
    unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenPrivileges,
            std::ptr::null_mut(),
            0,
            &mut priv_bytes,
        );
    }
    if priv_bytes >= size_of::<u32>() as u32 {
        let word_count = (priv_bytes as usize).div_ceil(size_of::<u64>());
        let mut words = vec![0u64; word_count];
        // SAFETY: `words` is 8-byte aligned and sized at least `priv_bytes` bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw(),
                TokenPrivileges,
                words.as_mut_ptr() as *mut core::ffi::c_void,
                priv_bytes,
                &mut priv_bytes,
            )
        };
        if ok != 0 {
            // SAFETY: `GetTokenInformation` wrote a `TOKEN_PRIVILEGES` header + entries into `words`.
            let tp = unsafe { &*(words.as_ptr() as *const TOKEN_PRIVILEGES) };
            // SAFETY: `tp.Privileges` holds `tp.PrivilegeCount` entries inside `words`.
            let entries = unsafe {
                std::slice::from_raw_parts(tp.Privileges.as_ptr(), tp.PrivilegeCount as usize)
            };
            for entry in entries {
                for (idx, (luid, known)) in candidate_luids.iter().enumerate() {
                    if *known
                        && entry.Luid.LowPart == luid.LowPart
                        && entry.Luid.HighPart == luid.HighPart
                    {
                        let enabled = (entry.Attributes & SE_PRIVILEGE_ENABLED) != 0;
                        state.privileges.push(PrivilegeFlag {
                            name: candidate_names[idx].clone(),
                            held: true,
                            enabled,
                        });
                        if idx == 0 {
                            state.backup_privilege_held = true;
                            state.backup_privilege_enabled = enabled;
                        }
                        break;
                    }
                }
            }
        }
    }

    let mut group_bytes = 0u32;
    // SAFETY: Probing required `TokenGroups` buffer length.
    unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenGroups,
            std::ptr::null_mut(),
            0,
            &mut group_bytes,
        );
    }
    let mut group_sids = Vec::new();
    if group_bytes >= size_of::<TOKEN_GROUPS>() as u32 {
        let word_count = (group_bytes as usize).div_ceil(size_of::<u64>());
        let mut words = vec![0u64; word_count];
        // SAFETY: `words` is 8-byte aligned and sized at least `group_bytes` bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw(),
                TokenGroups,
                words.as_mut_ptr() as *mut core::ffi::c_void,
                group_bytes,
                &mut group_bytes,
            )
        };
        if ok != 0 {
            // SAFETY: `GetTokenInformation` wrote `TOKEN_GROUPS` into `words`.
            let tg = unsafe { &*(words.as_ptr() as *const TOKEN_GROUPS) };
            // SAFETY: `tg.Groups` holds `tg.GroupCount` entries inside `words`.
            let groups =
                unsafe { std::slice::from_raw_parts(tg.Groups.as_ptr(), tg.GroupCount as usize) };
            for g in groups {
                let mut sid_text: *mut u16 = std::ptr::null_mut();
                // SAFETY: `g.Sid` is a valid SID pointer inside `words`; `sid_text` is freed via `LocalFree`.
                if unsafe { ConvertSidToStringSidW(g.Sid, &mut sid_text) } != 0
                    && !sid_text.is_null()
                {
                    group_sids.push(wide_ptr_to_name(sid_text));
                    // SAFETY: `sid_text` was allocated by `ConvertSidToStringSidW`.
                    unsafe {
                        LocalFree(sid_text as *mut core::ffi::c_void);
                    }
                }
            }
        }
    }
    state.groups = classify_token_groups(&group_sids);

    let mut user_bytes = 0u32;
    // SAFETY: Probing required `TokenUser` buffer length.
    unsafe {
        GetTokenInformation(
            token.as_raw(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut user_bytes,
        );
    }
    if user_bytes >= size_of::<TOKEN_USER>() as u32 {
        let word_count = (user_bytes as usize).div_ceil(size_of::<u64>());
        let mut words = vec![0u64; word_count];
        // SAFETY: `words` is 8-byte aligned and sized at least `user_bytes` bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw(),
                TokenUser,
                words.as_mut_ptr() as *mut core::ffi::c_void,
                user_bytes,
                &mut user_bytes,
            )
        };
        if ok != 0 {
            // SAFETY: `GetTokenInformation` wrote `TOKEN_USER` into `words`.
            let tu = unsafe { &*(words.as_ptr() as *const TOKEN_USER) };
            let mut sid_text: *mut u16 = std::ptr::null_mut();
            // SAFETY: `tu.User.Sid` is a valid SID pointer inside `words`.
            if unsafe { ConvertSidToStringSidW(tu.User.Sid, &mut sid_text) } != 0
                && !sid_text.is_null()
            {
                state.account_sid = wide_ptr_to_name(sid_text);
                // SAFETY: `sid_text` was allocated by `ConvertSidToStringSidW`.
                unsafe {
                    LocalFree(sid_text as *mut core::ffi::c_void);
                }
            }

            let mut name_chars = 0u32;
            let mut domain_chars = 0u32;
            let mut sid_use: SID_NAME_USE = 0;
            // SAFETY: Probing account/domain buffer sizes for `tu.User.Sid`.
            unsafe {
                LookupAccountSidW(
                    std::ptr::null(),
                    tu.User.Sid,
                    std::ptr::null_mut(),
                    &mut name_chars,
                    std::ptr::null_mut(),
                    &mut domain_chars,
                    &mut sid_use,
                );
            }
            if name_chars > 0 {
                let mut name_buf = vec![0u16; name_chars as usize + 1];
                let mut domain_buf = vec![0u16; domain_chars as usize + 1];
                let mut n_cap = name_buf.len() as u32;
                let mut d_cap = domain_buf.len() as u32;
                // SAFETY: Buffers are sized `name_chars + 1` and `domain_chars + 1`.
                let ok_lookup = unsafe {
                    LookupAccountSidW(
                        std::ptr::null(),
                        tu.User.Sid,
                        name_buf.as_mut_ptr(),
                        &mut n_cap,
                        domain_buf.as_mut_ptr(),
                        &mut d_cap,
                        &mut sid_use,
                    )
                };
                if ok_lookup != 0 {
                    let acct = wide_null_to_string(&name_buf);
                    let dom = wide_null_to_string(&domain_buf);
                    state.account_name = if dom.is_empty() {
                        acct
                    } else {
                        format!("{dom}\\{acct}")
                    };
                }
            }
        }
    }

    state
}

#[must_use]
pub const fn classify_raw_volume_open(
    token_state: &TokenPrivilegeState,
    opened: bool,
    _error_code: u32,
) -> RawVolumeOpenOutcome {
    if !token_state.backup_privilege_held {
        RawVolumeOpenOutcome::PrivilegeAbsent
    } else if !token_state.backup_privilege_enabled {
        RawVolumeOpenOutcome::PrivilegePresentNotEnabled
    } else if opened {
        RawVolumeOpenOutcome::Succeeded
    } else {
        RawVolumeOpenOutcome::EnabledButDenied
    }
}

#[must_use]
pub const fn raw_volume_open_outcome_name(outcome: RawVolumeOpenOutcome) -> &'static str {
    match outcome {
        RawVolumeOpenOutcome::PrivilegeAbsent => "privilege-absent",
        RawVolumeOpenOutcome::PrivilegePresentNotEnabled => "privilege-present-not-enabled",
        RawVolumeOpenOutcome::EnabledButDenied => "enabled-but-denied",
        RawVolumeOpenOutcome::Succeeded => "succeeded",
    }
}

pub fn log_raw_volume_open_diagnostic(
    volume_path: &str,
    token_state: &TokenPrivilegeState,
    outcome: RawVolumeOpenOutcome,
    error_code: u32,
) {
    let mut event = DiagnosticEvent {
        category: DiagnosticCategory::IndexingError,
        code: DiagnosticCode::RawVolumeOpen,
        path: volume_path.to_owned(),
        state: "raw-volume-open".to_owned(),
        outcome: raw_volume_open_outcome_name(outcome).to_owned(),
        account_name: token_state.account_name.clone(),
        account_sid: token_state.account_sid.clone(),
        privilege_held: token_state.backup_privilege_held,
        privilege_enabled: token_state.backup_privilege_enabled,
        error_code,
        ..Default::default()
    };
    event.group_context = format_group_context(&token_state.groups);
    let _ = append_diagnostic(&event, DiagnosticFormat::Text);
}

#[must_use]
pub fn classify_token_groups(group_sids: &[String]) -> TokenGroupContext {
    let mut context = TokenGroupContext::default();
    for sid in group_sids {
        match sid.as_str() {
            "S-1-5-32-544" => context.administrators = true,
            "S-1-5-18" => context.local_system = true,
            "S-1-5-32-551" => context.backup_operators = true,
            "S-1-5-11" => context.authenticated_users = true,
            _ => {}
        }
    }
    context
}

#[must_use]
pub fn format_group_context(groups: &TokenGroupContext) -> String {
    format!(
        "admins={};system={};backupOps={};authUsers={}",
        u8::from(groups.administrators),
        u8::from(groups.local_system),
        u8::from(groups.backup_operators),
        u8::from(groups.authenticated_users),
    )
}

#[must_use]
pub const fn classify_candidate_matrix_row(
    privilege_held: bool,
    privilege_enabled: bool,
    volume_opened: bool,
    journal_queried: bool,
) -> CandidateMatrixOutcome {
    if !privilege_held {
        CandidateMatrixOutcome::PrivilegeAbsent
    } else if !privilege_enabled {
        CandidateMatrixOutcome::PrivilegePresentNotEnabled
    } else if !volume_opened {
        CandidateMatrixOutcome::OpenDenied
    } else if !journal_queried {
        CandidateMatrixOutcome::OpenSucceededJournalFailed
    } else {
        CandidateMatrixOutcome::OpenSucceededJournalSucceeded
    }
}

#[must_use]
pub const fn candidate_matrix_outcome_name(outcome: CandidateMatrixOutcome) -> &'static str {
    match outcome {
        CandidateMatrixOutcome::PrivilegeAbsent => "privilege-absent",
        CandidateMatrixOutcome::PrivilegePresentNotEnabled => "privilege-present-not-enabled",
        CandidateMatrixOutcome::OpenDenied => "open-denied",
        CandidateMatrixOutcome::OpenSucceededJournalFailed => "open-succeeded-journal-failed",
        CandidateMatrixOutcome::OpenSucceededJournalSucceeded => "open-succeeded-journal-succeeded",
    }
}

pub fn capture_candidate_matrix_row(
    candidate_id: &str,
    privilege_name: &str,
    drive_letter: char,
    registration_order: u32,
) -> CandidateMatrixRow {
    let volume_path = format!(r"\\.\{}:", drive_letter.to_ascii_uppercase());
    let mut row = CandidateMatrixRow {
        candidate_id: candidate_id.to_owned(),
        privilege_name: privilege_name.to_owned(),
        volume_path: volume_path.clone(),
        registration_order,
        ..Default::default()
    };

    let _ = ensure_privilege_enabled(privilege_name);
    row.token_state = capture_token_privilege_state();
    for flag in &row.token_state.privileges {
        if flag.name.eq_ignore_ascii_case(privilege_name) {
            row.privilege_held = flag.held;
            row.privilege_enabled = flag.enabled;
            break;
        }
    }

    let wide_vol = to_wide_null(&volume_path);
    // SAFETY: Opening raw volume handle with `FILE_FLAG_BACKUP_SEMANTICS`.
    let raw_handle = unsafe {
        CreateFileW(
            wide_vol.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if let Some(handle) = Win32Handle::from_raw(raw_handle) {
        row.volume_opened = true;
        row.volume_open_error = ERROR_SUCCESS;

        let mut journal_data = USN_JOURNAL_DATA_V0::default();
        let mut bytes_returned = 0u32;
        // SAFETY: `handle` is open; `journal_data` matches `FSCTL_QUERY_USN_JOURNAL`.
        let queried = unsafe {
            DeviceIoControl(
                handle.as_raw(),
                FSCTL_QUERY_USN_JOURNAL,
                std::ptr::null(),
                0,
                (&raw mut journal_data) as *mut core::ffi::c_void,
                size_of::<USN_JOURNAL_DATA_V0>() as u32,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        } != 0;
        row.journal_queried = queried;
        row.journal_query_error = if queried {
            ERROR_SUCCESS
        } else {
            // SAFETY: Thread-local `GetLastError` read.
            unsafe { GetLastError() }
        };

        if queried {
            let read_req = READ_USN_JOURNAL_DATA_V0 {
                StartUsn: journal_data.NextUsn,
                ReasonMask: 0xFFFF_FFFF,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                BytesToWaitFor: 0,
                UsnJournalID: journal_data.UsnJournalID,
            };
            let mut read_buf = vec![0u8; 4096];
            let mut read_bytes = 0u32;
            // SAFETY: `handle` is open and `read_req` / `read_buf` match `FSCTL_READ_USN_JOURNAL`.
            let read_ok = unsafe {
                DeviceIoControl(
                    handle.as_raw(),
                    FSCTL_READ_USN_JOURNAL,
                    (&raw const read_req) as *const core::ffi::c_void,
                    size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                    read_buf.as_mut_ptr() as *mut core::ffi::c_void,
                    read_buf.len() as u32,
                    &mut read_bytes,
                    std::ptr::null_mut(),
                )
            } != 0;
            row.journal_read = read_ok;
            row.journal_read_error = if read_ok {
                ERROR_SUCCESS
            } else {
                // SAFETY: Thread-local `GetLastError` read.
                unsafe { GetLastError() }
            };
        }
    } else {
        row.volume_opened = false;
        // SAFETY: Thread-local `GetLastError` read.
        row.volume_open_error = unsafe { GetLastError() };
    }

    row.outcome = Some(classify_candidate_matrix_row(
        row.privilege_held,
        row.privilege_enabled,
        row.volume_opened,
        row.journal_queried,
    ));
    row
}

pub fn log_candidate_matrix_row(row: &CandidateMatrixRow) {
    let outcome_str = row
        .outcome
        .map_or("unknown", candidate_matrix_outcome_name)
        .to_owned();
    let event = DiagnosticEvent {
        category: DiagnosticCategory::IndexingError,
        code: DiagnosticCode::CandidateMatrix,
        path: row.volume_path.clone(),
        state: "candidate-matrix".to_owned(),
        outcome: outcome_str,
        account_name: row.token_state.account_name.clone(),
        account_sid: row.token_state.account_sid.clone(),
        privilege_held: row.privilege_held,
        privilege_enabled: row.privilege_enabled,
        error_code: row.volume_open_error,
        candidate_id: row.candidate_id.clone(),
        privilege_name: row.privilege_name.clone(),
        group_context: format_group_context(&row.token_state.groups),
        journal_queried: row.journal_queried,
        journal_query_error: row.journal_query_error,
        journal_read: row.journal_read,
        journal_read_error: row.journal_read_error,
        registration_order: row.registration_order,
        ..Default::default()
    };
    let _ = append_diagnostic(&event, DiagnosticFormat::Text);
}

/// Probes whether `SeBackupPrivilege` is enabled and able to open a fixed NTFS
/// volume and query its USN journal.
pub fn probe_backup_privilege_sufficiency() -> BackupPrivilegeProbeResult {
    let mut result = BackupPrivilegeProbeResult::default();
    let _ = ensure_backup_privilege_enabled();
    let token_state = capture_token_privilege_state();
    result.privilege_enabled = token_state.backup_privilege_enabled;
    if !result.privilege_enabled {
        return result;
    }

    let volumes = enumerate_fixed_ntfs_volumes();
    let Some(first) = volumes.first() else {
        return result;
    };
    result.volume_found = true;
    let letter = char::from(u8::try_from(first.drive_letter).unwrap_or(0));
    result.drive_letter = Some(letter);

    let volume_path = format!(r"\\.\{letter}:");
    let wide_vol = to_wide_null(&volume_path);
    // SAFETY: Opening raw volume handle with `FILE_FLAG_BACKUP_SEMANTICS`.
    let raw_handle = unsafe {
        CreateFileW(
            wide_vol.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    let Some(handle) = Win32Handle::from_raw(raw_handle) else {
        // SAFETY: Thread-local `GetLastError` read.
        result.volume_open_error = unsafe { GetLastError() };
        return result;
    };
    result.volume_opened = true;

    let mut journal_data = USN_JOURNAL_DATA_V0::default();
    let mut bytes_returned = 0u32;
    // SAFETY: `handle` is open; `journal_data` matches `FSCTL_QUERY_USN_JOURNAL`.
    let queried = unsafe {
        DeviceIoControl(
            handle.as_raw(),
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            (&raw mut journal_data) as *mut core::ffi::c_void,
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    } != 0;
    result.journal_queried = queried;
    result.journal_query_error = if queried {
        ERROR_SUCCESS
    } else {
        // SAFETY: Thread-local `GetLastError` read.
        unsafe { GetLastError() }
    };
    result
}

pub fn verify_backup_privilege_sufficiency() {
    let result = probe_backup_privilege_sufficiency();
    if !result.privilege_enabled {
        eprintln!(
            "FastFilesIndexSvc: [privilege-check] SeBackupPrivilege is not held/enabled -- skipping (task 7.1 check)"
        );
        return;
    }
    let Some(letter) = result.drive_letter else {
        eprintln!(
            "FastFilesIndexSvc: [privilege-check] no fixed NTFS volume found to test against"
        );
        return;
    };
    let volume_path = format!(r"\\.\{letter}:");
    if !result.volume_opened {
        eprintln!(
            "FastFilesIndexSvc: [privilege-check] FAIL -- could not open raw volume handle for {volume_path} (error {})",
            result.volume_open_error
        );
        return;
    }
    if result.journal_queried {
        eprintln!(
            "FastFilesIndexSvc: [privilege-check] PASS -- SeBackupPrivilege alone opened {volume_path} and queried its USN journal"
        );
    } else {
        eprintln!(
            "FastFilesIndexSvc: [privilege-check] volume handle opened, but FSCTL_QUERY_USN_JOURNAL failed (error {}) for {volume_path}",
            result.journal_query_error
        );
    }
}

pub fn log_startup_token_diagnostic() {
    let token_state = capture_token_privilege_state();
    let event = DiagnosticEvent {
        category: DiagnosticCategory::VolumeStateTransition,
        code: DiagnosticCode::StartupToken,
        state: "startup-token".to_owned(),
        outcome: if token_state.backup_privilege_enabled {
            "backup-privilege-ready"
        } else {
            "backup-privilege-unavailable"
        }
        .to_owned(),
        account_name: token_state.account_name.clone(),
        account_sid: token_state.account_sid.clone(),
        privilege_held: token_state.backup_privilege_held,
        privilege_enabled: token_state.backup_privilege_enabled,
        group_context: format_group_context(&token_state.groups),
        ..Default::default()
    };
    let _ = append_diagnostic(&event, DiagnosticFormat::Text);

    if let Some(base_dir) = get_program_data_fastfiles_dir()
        && ensure_hardened_directory(&base_dir, true)
    {
        let log_dir = base_dir.join("Logs");
        if let Some(file) = open_confined_log_file(&log_dir, "service.log", true) {
            let line = format!(
                "{}\r\n",
                serialize_diagnostic_event(&event, DiagnosticFormat::Text)
            );
            let bytes = line.as_bytes();
            if let Ok(len) = u32::try_from(bytes.len()) {
                let mut written = 0u32;
                // SAFETY: `file` is open with `FILE_APPEND_DATA` and `bytes` is valid.
                unsafe {
                    let _ = WriteFile(
                        file.as_raw_handle(),
                        bytes.as_ptr(),
                        len,
                        &mut written,
                        std::ptr::null_mut(),
                    );
                }
            }
        }
    }

    eprintln!(
        "FastFilesIndexSvc: [startup-token] account={} sid={} backup={} groups=[{}]",
        token_state.account_name,
        token_state.account_sid,
        if token_state.backup_privilege_enabled {
            "held-enabled"
        } else {
            "not-enabled"
        },
        format_group_context(&token_state.groups),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_and_matrix_classification() {
        let ctx = classify_token_groups(&["S-1-5-32-544".to_owned(), "S-1-5-11".to_owned()]);
        assert!(ctx.administrators);
        assert!(!ctx.local_system);
        assert!(!ctx.backup_operators);
        assert!(ctx.authenticated_users);
        assert_eq!(
            format_group_context(&ctx),
            "admins=1;system=0;backupOps=0;authUsers=1"
        );

        assert_eq!(
            classify_candidate_matrix_row(false, false, false, false),
            CandidateMatrixOutcome::PrivilegeAbsent
        );
        assert_eq!(
            classify_candidate_matrix_row(true, false, false, false),
            CandidateMatrixOutcome::PrivilegePresentNotEnabled
        );
        assert_eq!(
            classify_candidate_matrix_row(true, true, false, false),
            CandidateMatrixOutcome::OpenDenied
        );
        assert_eq!(
            classify_candidate_matrix_row(true, true, true, false),
            CandidateMatrixOutcome::OpenSucceededJournalFailed
        );
        assert_eq!(
            classify_candidate_matrix_row(true, true, true, true),
            CandidateMatrixOutcome::OpenSucceededJournalSucceeded
        );
    }
}
