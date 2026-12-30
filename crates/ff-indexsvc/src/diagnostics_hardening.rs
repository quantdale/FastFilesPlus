//! Admin-only service log directory and WER crash-dump hardening.

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use ff_setup::hardened_directory::{ensure_hardened_directory, open_confined_log_file};
use ff_setup::identifiers::INDEX_SVC_EXE_NAME;
use parking_lot::Mutex;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Storage::FileSystem::WriteFile;
use windows_sys::Win32::System::ErrorReporting::WerAddExcludedApplication;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegSetValueExW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemTime;

use crate::win32_util::{get_program_data_fastfiles_dir, to_wide_null};

/// Creates (if needed) and ACLs `%ProgramData%\FastFiles\Logs` to admin-only access.
pub fn ensure_admin_only_log_directory() -> Option<PathBuf> {
    let base_dir = get_program_data_fastfiles_dir()?;
    if !ensure_hardened_directory(&base_dir, true) {
        return None;
    }
    let log_dir = base_dir.join("Logs");
    if !ensure_hardened_directory(&log_dir, true) {
        return None;
    }
    Some(log_dir)
}

const K_MAX_SERVICE_LOG_BYTES: u64 = 1024 * 1024;

/// Moves a `service.log` that has become large to `service.log.1`.
///
/// Call it when the service starts, before it logs anything. The limit is lower than that for later
/// writes, so that the lines of the start, which Setup looks for, stay in one file.
pub fn rotate_service_log() {
    if let Some(log_dir) = ensure_admin_only_log_directory() {
        rotate_log_if_large(&log_dir.join("service.log"), K_MAX_SERVICE_LOG_BYTES / 2);
    }
}

fn rotate_log_if_large(log: &Path, max_bytes: u64) {
    // Two threads that both found the log large would move the new one over the old one.
    static ROTATING: Mutex<()> = Mutex::new(());
    let _rotating = ROTATING.lock();
    let is_large = std::fs::symlink_metadata(log).is_ok_and(|m| m.is_file() && m.len() > max_bytes);
    if is_large {
        let _ = std::fs::rename(log, log.with_added_extension("1"));
    }
}

/// Appends a timestamped UTF-8 lifecycle record to `%ProgramData%\FastFiles\Logs\service.log`.
pub fn write_service_lifecycle_log(message: &str) {
    if message.is_empty() {
        return;
    }
    let Some(log_dir) = ensure_admin_only_log_directory() else {
        return;
    };
    rotate_log_if_large(&log_dir.join("service.log"), K_MAX_SERVICE_LOG_BYTES);
    let Some(file) = open_confined_log_file(&log_dir, "service.log", true) else {
        return;
    };
    // SAFETY: `SYSTEMTIME` is a plain POD struct populated by `GetSystemTime`.
    let mut now = unsafe { std::mem::zeroed() };
    // SAFETY: `now` is a valid mutable `SYSTEMTIME` pointer.
    unsafe {
        GetSystemTime(&mut now);
    }
    let line = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z {message}\r\n",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds
    );
    let bytes = line.as_bytes();
    if let Ok(len) = u32::try_from(bytes.len()) {
        let mut written: u32 = 0;
        // SAFETY: `file` is open with `FILE_APPEND_DATA` and `bytes` is readable for `len` bytes.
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

/// Excludes `FastFilesIndexSvc.exe` from WER and configures `LocalDumps`
/// (`DumpType = 1`, `DumpCount = 5`) into `%ProgramData%\FastFiles\CrashDumps`.
pub fn harden_crash_dump_handling() {
    let exe_wide = to_wide_null(INDEX_SVC_EXE_NAME);
    // SAFETY: `exe_wide` is a valid NUL-terminated UTF-16 executable name.
    unsafe {
        let _ = WerAddExcludedApplication(exe_wide.as_ptr(), 0);
    }

    let Some(base_dir) = get_program_data_fastfiles_dir() else {
        return;
    };
    if !ensure_hardened_directory(&base_dir, true) {
        return;
    }
    let dump_dir = base_dir.join("CrashDumps");
    if !ensure_hardened_directory(&dump_dir, true) {
        return;
    }

    let key_path = format!(
        r"SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps\{INDEX_SVC_EXE_NAME}"
    );
    let key_wide = to_wide_null(&key_path);
    let mut key: HKEY = std::ptr::null_mut();

    // SAFETY: `key_wide` is NUL-terminated and `key` receives the opened registry key.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            key_wide.as_ptr(),
            0,
            std::ptr::null_mut(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status == ERROR_SUCCESS && !key.is_null() {
        let dump_folder_wide = to_wide_null(&dump_dir.to_string_lossy());
        let val_dump_folder = to_wide_null("DumpFolder");
        let val_dump_count = to_wide_null("DumpCount");
        let val_dump_type = to_wide_null("DumpType");
        let dump_count: u32 = 5;
        let dump_type: u32 = 1; // mini-dump

        // SAFETY: `key` is an open registry handle; all value names and byte buffers are valid.
        unsafe {
            let _ = RegSetValueExW(
                key,
                val_dump_folder.as_ptr(),
                0,
                REG_SZ,
                dump_folder_wide.as_ptr() as *const u8,
                (dump_folder_wide.len() * 2) as u32,
            );
            let _ = RegSetValueExW(
                key,
                val_dump_count.as_ptr(),
                0,
                REG_DWORD,
                (&raw const dump_count) as *const u8,
                std::mem::size_of::<u32>() as u32,
            );
            let _ = RegSetValueExW(
                key,
                val_dump_type.as_ptr(),
                0,
                REG_DWORD,
                (&raw const dump_type) as *const u8,
                std::mem::size_of::<u32>() as u32,
            );
            let _ = RegCloseKey(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p6_large_service_log_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("service.log");
        let older = dir.path().join("service.log.1");
        std::fs::write(&older, "oldest").unwrap();
        std::fs::write(&log, "12345").unwrap();
        rotate_log_if_large(&log, 5);
        assert!(log.exists());
        rotate_log_if_large(&log, 4);
        assert!(!log.exists());
        assert_eq!(std::fs::read(&older).unwrap(), b"12345");
    }
}
