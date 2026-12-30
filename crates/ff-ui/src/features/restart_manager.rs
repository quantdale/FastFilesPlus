//! Restart Manager lock attribution for sharing/lock failures
//! (`RestartManagerAttribution.*`).

use std::collections::HashSet;

use ff_protocol::windows_path::{
    case_insensitive_path_less, normalize_windows_path_for_prefix_match, windows_path_equal,
};
use ff_ui_win32::util::{from_wide_null, to_wide_null};
use windows::Win32::Foundation::{
    ERROR_LOCK_VIOLATION, ERROR_MORE_DATA, ERROR_SHARING_VIOLATION, ERROR_SUCCESS,
    STG_E_LOCKVIOLATION, STG_E_SHAREVIOLATION,
};
use windows::Win32::System::RestartManager::{
    CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRebootReasonNone,
    RmRegisterResources, RmStartSession,
};
use windows::Win32::UI::Shell::{
    COPYENGINE_E_SHARING_VIOLATION_DEST, COPYENGINE_E_SHARING_VIOLATION_SRC,
};
use windows_core::PCWSTR;

/// Maximum number of paths registered with Restart Manager in a single query.
pub const K_MAX_RESTART_MANAGER_PATHS: usize = 16;

const K_COPYENGINE_E_SHARING_VIOLATION_SRC: i32 = COPYENGINE_E_SHARING_VIOLATION_SRC.0;
const K_COPYENGINE_E_SHARING_VIOLATION_DEST: i32 = COPYENGINE_E_SHARING_VIOLATION_DEST.0;

const fn hresult_from_win32(err: u32) -> i32 {
    if err == 0 {
        0
    } else {
        ((err & 0x0000_FFFF) | (7 << 16) | 0x8000_0000) as i32
    }
}

/// Process holding an active file lock discovered via Restart Manager.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LockHolderProcess {
    pub pid: u32,
    pub app_name: String,
}

/// Result of a Restart Manager lock-attribution query.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LockAttributionResult {
    pub queried: bool,
    pub truncated_path_list: bool,
    pub processes: Vec<LockHolderProcess>,
}

/// Namespace facade exported as `RestartManagerAttribution`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RestartManagerAttribution;

impl RestartManagerAttribution {
    #[must_use]
    pub const fn is_lock_sharing_error_code(hr_or_win32: i32) -> bool {
        is_lock_sharing_error_code(hr_or_win32)
    }

    #[must_use]
    pub fn query_locking_processes(locked_paths: &[String]) -> LockAttributionResult {
        query_locking_processes(locked_paths)
    }

    #[must_use]
    pub fn format_lock_attribution_message(result: &LockAttributionResult) -> String {
        format_lock_attribution_message(result)
    }
}

/// Returns `true` when `hr_or_win32` represents a Win32/COM/Shell sharing or lock violation.
#[must_use]
pub const fn is_lock_sharing_error_code(hr_or_win32: i32) -> bool {
    hr_or_win32 == ERROR_SHARING_VIOLATION.0 as i32
        || hr_or_win32 == ERROR_LOCK_VIOLATION.0 as i32
        || hr_or_win32 == hresult_from_win32(ERROR_SHARING_VIOLATION.0)
        || hr_or_win32 == hresult_from_win32(ERROR_LOCK_VIOLATION.0)
        || hr_or_win32 == STG_E_SHAREVIOLATION.0
        || hr_or_win32 == STG_E_LOCKVIOLATION.0
        || hr_or_win32 == K_COPYENGINE_E_SHARING_VIOLATION_SRC
        || hr_or_win32 == K_COPYENGINE_E_SHARING_VIOLATION_DEST
}

struct RmSessionGuard {
    handle: u32,
}

impl Drop for RmSessionGuard {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was returned by a successful `RmStartSession` call.
        unsafe {
            let _ = RmEndSession(self.handle);
        }
    }
}

/// Queries Windows Restart Manager for processes holding locks on up to
/// [`K_MAX_RESTART_MANAGER_PATHS`] deduplicated paths.
#[must_use]
pub fn query_locking_processes(locked_paths: &[String]) -> LockAttributionResult {
    let mut result = LockAttributionResult::default();
    let mut unique_paths: Vec<String> =
        Vec::with_capacity(locked_paths.len().min(K_MAX_RESTART_MANAGER_PATHS));

    for raw in locked_paths {
        if raw.is_empty() {
            continue;
        }
        let normalized = normalize_windows_path_for_prefix_match(raw);
        if normalized.is_empty() {
            continue;
        }
        let dup = unique_paths.binary_search_by(|existing| {
            if windows_path_equal(existing, &normalized) {
                std::cmp::Ordering::Equal
            } else if case_insensitive_path_less(existing, &normalized) {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        });
        if let Err(insert_idx) = dup {
            if unique_paths.len() >= K_MAX_RESTART_MANAGER_PATHS {
                result.truncated_path_list = true;
                break;
            }
            unique_paths.insert(insert_idx, normalized);
        }
    }

    if unique_paths.is_empty() {
        return result;
    }

    let mut session_handle: u32 = 0;
    let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
    // SAFETY: `session_handle` and `session_key` are valid writable buffers sized per Restart Manager docs.
    let start_err = unsafe {
        RmStartSession(
            &raw mut session_handle,
            Some(0),
            windows_core::PWSTR(session_key.as_mut_ptr()),
        )
    };
    result.queried = true;
    if start_err != ERROR_SUCCESS {
        return result;
    }
    let _guard = RmSessionGuard {
        handle: session_handle,
    };

    let wide_paths: Vec<Vec<u16>> = unique_paths.iter().map(|p| to_wide_null(p)).collect();
    let resource_ptrs: Vec<PCWSTR> = wide_paths.iter().map(|w| PCWSTR(w.as_ptr())).collect();
    // SAFETY: `resource_ptrs` holds valid NUL-terminated UTF-16 pointers alive for the duration of `RmRegisterResources`.
    let reg_err = unsafe { RmRegisterResources(session_handle, Some(&resource_ptrs), None, None) };
    if reg_err != ERROR_SUCCESS {
        return result;
    }

    let mut proc_info_needed: u32 = 0;
    let mut proc_info_count: u32 = 0;
    let mut reboot_reasons: u32 = RmRebootReasonNone.0 as u32;
    let mut proc_infos: Vec<RM_PROCESS_INFO> = Vec::new();
    let mut list_err = ERROR_SUCCESS;

    for _ in 0..4 {
        proc_info_count = proc_infos.len() as u32;
        let buf_ptr = if proc_infos.is_empty() {
            None
        } else {
            Some(proc_infos.as_mut_ptr())
        };
        // SAFETY: `buf_ptr` (when `Some`) points to `proc_info_count` allocated `RM_PROCESS_INFO` entries.
        list_err = unsafe {
            RmGetList(
                session_handle,
                &raw mut proc_info_needed,
                &raw mut proc_info_count,
                buf_ptr,
                &raw mut reboot_reasons,
            )
        };
        if list_err == ERROR_MORE_DATA {
            if proc_info_needed == 0 {
                break;
            }
            let capped = proc_info_needed.min(4096) as usize;
            proc_infos.resize(capped, RM_PROCESS_INFO::default());
            continue;
        }
        break;
    }

    if list_err != ERROR_SUCCESS || proc_info_count == 0 {
        return result;
    }

    let valid_count = (proc_info_count as usize).min(proc_infos.len());
    let mut seen_pids = HashSet::new();
    for info in &proc_infos[..valid_count] {
        let pid = info.Process.dwProcessId;
        if pid == 0 || !seen_pids.insert(pid) {
            continue;
        }
        let mut app_name = from_wide_null(&info.strAppName);
        if app_name.is_empty() {
            app_name = "Unknown process".to_owned();
        }
        result.processes.push(LockHolderProcess { pid, app_name });
    }

    result
}

/// Formats a human-readable lock attribution message for UI failure details.
#[must_use]
pub fn format_lock_attribution_message(result: &LockAttributionResult) -> String {
    if result.processes.is_empty() {
        return String::new();
    }
    let mut message = String::from("Locked by: ");
    for (idx, proc_info) in result.processes.iter().enumerate() {
        if idx > 0 {
            message.push_str(", ");
        }
        message.push_str(&format!("{} (PID {})", proc_info.app_name, proc_info.pid));
    }
    if result.truncated_path_list {
        message.push_str(&format!(
            " (checked first {K_MAX_RESTART_MANAGER_PATHS} paths)"
        ));
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_sharing_and_lock_error_codes() {
        assert!(is_lock_sharing_error_code(ERROR_SHARING_VIOLATION.0 as i32));
        assert!(is_lock_sharing_error_code(ERROR_LOCK_VIOLATION.0 as i32));
        assert!(is_lock_sharing_error_code(hresult_from_win32(
            ERROR_SHARING_VIOLATION.0
        )));
        assert!(is_lock_sharing_error_code(STG_E_SHAREVIOLATION.0));
        assert!(is_lock_sharing_error_code(
            K_COPYENGINE_E_SHARING_VIOLATION_SRC
        ));
        assert!(is_lock_sharing_error_code(
            K_COPYENGINE_E_SHARING_VIOLATION_DEST
        ));
        assert!(!is_lock_sharing_error_code(0));
    }

    #[test]
    fn formats_lock_attribution_and_handles_empty_input() {
        let empty = query_locking_processes(&[]);
        assert!(!empty.queried);
        assert!(empty.processes.is_empty());
        assert_eq!(format_lock_attribution_message(&empty), "");

        let sample = LockAttributionResult {
            queried: true,
            truncated_path_list: true,
            processes: vec![
                LockHolderProcess {
                    pid: 101,
                    app_name: "Code.exe".to_owned(),
                },
                LockHolderProcess {
                    pid: 202,
                    app_name: "Note.exe".to_owned(),
                },
            ],
        };
        assert_eq!(
            format_lock_attribution_message(&sample),
            "Locked by: Code.exe (PID 101), Note.exe (PID 202) (checked first 16 paths)"
        );
    }

    #[test]
    fn enforces_sixteen_path_cap_with_dedup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut paths = Vec::new();
        for i in 0..20 {
            let p = tmp.path().join(format!("file_{i}.txt"));
            std::fs::write(&p, b"ok").expect("write");
            let s = p.to_string_lossy().into_owned();
            // Insert duplicate case variant for index 0
            if i == 0 {
                paths.push(s.to_uppercase());
            }
            paths.push(s);
        }
        let res = query_locking_processes(&paths);
        assert!(res.queried);
        assert!(res.truncated_path_list);
    }
}
