//! Pure install/uninstall lifecycle state machine, single-instance mutex guard,
//! client quiescence constants, rollback planning, and startup-token evaluation.

use std::fs::File;
use std::io::Read;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};

use ff_setup::identifiers::{ENGINE_EXE_NAME, UI_EXE_NAME};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BEGIN, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, GetFileSizeEx, OPEN_EXISTING,
    SetFilePointerEx,
};
use windows_sys::Win32::System::Threading::CreateMutexW;

use crate::win32_util::{Win32Handle, ordinal_eq_ignore_case, path_to_wide_null, to_wide_null};

/// Machine-wide mutex serializing concurrent install/uninstall runs.
pub const K_INSTALL_MUTEX_NAME: &str = r"Global\FastFiles.Install.Mutex";

/// Graceful `WM_CLOSE` timeout for running UI processes (`10000 ms`).
pub const K_CLIENT_CLOSE_WINDOW_TIMEOUT_MS: u32 = 10_000;

/// Bounded wait after `TerminateProcess` for lingering client processes (`5000 ms`).
pub const K_CLIENT_TERMINATE_TIMEOUT_MS: u32 = 5_000;

/// RAII guard for the machine-wide single-instance installer mutex.
pub struct InstallMutexGuard {
    handle: HANDLE,
    already_running: bool,
}

impl InstallMutexGuard {
    /// Creates or opens `name` with optional `security_attributes`.
    pub fn acquire(name: &str, security_attributes: Option<&SECURITY_ATTRIBUTES>) -> Self {
        let wide = to_wide_null(name);
        let sa_ptr = security_attributes.map_or(std::ptr::null(), |s| s as *const _);
        // SAFETY: `wide` is NUL-terminated and `sa_ptr` (if non-null) points to valid `SECURITY_ATTRIBUTES`.
        let handle = unsafe { CreateMutexW(sa_ptr, 0, wide.as_ptr()) };
        // SAFETY: Thread-local `GetLastError` read immediately after `CreateMutexW`.
        let err = unsafe { GetLastError() };
        let already_running = handle.is_null() || err == ERROR_ALREADY_EXISTS;
        Self {
            handle,
            already_running,
        }
    }

    #[must_use]
    pub const fn already_running(&self) -> bool {
        self.already_running
    }
}

impl Drop for InstallMutexGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was returned by `CreateMutexW`.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Returns the per-user client process image names quiesced during upgrade/uninstall.
#[must_use]
pub fn client_process_image_names() -> [&'static str; 2] {
    [ENGINE_EXE_NAME, UI_EXE_NAME]
}

/// Case-insensitive file-location comparison for self-upgrade detection.
#[must_use]
pub fn same_file_location(left: &Path, right: &Path) -> bool {
    ordinal_eq_ignore_case(&left.to_string_lossy(), &right.to_string_lossy())
}

/// Tracks which artifacts were created by the current fresh-install run so
/// rollback only removes artifacts owned by this run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FreshInstallArtifacts {
    pub group_created_this_run: bool,
    pub install_dir_created_this_run: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FreshInstallRollbackPlan {
    pub unregister_service: bool,
    pub unregister_task: bool,
    pub unregister_metadata: bool,
    pub reset_acl: bool,
    pub delete_binaries: bool,
    pub delete_group: bool,
    pub remove_install_dir: bool,
}

/// Pure compensation decision for a failed fresh install.
#[must_use]
pub const fn decide_fresh_install_rollback(
    artifacts: FreshInstallArtifacts,
) -> FreshInstallRollbackPlan {
    FreshInstallRollbackPlan {
        unregister_service: true,
        unregister_task: true,
        unregister_metadata: true,
        reset_acl: true,
        delete_binaries: true,
        delete_group: artifacts.group_created_this_run,
        remove_install_dir: artifacts.install_dir_created_this_run,
    }
}

#[must_use]
pub fn backup_root_directory(install_dir: &Path) -> PathBuf {
    install_dir.join(ff_setup::package_trust::INSTALL_BACKUP_DIRECTORY_NAME)
}

#[must_use]
pub fn backup_payload_directory(install_dir: &Path) -> PathBuf {
    backup_root_directory(install_dir).join("payload")
}

#[must_use]
pub fn backup_state_file_path(install_dir: &Path) -> PathBuf {
    install_dir.join("Backup").join("install-state.txt")
}

/// Reads UTF-8 lines starting at `byte_offset` from a regular non-reparse file.
pub fn read_utf8_lines_from_offset(path: &Path, byte_offset: u64) -> Option<Vec<String>> {
    let wide = path_to_wide_null(path);
    // SAFETY: Opening existing regular file without following reparse points.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            windows_sys::Win32::Foundation::GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    let handle = Win32Handle::from_raw(raw)?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is open and `info` has size `size_of::<BY_HANDLE_FILE_INFORMATION>()`.
    if unsafe { GetFileInformationByHandle(handle.as_raw(), &mut info) } == 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return None;
    }

    let mut file_size: i64 = 0;
    // SAFETY: `handle` is open and `file_size` is a valid `i64` pointer.
    if unsafe { GetFileSizeEx(handle.as_raw(), &mut file_size) } == 0 || file_size < 0 {
        return None;
    }
    let total_bytes = file_size as u64;
    if byte_offset >= total_bytes {
        return Some(Vec::new());
    }

    let seek_signed = i64::try_from(byte_offset).ok()?;
    // SAFETY: `handle` is open and `seek_signed >= 0`.
    if unsafe {
        SetFilePointerEx(
            handle.as_raw(),
            seek_signed,
            std::ptr::null_mut(),
            FILE_BEGIN,
        )
    } == 0
    {
        return None;
    }

    const K_MAX_READ_BYTES: u64 = 16 * 1024 * 1024;
    let to_read = (total_bytes - byte_offset).min(K_MAX_READ_BYTES) as usize;
    // SAFETY: `handle` owns a valid non-reparse file handle opened for read and positioned at `byte_offset`.
    let file = unsafe { File::from_raw_handle(handle.into_raw()) };
    let mut bytes = Vec::with_capacity(to_read);
    let _ = file.take(to_read as u64).read_to_end(&mut bytes);

    let decoded = String::from_utf8_lossy(&bytes);
    let mut result = Vec::new();
    let mut pos = 0usize;
    let raw_str = decoded.as_ref();
    while pos < raw_str.len() {
        let nl = raw_str[pos..]
            .find('\n')
            .map_or(raw_str.len(), |rel| pos + rel);
        let mut line = raw_str[pos..nl].to_owned();
        if line.ends_with('\r') {
            line.pop();
        }
        result.push(line);
        pos = nl + 1;
    }
    Some(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupTokenVerdict {
    Passed,
    PrivilegeMissing,
    DiagnosticAbsent,
}

/// Evaluates startup-token diagnostic lines written after a fresh service start.
#[must_use]
pub fn evaluate_startup_token_lines(lines: &[String]) -> StartupTokenVerdict {
    for line in lines {
        if line.contains("state=startup-token") {
            return if line.contains("privilegeEnabled=0") {
                StartupTokenVerdict::PrivilegeMissing
            } else {
                StartupTokenVerdict::Passed
            };
        }
    }
    StartupTokenVerdict::DiagnosticAbsent
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn fresh_install_rollback_respects_preexisting_artifacts() {
        let plan_created = decide_fresh_install_rollback(FreshInstallArtifacts {
            group_created_this_run: true,
            install_dir_created_this_run: true,
        });
        assert!(plan_created.unregister_service);
        assert!(plan_created.unregister_task);
        assert!(plan_created.unregister_metadata);
        assert!(plan_created.reset_acl);
        assert!(plan_created.delete_binaries);
        assert!(plan_created.delete_group);
        assert!(plan_created.remove_install_dir);

        let plan_preexisting = decide_fresh_install_rollback(FreshInstallArtifacts {
            group_created_this_run: false,
            install_dir_created_this_run: false,
        });
        assert!(!plan_preexisting.delete_group);
        assert!(!plan_preexisting.remove_install_dir);
    }

    #[test]
    fn startup_token_verdicts_and_same_file_location() {
        assert_eq!(
            evaluate_startup_token_lines(&["noise".to_owned()]),
            StartupTokenVerdict::DiagnosticAbsent
        );
        assert_eq!(
            evaluate_startup_token_lines(&["state=startup-token privilegeEnabled=0".to_owned()]),
            StartupTokenVerdict::PrivilegeMissing
        );
        assert_eq!(
            evaluate_startup_token_lines(&["state=startup-token privilegeEnabled=1".to_owned()]),
            StartupTokenVerdict::Passed
        );

        assert!(same_file_location(
            Path::new(r"C:\Program Files\FastFiles\FastFilesSetup.exe"),
            Path::new(r"c:\program files\fastfiles\fastfilessetup.exe"),
        ));
    }

    #[test]
    fn reads_utf8_lines_from_offset_cleanly() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("service.log");
        std::fs::write(&file, "first line\r\nsecond line\r\n").unwrap();

        let all = read_utf8_lines_from_offset(&file, 0).unwrap();
        assert_eq!(all, vec!["first line", "second line"]);

        let tail = read_utf8_lines_from_offset(&file, 12).unwrap();
        assert_eq!(tail, vec!["second line"]);

        let at_eof = read_utf8_lines_from_offset(&file, 999).unwrap();
        assert!(at_eof.is_empty());
    }
}
