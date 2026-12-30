//! Transactional install, upgrade, rollback, uninstall, and status steps for `FastFilesSetup`.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};

use ff_setup::group_setup::{
    create_authorized_client_group_and_add_user, delete_authorized_client_group,
};
use ff_setup::hardened_directory::delete_directory_tree_safe;
use ff_setup::identifiers::{
    AUTHORIZED_CLIENT_GROUP_NAME, ENGINE_EXE_NAME, INDEX_SVC_EXE_NAME, SERVICE_NAME,
    SETUP_EXE_NAME, UI_EXE_NAME,
};
use ff_setup::install_dir_acl::apply_install_directory_security;
use ff_setup::package_trust::{
    PACKAGE_MANIFEST_FILE_NAME, PACKAGE_MANIFEST_SIGNATURE_FILE_NAME, PackageManifest,
    RETIRED_PROGRAM_SUFFIX, approved_package_signers, compare_product_versions,
    copy_trusted_package_file, find_package_manifest_entry, open_trusted_package_file,
    promote_verified_package_file, read_authenticated_package_manifest, serialize_package_manifest,
    validate_installed_package_set, validate_trusted_package_set, verify_package_file_at_path,
};
use ff_setup::pinned_signatures::Thumbprint;
use ff_setup::pinned_signatures::{
    ENGINE_THUMBPRINT, INDEX_SVC_THUMBPRINT, is_placeholder_thumbprint,
};
use ff_setup::scheduled_task::{register_engine_scheduled_task, unregister_engine_scheduled_task};
use ff_setup::security_descriptors::{
    build_admin_or_system_security_descriptor, is_user_account, lookup_account_sid,
};
use ff_setup::service_registration::{
    ServiceAccountOptions, ServiceAccountType, query_index_service_account, register_index_service,
    unregister_index_service,
};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_MARKED_FOR_DELETE, GetLastError, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, PSID, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE, DeleteFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_WRITE_THROUGH,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfoEx, FindClose,
    FindFirstFileW, FindNextFileW, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
    MOVEFILE_DELAY_UNTIL_REBOOT, MOVEFILE_REPLACE_EXISTING, MoveFileExW, OPEN_EXISTING,
    RemoveDirectoryW, SYNCHRONIZE, SetFileInformationByHandle, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows_sys::Win32::System::ProcessStatus::EnumProcesses;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows_sys::Win32::System::Services::{
    ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus, QueryServiceStatusEx,
    SC_HANDLE, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_CONTROL_STOP,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, SERVICE_STATUS_PROCESS,
    SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED, StartServiceW,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, QueryFullProcessImageNameW, Sleep, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
};
use windows_sys::core::{BOOL, GUID};

use crate::install_lifecycle::{
    FreshInstallArtifacts, InstallMutexGuard, K_CLIENT_CLOSE_WINDOW_TIMEOUT_MS,
    K_CLIENT_TERMINATE_TIMEOUT_MS, K_INSTALL_MUTEX_NAME, StartupTokenVerdict,
    backup_payload_directory, backup_root_directory, backup_state_file_path,
    client_process_image_names, decide_fresh_install_rollback, evaluate_startup_token_lines,
    read_utf8_lines_from_offset, same_file_location,
};
use crate::scratch_path::create_verified_scratch_directory;
use crate::win32_util::{
    Win32Handle, common_programs_dir, get_own_module_path, ordinal_eq_ignore_case,
    path_to_wide_null, program_data_dir, program_files_dir, to_wide_null, wide_null_to_string,
};

#[link(name = "secur32")]
unsafe extern "system" {
    fn GetUserNameExW(name_format: i32, lp_name_buffer: *mut u16, n_size: *mut u32) -> u8;
}

#[link(name = "wer")]
unsafe extern "system" {
    fn WerRemoveExcludedApplication(pwz_exe_name: *const u16, b_all_users: i32) -> i32;
}

const NAME_SAM_COMPATIBLE: i32 = 2;
const PACKAGE_BINARY_NAMES: [&str; 4] = [
    INDEX_SVC_EXE_NAME,
    ENGINE_EXE_NAME,
    UI_EXE_NAME,
    SETUP_EXE_NAME,
];
const RPC_E_CHANGED_MODE_HR: i32 = -2147417850; // 0x80010106
const S_FALSE_HR: i32 = 1;

const CLSID_SHELL_LINK: GUID = GUID {
    data1: 0x0002_1401,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_ISHELL_LINK_W: GUID = GUID {
    data1: 0x0002_14F9,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_IPERSIST_FILE: GUID = GUID {
    data1: 0x0000_010B,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut *mut core::ffi::c_void,
    ) -> i32,
    add_ref: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
}

#[repr(C)]
struct IShellLinkWVtbl {
    base: IUnknownVtbl,
    get_path: usize,
    get_id_list: usize,
    set_id_list: usize,
    get_description: usize,
    set_description: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32,
    get_working_directory: usize,
    set_working_directory: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32,
    get_arguments: usize,
    set_arguments: usize,
    get_hotkey: usize,
    set_hotkey: usize,
    get_show_cmd: usize,
    set_show_cmd: usize,
    get_icon_location: usize,
    set_icon_location: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32,
    set_relative_path: usize,
    resolve: usize,
    set_path: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32,
}

#[repr(C)]
struct IPersistFileVtbl {
    base: IUnknownVtbl,
    get_class_id: usize,
    is_dirty: usize,
    load: usize,
    save: unsafe extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32,
}

struct ComPtr(*mut core::ffi::c_void);

impl Drop for ComPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid COM interface pointer whose vtable starts with `IUnknownVtbl`.
            unsafe {
                let vtbl = *(self.0 as *const *const IUnknownVtbl);
                ((*vtbl).release)(self.0);
            }
        }
    }
}

struct ScHandleGuard(windows_sys::Win32::System::Services::SC_HANDLE);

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
            // SAFETY: `self.0` is an open SCM/service handle owned solely by this guard.
            unsafe {
                windows_sys::Win32::System::Services::CloseServiceHandle(self.0);
            }
        }
    }
}

struct FindGuard(HANDLE);

impl FindGuard {
    fn from_raw(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for FindGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is a valid find handle returned by `FindFirstFileW`.
            unsafe {
                FindClose(self.0);
            }
        }
    }
}

struct ScratchDirectoryGuard {
    path: PathBuf,
}

impl Drop for ScratchDirectoryGuard {
    fn drop(&mut self) {
        let pattern = path_to_wide_null(&self.path.join("*"));
        let mut find_data = WIN32_FIND_DATAW::default();
        // SAFETY: `pattern` is NUL-terminated.
        let raw_find = unsafe { FindFirstFileW(pattern.as_ptr(), &mut find_data) };
        if let Some(guard) = FindGuard::from_raw(raw_find) {
            loop {
                let name = wide_null_to_string(&find_data.cFileName);
                if name != "." && name != ".." {
                    let child_wide = path_to_wide_null(&self.path.join(&name));
                    if (find_data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                        if (find_data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            // SAFETY: Remove reparse child itself, never traverse its target.
                            unsafe {
                                let _ = RemoveDirectoryW(child_wide.as_ptr());
                            }
                        }
                    } else {
                        // SAFETY: Delete flat scratch child file.
                        unsafe {
                            let _ = DeleteFileW(child_wide.as_ptr());
                        }
                    }
                }
                // SAFETY: `guard` is a valid find handle.
                if unsafe { FindNextFileW(guard.as_raw(), &mut find_data) } == 0 {
                    break;
                }
            }
        }
        let wide_dir = path_to_wide_null(&self.path);
        // SAFETY: `wide_dir` is NUL-terminated.
        unsafe {
            let _ = RemoveDirectoryW(wide_dir.as_ptr());
        }
    }
}

fn get_source_directory() -> Option<PathBuf> {
    get_own_module_path()?.parent().map(PathBuf::from)
}

pub(crate) fn get_install_directory() -> Option<PathBuf> {
    Some(program_files_dir()?.join("FastFiles"))
}

/// `DOMAIN\name` of the user this process runs as.
pub fn get_current_user_sam_name() -> Option<String> {
    let mut buf = vec![0u16; 512];
    let mut size = buf.len() as u32;
    // SAFETY: `buf` has capacity `size` UTF-16 code units.
    if unsafe { GetUserNameExW(NAME_SAM_COMPATIBLE, buf.as_mut_ptr(), &mut size) } == 0 {
        return None;
    }
    Some(wide_null_to_string(&buf[..size as usize]))
}

/// The user who gets access to the service: the one who started Setup. After a UAC prompt that was
/// answered with another account this process runs as that account, so the unelevated process says
/// in `requested` who it was. Only a person's account is accepted, never a group.
fn client_user_to_enrol(requested: Option<&str>) -> Option<String> {
    match requested {
        Some(name) => is_user_account(name).then(|| name.to_owned()),
        None => get_current_user_sam_name(),
    }
}

pub fn approved_signers_for_payload(exe_name: &str) -> Vec<Thumbprint> {
    if ordinal_eq_ignore_case(exe_name, ENGINE_EXE_NAME) {
        if is_placeholder_thumbprint(&ENGINE_THUMBPRINT) {
            Vec::new()
        } else {
            vec![ENGINE_THUMBPRINT]
        }
    } else if ordinal_eq_ignore_case(exe_name, INDEX_SVC_EXE_NAME) {
        if is_placeholder_thumbprint(&INDEX_SVC_THUMBPRINT) {
            Vec::new()
        } else {
            vec![INDEX_SVC_THUMBPRINT]
        }
    } else {
        approved_package_signers()
    }
}

fn manifests_equal(left: &PackageManifest, right: &PackageManifest) -> bool {
    if left.schema_version != right.schema_version
        || left.release != right.release
        || left.files.len() != right.files.len()
    {
        return false;
    }
    for expected in &left.files {
        let Some(actual) = find_package_manifest_entry(right, &expected.file_name) else {
            return false;
        };
        if actual != expected {
            return false;
        }
    }
    true
}

fn write_create_new_bytes(path: &Path, bytes: &[u8]) -> bool {
    let wide = path_to_wide_null(path);
    // SAFETY: Creating new non-reparse file with write-through semantics.
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            windows_sys::Win32::Foundation::GENERIC_WRITE,
            FILE_SHARE_READ,
            std::ptr::null(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH,
            std::ptr::null_mut(),
        )
    };
    let Some(handle) = Win32Handle::from_raw(raw) else {
        return false;
    };

    // SAFETY: `handle` owns a valid non-reparse file handle opened for write.
    let mut file = unsafe { fs::File::from_raw_handle(handle.into_raw()) };
    let written_ok = file.write_all(bytes).is_ok() && file.sync_all().is_ok();
    drop(file);
    if !written_ok {
        // SAFETY: Clean up failed partial output.
        unsafe {
            let _ = DeleteFileW(wide.as_ptr());
        }
    }
    written_ok
}

fn write_canonical_manifest(path: &Path, manifest: &PackageManifest) -> bool {
    let Some(bytes) = serialize_package_manifest(manifest) else {
        return false;
    };
    write_create_new_bytes(path, &bytes)
}

fn stage_and_install_manifest(
    scratch_dir: &Path,
    install_dir: &Path,
    manifest: &PackageManifest,
) -> bool {
    if !manifest.signature_verified || manifest.detached_signature.is_empty() {
        return false;
    }
    let staged_path = scratch_dir.join(PACKAGE_MANIFEST_FILE_NAME);
    let staged_sig_path = scratch_dir.join(PACKAGE_MANIFEST_SIGNATURE_FILE_NAME);
    let installed_path = install_dir.join(PACKAGE_MANIFEST_FILE_NAME);
    let installed_sig_path = install_dir.join(PACKAGE_MANIFEST_SIGNATURE_FILE_NAME);

    let wide_staged = path_to_wide_null(&staged_path);
    let wide_staged_sig = path_to_wide_null(&staged_sig_path);
    let wide_installed = path_to_wide_null(&installed_path);
    let wide_installed_sig = path_to_wide_null(&installed_sig_path);

    if !write_canonical_manifest(&staged_path, manifest)
        || !write_create_new_bytes(&staged_sig_path, &manifest.detached_signature)
    {
        // SAFETY: Removing staged temporary files.
        unsafe {
            let _ = DeleteFileW(wide_staged.as_ptr());
            let _ = DeleteFileW(wide_staged_sig.as_ptr());
        }
        return false;
    }

    // SAFETY: Querying file attributes for reparse-point check.
    let attrs = unsafe { GetFileAttributesW(wide_installed.as_ptr()) };
    // SAFETY: Querying file attributes for reparse-point check.
    let sig_attrs = unsafe { GetFileAttributesW(wide_installed_sig.as_ptr()) };
    if (attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
        || (sig_attrs != INVALID_FILE_ATTRIBUTES && (sig_attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
    {
        // SAFETY: Removing staged temporary files.
        unsafe {
            let _ = DeleteFileW(wide_staged.as_ptr());
            let _ = DeleteFileW(wide_staged_sig.as_ptr());
        }
        return false;
    }

    // SAFETY: Atomic same-volume replacement of manifest and detached signature.
    if unsafe {
        MoveFileExW(
            wide_staged.as_ptr(),
            wide_installed.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    } == 0
    {
        // SAFETY: Removing staged temporary files on move failure.
        unsafe {
            let _ = DeleteFileW(wide_staged.as_ptr());
            let _ = DeleteFileW(wide_staged_sig.as_ptr());
        }
        return false;
    }
    // SAFETY: Atomic same-volume replacement of detached signature.
    if unsafe {
        MoveFileExW(
            wide_staged_sig.as_ptr(),
            wide_installed_sig.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    } == 0
    {
        // SAFETY: Removing partial destination and staged signature.
        unsafe {
            let _ = DeleteFileW(wide_installed.as_ptr());
            let _ = DeleteFileW(wide_staged_sig.as_ptr());
        }
        return false;
    }

    let Some(installed_manifest) =
        read_authenticated_package_manifest(install_dir, &approved_package_signers(), None)
    else {
        // SAFETY: Removing unverified destination manifest files.
        unsafe {
            let _ = DeleteFileW(wide_installed.as_ptr());
            let _ = DeleteFileW(wide_installed_sig.as_ptr());
        }
        return false;
    };
    if !manifests_equal(manifest, &installed_manifest) {
        // SAFETY: Removing mismatched destination manifest files.
        unsafe {
            let _ = DeleteFileW(wide_installed.as_ptr());
            let _ = DeleteFileW(wide_installed_sig.as_ptr());
        }
        return false;
    }
    true
}

fn validate_payload_set(root: &Path, manifest: &PackageManifest) -> bool {
    validate_trusted_package_set(
        root,
        manifest,
        &PACKAGE_BINARY_NAMES,
        &approved_signers_for_payload,
        None,
    )
}

/// Checks the files of the current installation. What an interrupted upgrade or an uninstall left
/// next to them does not matter: refusing it would block every later upgrade.
fn validate_installed_set(install_dir: &Path, manifest: &PackageManifest) -> bool {
    validate_installed_package_set(
        install_dir,
        manifest,
        &PACKAGE_BINARY_NAMES,
        &approved_signers_for_payload,
        None,
    )
}

/// The manifest of the current installation, if all of its files are what it says.
fn read_valid_installation(install_dir: &Path) -> Option<PackageManifest> {
    read_authenticated_package_manifest(install_dir, &approved_package_signers(), None)
        .filter(|manifest| validate_installed_set(install_dir, manifest))
}

fn stage_and_install_binary(
    scratch_dir: &Path,
    source_dir: &Path,
    install_dir: &Path,
    exe_name: &str,
    manifest: &PackageManifest,
) -> bool {
    let scratch_file_path = scratch_dir.join(exe_name);
    let install_file_path = install_dir.join(exe_name);

    let Some(expected) = find_package_manifest_entry(manifest, exe_name) else {
        return false;
    };
    let signers = approved_signers_for_payload(exe_name);
    let Some(trusted) = open_trusted_package_file(source_dir, exe_name, expected, &signers, None)
    else {
        return false;
    };
    if !copy_trusted_package_file(&trusted, &scratch_file_path) {
        return false;
    }
    drop(trusted);

    let wide_scratch = path_to_wide_null(&scratch_file_path);
    let wide_install = path_to_wide_null(&install_file_path);

    let aside_path = if same_file_location(&source_dir.join(exe_name), &install_file_path) {
        let aside = PathBuf::from(format!(
            "{}{RETIRED_PROGRAM_SUFFIX}",
            install_file_path.to_string_lossy()
        ));
        let wide_aside = path_to_wide_null(&aside);
        // SAFETY: Renaming currently-mapped image aside before promotion.
        if unsafe {
            MoveFileExW(
                wide_install.as_ptr(),
                wide_aside.as_ptr(),
                MOVEFILE_REPLACE_EXISTING,
            )
        } == 0
        {
            // SAFETY: Cleaning up staged file on rename failure.
            unsafe {
                let _ = DeleteFileW(wide_scratch.as_ptr());
            }
            return false;
        }
        Some(aside)
    } else {
        None
    };

    if !promote_verified_package_file(
        &scratch_file_path,
        &install_file_path,
        expected,
        &signers,
        None,
    ) {
        if let Some(ref aside) = aside_path {
            let wide_aside = path_to_wide_null(aside);
            // SAFETY: Restoring renamed-aside image after failed promotion.
            unsafe {
                let _ = MoveFileExW(
                    wide_aside.as_ptr(),
                    wide_install.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING,
                );
            }
        }
        // SAFETY: Cleaning up staged file.
        unsafe {
            let _ = DeleteFileW(wide_scratch.as_ptr());
        }
        return false;
    }

    if let Some(ref aside) = aside_path {
        let wide_aside = path_to_wide_null(aside);
        // SAFETY: Opening `.old` image for POSIX unlink.
        let raw_aside = unsafe {
            CreateFileW(
                wide_aside.as_ptr(),
                DELETE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        let mut unlinked = false;
        if let Some(aside_handle) = Win32Handle::from_raw(raw_aside) {
            let disp = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_FLAG_DELETE
                    | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                    | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
            };
            // SAFETY: `aside_handle` is open with `DELETE`.
            unlinked = unsafe {
                SetFileInformationByHandle(
                    aside_handle.as_raw(),
                    FileDispositionInfoEx,
                    (&raw const disp) as *const core::ffi::c_void,
                    size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            } != 0;
        }
        // SAFETY: Fallback to standard delete or reboot-time delete for `.old` file.
        if !unlinked && unsafe { DeleteFileW(wide_aside.as_ptr()) } == 0 {
            // SAFETY: Scheduling delayed deletion of `.old` file until reboot.
            unsafe {
                let _ = MoveFileExW(
                    wide_aside.as_ptr(),
                    std::ptr::null(),
                    MOVEFILE_DELAY_UNTIL_REBOOT,
                );
            }
        }
    }

    true
}

pub(crate) fn service_is_registered() -> bool {
    // SAFETY: Opening local SCM with connect permission.
    let raw_scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = ScHandleGuard::from_raw(raw_scm) else {
        return false;
    };
    let name = to_wide_null(SERVICE_NAME);
    // SAFETY: Checking if `FastFilesIndexSvc` exists.
    let raw_svc = unsafe { OpenServiceW(scm.as_raw(), name.as_ptr(), SERVICE_QUERY_STATUS) };
    ScHandleGuard::from_raw(raw_svc).is_some()
}

fn start_index_service() {
    // SAFETY: Opening local SCM with connect permission.
    let raw_scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = ScHandleGuard::from_raw(raw_scm) else {
        return;
    };
    let name = to_wide_null(SERVICE_NAME);
    // SAFETY: Opening service with `SERVICE_START`.
    let raw_svc = unsafe { OpenServiceW(scm.as_raw(), name.as_ptr(), SERVICE_START) };
    if let Some(svc) = ScHandleGuard::from_raw(raw_svc) {
        // SAFETY: Starting registered service with no arguments.
        unsafe {
            let _ = StartServiceW(svc.as_raw(), 0, std::ptr::null());
        }
    }
}

fn stop_index_service() -> bool {
    // SAFETY: Opening local SCM with connect permission.
    let raw_scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = ScHandleGuard::from_raw(raw_scm) else {
        return false;
    };
    let name = to_wide_null(SERVICE_NAME);
    // SAFETY: Opening service for stop and status query.
    let raw_svc = unsafe {
        OpenServiceW(
            scm.as_raw(),
            name.as_ptr(),
            SERVICE_STOP | SERVICE_QUERY_STATUS,
        )
    };
    let Some(svc) = ScHandleGuard::from_raw(raw_svc) else {
        // SAFETY: Thread-local `GetLastError` read.
        return unsafe { GetLastError() == ERROR_SERVICE_DOES_NOT_EXIST };
    };

    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0u32;
    // SAFETY: Querying service status via `SC_STATUS_PROCESS_INFO`.
    if unsafe {
        QueryServiceStatusEx(
            svc.as_raw(),
            SC_STATUS_PROCESS_INFO,
            (&raw mut status) as *mut u8,
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    } == 0
    {
        return false;
    }

    if status.dwCurrentState != SERVICE_STOPPED {
        let mut basic_status = SERVICE_STATUS::default();
        if status.dwCurrentState != SERVICE_STOP_PENDING {
            // SAFETY: Requesting service stop.
            if unsafe { ControlService(svc.as_raw(), SERVICE_CONTROL_STOP, &mut basic_status) } == 0
            {
                return false;
            }
        }
        // SAFETY: `GetTickCount64` has no preconditions.
        let deadline = unsafe { GetTickCount64() } + 30_000;
        loop {
            // SAFETY: Sleeping 200ms between stop status polls.
            unsafe {
                Sleep(200);
            }
            // SAFETY: Polling service status.
            if unsafe {
                QueryServiceStatusEx(
                    svc.as_raw(),
                    SC_STATUS_PROCESS_INFO,
                    (&raw mut status) as *mut u8,
                    size_of::<SERVICE_STATUS_PROCESS>() as u32,
                    &mut needed,
                )
            } == 0
            {
                return false;
            }
            // SAFETY: `GetTickCount64` has no preconditions.
            if status.dwCurrentState == SERVICE_STOPPED || unsafe { GetTickCount64() } >= deadline {
                break;
            }
        }
    }

    status.dwCurrentState == SERVICE_STOPPED
}

struct PinnedClientProcess {
    pid: u32,
    handle: Win32Handle,
}

fn image_path_matches_installed_client(image_path: &str, install_dir: &Path) -> bool {
    if install_dir.as_os_str().is_empty() {
        return false;
    }
    for name in client_process_image_names() {
        let expected = install_dir.join(name);
        if ordinal_eq_ignore_case(image_path, &expected.to_string_lossy()) {
            return true;
        }
    }
    false
}

fn open_installed_client_processes(install_dir: &Path) -> Vec<PinnedClientProcess> {
    let mut pids = vec![0u32; 1024];
    loop {
        let mut bytes_returned = 0u32;
        // SAFETY: `pids` is writable for `pids.len() * 4` bytes.
        let ok = unsafe {
            EnumProcesses(
                pids.as_mut_ptr(),
                (pids.len() * size_of::<u32>()) as u32,
                &mut bytes_returned,
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        let count = bytes_returned as usize / size_of::<u32>();
        if count < pids.len() {
            pids.truncate(count);
            break;
        }
        if pids.len() >= 65536 {
            pids.truncate(count);
            break;
        }
        pids.resize(pids.len() * 2, 0);
    }

    // SAFETY: `GetCurrentProcessId` has no preconditions.
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut pinned = Vec::new();
    let mut path_buf = vec![0u16; 4096];

    for pid in pids {
        if pid == 0 || pid == self_pid {
            continue;
        }
        // SAFETY: Opening candidate client process to inspect image path and signal close/terminate.
        let raw_proc = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE,
                0,
                pid,
            )
        };
        let Some(handle) = Win32Handle::from_raw(raw_proc) else {
            continue;
        };
        let mut path_len = path_buf.len() as u32;
        // SAFETY: `handle` is open with `PROCESS_QUERY_LIMITED_INFORMATION`.
        let got_name = unsafe {
            QueryFullProcessImageNameW(
                handle.as_raw(),
                PROCESS_NAME_WIN32,
                path_buf.as_mut_ptr(),
                &mut path_len,
            )
        } != 0;
        if got_name {
            let image_path = OsString::from_wide(&path_buf[..path_len as usize])
                .to_string_lossy()
                .into_owned();
            if image_path_matches_installed_client(&image_path, install_dir) {
                pinned.push(PinnedClientProcess { pid, handle });
            }
        }
    }

    pinned
}

unsafe extern "system" fn close_ui_window_for_process(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut window_pid = 0u32;
    // SAFETY: `hwnd` is an enumerated top-level window handle.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut window_pid);
        if window_pid == lparam as u32 && GetWindow(hwnd, GW_OWNER).is_null() {
            let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }
    1
}

fn wait_for_pinned_processes_to_exit(processes: &[PinnedClientProcess], timeout_ms: u32) -> bool {
    // SAFETY: `GetTickCount64` has no preconditions.
    let deadline = unsafe { GetTickCount64() } + u64::from(timeout_ms);
    loop {
        let any_alive = processes.iter().any(|p| {
            // SAFETY: `p.handle` is open with `SYNCHRONIZE`.
            unsafe { WaitForSingleObject(p.handle.as_raw(), 0) == WAIT_TIMEOUT }
        });
        if !any_alive {
            return true;
        }
        // SAFETY: `GetTickCount64` has no preconditions.
        if unsafe { GetTickCount64() } >= deadline {
            return false;
        }
        // SAFETY: Bounded sleep between exit polls.
        unsafe {
            Sleep(200);
        }
    }
}

fn stop_running_client_processes(install_dir: &Path) -> bool {
    let processes = open_installed_client_processes(install_dir);
    if processes.is_empty() {
        return true;
    }

    for proc in &processes {
        // SAFETY: `close_ui_window_for_process` matches `WNDENUMPROC`.
        unsafe {
            let _ = EnumWindows(Some(close_ui_window_for_process), proc.pid as isize);
        }
    }
    if wait_for_pinned_processes_to_exit(&processes, K_CLIENT_CLOSE_WINDOW_TIMEOUT_MS) {
        return true;
    }

    for proc in &processes {
        // SAFETY: `proc.handle` is pinned and open with `SYNCHRONIZE | PROCESS_TERMINATE`.
        unsafe {
            if WaitForSingleObject(proc.handle.as_raw(), 0) == WAIT_TIMEOUT {
                let _ = TerminateProcess(proc.handle.as_raw(), 1);
                let _ = WaitForSingleObject(proc.handle.as_raw(), K_CLIENT_TERMINATE_TIMEOUT_MS);
            }
        }
    }
    let all_exited = wait_for_pinned_processes_to_exit(&processes, K_CLIENT_TERMINATE_TIMEOUT_MS);
    if !all_exited {
        eprintln!(
            "FastFilesSetup: FastFiles UI/engine processes are still running -- close FastFiles and retry"
        );
    }
    all_exited
}

fn set_registry_string(key: HKEY, name: &str, value: &str) -> bool {
    let wide_name = to_wide_null(name);
    let wide_val = to_wide_null(value);
    // SAFETY: `key` is an open registry key and buffers are NUL-terminated.
    unsafe {
        RegSetValueExW(
            key,
            wide_name.as_ptr(),
            0,
            REG_SZ,
            wide_val.as_ptr() as *const u8,
            (wide_val.len() * 2) as u32,
        ) == 0
    }
}

fn set_registry_dword(key: HKEY, name: &str, value: u32) -> bool {
    let wide_name = to_wide_null(name);
    // SAFETY: `key` is an open registry key and `value` is a `u32`.
    unsafe {
        RegSetValueExW(
            key,
            wide_name.as_ptr(),
            0,
            REG_DWORD,
            (&raw const value) as *const u8,
            size_of::<u32>() as u32,
        ) == 0
    }
}

fn estimate_install_size_kb(install_dir: &Path) -> u32 {
    let mut total_bytes = 0u64;
    for name in PACKAGE_BINARY_NAMES {
        if let Ok(meta) = fs::metadata(install_dir.join(name)) {
            total_bytes = total_bytes.saturating_add(meta.len());
        }
    }
    if total_bytes == 0 {
        return 0;
    }
    let kb = total_bytes.saturating_add(1023) / 1024;
    u32::try_from(kb).unwrap_or(u32::MAX)
}

fn get_start_menu_shortcut_path() -> Option<PathBuf> {
    Some(common_programs_dir()?.join("FastFiles.lnk"))
}

fn create_start_menu_shortcut(target_exe_path: &Path, install_dir: &Path) -> bool {
    let Some(shortcut_path) = get_start_menu_shortcut_path() else {
        return false;
    };
    let wide_shortcut = path_to_wide_null(&shortcut_path);
    // SAFETY: Checking shortcut path for pre-planted reparse points.
    let existing_attrs = unsafe { GetFileAttributesW(wide_shortcut.as_ptr()) };
    if existing_attrs != INVALID_FILE_ATTRIBUTES
        && (existing_attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return false;
    }

    // SAFETY: Initializing COM STA for `IShellLinkW`.
    let com_hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let should_uninit = com_hr >= 0 || com_hr == S_FALSE_HR;
    if com_hr < 0 && com_hr != RPC_E_CHANGED_MODE_HR {
        return false;
    }

    let mut shell_link_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: Creating in-proc `ShellLink` COM object.
    let create_hr = unsafe {
        CoCreateInstance(
            &CLSID_SHELL_LINK,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_ISHELL_LINK_W,
            &mut shell_link_ptr,
        )
    };
    let mut ok = false;
    if create_hr >= 0 && !shell_link_ptr.is_null() {
        let link_guard = ComPtr(shell_link_ptr);
        let wide_target = path_to_wide_null(target_exe_path);
        let wide_dir = path_to_wide_null(install_dir);
        let wide_desc = to_wide_null("FastFiles");
        // SAFETY: `link_guard.0` implements `IShellLinkW` whose vtable matches `IShellLinkWVtbl`.
        unsafe {
            let vtbl = *(link_guard.0 as *const *const IShellLinkWVtbl);
            let set_ok = ((*vtbl).set_path)(link_guard.0, wide_target.as_ptr()) >= 0
                && ((*vtbl).set_working_directory)(link_guard.0, wide_dir.as_ptr()) >= 0
                && ((*vtbl).set_description)(link_guard.0, wide_desc.as_ptr()) >= 0
                && ((*vtbl).set_icon_location)(link_guard.0, wide_target.as_ptr(), 0) >= 0;
            if set_ok {
                let mut persist_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
                let qi_hr = ((*vtbl).base.query_interface)(
                    link_guard.0,
                    &IID_IPERSIST_FILE,
                    &mut persist_ptr,
                );
                if qi_hr >= 0 && !persist_ptr.is_null() {
                    let persist_guard = ComPtr(persist_ptr);
                    let p_vtbl = *(persist_guard.0 as *const *const IPersistFileVtbl);
                    ok = ((*p_vtbl).save)(persist_guard.0, wide_shortcut.as_ptr(), 1) >= 0;
                }
            }
        }
    }

    if should_uninit {
        // SAFETY: Paired with `CoInitializeEx` on this thread.
        unsafe {
            CoUninitialize();
        }
    }
    ok
}

fn remove_start_menu_shortcut() {
    if let Some(shortcut_path) = get_start_menu_shortcut_path() {
        let wide = path_to_wide_null(&shortcut_path);
        // SAFETY: Removing Start Menu `.lnk` file.
        unsafe {
            let _ = DeleteFileW(wide.as_ptr());
        }
    }
}

fn register_uninstall_metadata(
    installer_path: &Path,
    install_dir: &Path,
    display_version: &str,
) -> bool {
    let key_path = to_wide_null(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\FastFiles");
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: Creating/opening Uninstall registry key.
    if unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            key_path.as_ptr(),
            0,
            std::ptr::null_mut(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    } != 0
        || key.is_null()
    {
        return false;
    }

    let uninstall_cmd = format!("\"{}\" /uninstall", installer_path.display());
    let display_icon = format!("{},0", install_dir.join(UI_EXE_NAME).display());
    let estimated_kb = estimate_install_size_kb(install_dir);

    let ok = set_registry_string(key, "DisplayName", "FastFiles")
        && set_registry_string(key, "DisplayVersion", display_version)
        && set_registry_string(key, "Publisher", "FastFiles Contributors")
        && set_registry_string(key, "InstallLocation", &install_dir.to_string_lossy())
        && set_registry_string(key, "DisplayIcon", &display_icon)
        && set_registry_string(key, "UninstallString", &uninstall_cmd)
        && set_registry_string(key, "QuietUninstallString", &uninstall_cmd)
        && set_registry_dword(key, "NoModify", 1)
        && set_registry_dword(key, "NoRepair", 1)
        && set_registry_dword(key, "EstimatedSize", estimated_kb);

    // SAFETY: Closing open registry key.
    unsafe {
        let _ = RegCloseKey(key);
    }
    ok
}

fn unregister_uninstall_metadata() {
    let key_path = to_wide_null(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\FastFiles");
    // SAFETY: Removing ARP Uninstall registry tree.
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, key_path.as_ptr());
    }
}

fn remove_diagnostic_state() {
    let local_dumps = to_wide_null(
        r"SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps\FastFilesIndexSvc.exe",
    );
    // SAFETY: Removing WER LocalDumps registry configuration.
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, local_dumps.as_ptr());
    }
    let exe_wide = to_wide_null(INDEX_SVC_EXE_NAME);
    // SAFETY: Removing WER exclusion for `FastFilesIndexSvc.exe`.
    unsafe {
        let _ = WerRemoveExcludedApplication(exe_wide.as_ptr(), 0);
    }
    if let Some(pd) = program_data_dir() {
        let _ = delete_directory_tree_safe(&pd.join("FastFiles"), true);
    }
}

fn account_type_to_int(t: &ServiceAccountType) -> i32 {
    match t {
        ServiceAccountType::VirtualAccount => 0,
        ServiceAccountType::LocalSystem => 1,
        ServiceAccountType::NetworkService => 2,
        ServiceAccountType::LocalService => 3,
        ServiceAccountType::NamedUser => 4,
    }
}

fn account_type_from_int(v: i32) -> Option<ServiceAccountType> {
    match v {
        0 => Some(ServiceAccountType::VirtualAccount),
        1 => Some(ServiceAccountType::LocalSystem),
        2 => Some(ServiceAccountType::NetworkService),
        3 => Some(ServiceAccountType::LocalService),
        4 => Some(ServiceAccountType::NamedUser),
        _ => None,
    }
}

/// Creates empty `Backup` and `Backup\payload` directories. The caller has just verified the
/// installed files, so a `Backup` that a crash or a failed clean-up left behind is of no more use.
/// It is deleted unless it is a link or, with `require_admin_owner`, someone else's.
fn create_backup_directories(install_dir: &Path, require_admin_owner: bool) -> bool {
    let backup_dir = backup_root_directory(install_dir);
    let wide_backup = path_to_wide_null(&backup_dir);
    let wide_payload = path_to_wide_null(&backup_payload_directory(install_dir));

    let _ = delete_directory_tree_safe(&backup_dir, require_admin_owner);
    // SAFETY: Creating the `Backup` directory; one that could not be deleted is rejected.
    if unsafe { CreateDirectoryW(wide_backup.as_ptr(), std::ptr::null()) } == 0 {
        return false;
    }
    // SAFETY: Creating `Backup\payload` directory.
    if unsafe { CreateDirectoryW(wide_payload.as_ptr(), std::ptr::null()) } == 0 {
        let _ = delete_directory_tree_safe(&backup_dir, require_admin_owner);
        return false;
    }
    true
}

fn backup_service_state(
    install_dir: &Path,
    prior_account: &ServiceAccountOptions,
    prior_manifest: &PackageManifest,
) -> bool {
    if !validate_installed_set(install_dir, prior_manifest) {
        eprintln!(
            "FastFilesSetup: prior installation failed package trust validation; rollback unavailable"
        );
        return false;
    }

    let backup_dir = backup_root_directory(install_dir);
    let payload_dir = backup_payload_directory(install_dir);
    if !create_backup_directories(install_dir, true) {
        return false;
    }

    let backup_manifest = payload_dir.join(PACKAGE_MANIFEST_FILE_NAME);
    let backup_sig = payload_dir.join(PACKAGE_MANIFEST_SIGNATURE_FILE_NAME);
    if !write_canonical_manifest(&backup_manifest, prior_manifest)
        || !write_create_new_bytes(&backup_sig, &prior_manifest.detached_signature)
    {
        let _ = delete_directory_tree_safe(&backup_dir, true);
        return false;
    }
    let Some(copied_manifest) =
        read_authenticated_package_manifest(&payload_dir, &approved_package_signers(), None)
    else {
        let _ = delete_directory_tree_safe(&backup_dir, true);
        return false;
    };
    if !manifests_equal(prior_manifest, &copied_manifest) {
        let _ = delete_directory_tree_safe(&backup_dir, true);
        return false;
    }

    for name in PACKAGE_BINARY_NAMES {
        let Some(expected) = find_package_manifest_entry(prior_manifest, name) else {
            let _ = delete_directory_tree_safe(&backup_dir, true);
            return false;
        };
        let signers = approved_signers_for_payload(name);
        let Some(trusted) = open_trusted_package_file(install_dir, name, expected, &signers, None)
        else {
            let _ = delete_directory_tree_safe(&backup_dir, true);
            return false;
        };
        let dst = payload_dir.join(name);
        if !copy_trusted_package_file(&trusted, &dst)
            || !verify_package_file_at_path(&dst, expected, &signers, None)
        {
            let _ = delete_directory_tree_safe(&backup_dir, true);
            return false;
        }
    }

    let state_content = format!(
        "schema=2\ntype={}\nname={}\n",
        account_type_to_int(&prior_account.account_type),
        prior_account.user_name
    );
    if !write_create_new_bytes(
        &backup_state_file_path(install_dir),
        state_content.as_bytes(),
    ) {
        let _ = delete_directory_tree_safe(&backup_dir, true);
        return false;
    }

    true
}

fn read_backup_service_account(install_dir: &Path) -> Option<ServiceAccountOptions> {
    let text = fs::read_to_string(backup_state_file_path(install_dir)).ok()?;
    let mut saw_schema = false;
    let mut account_type: Option<ServiceAccountType> = None;
    let mut user_name = String::new();

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("schema=") {
            saw_schema = rest.trim().parse::<i32>().ok() == Some(2);
        } else if let Some(rest) = line.strip_prefix("type=") {
            let parsed = rest.trim().parse::<i32>().ok()?;
            account_type = account_type_from_int(parsed);
        } else if let Some(rest) = line.strip_prefix("name=") {
            user_name = rest.to_owned();
        }
    }

    let acct = account_type?;
    if !saw_schema || acct == ServiceAccountType::NamedUser {
        return None;
    }
    Some(ServiceAccountOptions {
        account_type: acct,
        user_name,
    })
}

fn restore_service_state(install_dir: &Path, scratch_dir: &Path, client_group_sid: PSID) -> bool {
    eprintln!("FastFilesSetup: restoring the prior known-good state from its backup");
    let Some(prior_account) = read_backup_service_account(install_dir) else {
        eprintln!("FastFilesSetup: rollback aborted -- prior account state unreadable");
        return false;
    };

    let payload_dir = backup_payload_directory(install_dir);
    let Some(prior_manifest) =
        read_authenticated_package_manifest(&payload_dir, &approved_package_signers(), None)
    else {
        eprintln!("FastFilesSetup: rollback aborted -- prior payload is untrusted or incomplete");
        return false;
    };
    if !validate_payload_set(&payload_dir, &prior_manifest) {
        eprintln!("FastFilesSetup: rollback aborted -- prior payload is untrusted or incomplete");
        return false;
    }

    if !unregister_index_service().success {
        eprintln!("FastFilesSetup: rollback failed to remove the new service registration");
        return false;
    }

    for name in PACKAGE_BINARY_NAMES {
        let Some(expected) = find_package_manifest_entry(&prior_manifest, name) else {
            return false;
        };
        let signers = approved_signers_for_payload(name);
        // The upgrade may have stopped before it replaced this one. That matters for Setup itself:
        // Windows does not let the image of a running program be replaced.
        if open_trusted_package_file(install_dir, name, expected, &signers, None).is_some() {
            continue;
        }
        let Some(trusted) = open_trusted_package_file(&payload_dir, name, expected, &signers, None)
        else {
            eprintln!("FastFilesSetup: rollback failed to restore {name}");
            return false;
        };
        let staged = scratch_dir.join(format!("rollback-{name}"));
        if !copy_trusted_package_file(&trusted, &staged)
            || !promote_verified_package_file(
                &staged,
                &install_dir.join(name),
                expected,
                &signers,
                None,
            )
        {
            eprintln!("FastFilesSetup: rollback failed to restore {name}");
            return false;
        }
    }

    if !stage_and_install_manifest(scratch_dir, install_dir, &prior_manifest) {
        return false;
    }

    let service_path = install_dir.join(INDEX_SVC_EXE_NAME);
    if !register_index_service(
        &service_path.to_string_lossy(),
        client_group_sid,
        &prior_account,
    )
    .success
    {
        eprintln!("FastFilesSetup: rollback failed to re-register the prior service");
        return false;
    }
    // The restored files still carry the administrators-only ACL of the scratch directory.
    if !apply_install_directory_security(install_dir).success {
        eprintln!(
            "FastFilesSetup: rollback could not ACL the install directory; only administrators can start FastFiles"
        );
    }
    start_index_service();

    if !register_uninstall_metadata(
        &install_dir.join(SETUP_EXE_NAME),
        install_dir,
        &prior_manifest.release.product_version,
    ) {
        eprintln!("FastFilesSetup: rollback could not restore the prior uninstall metadata");
    }
    if !create_start_menu_shortcut(&install_dir.join(UI_EXE_NAME), install_dir) {
        eprintln!("FastFilesSetup: rollback could not restore the Start Menu shortcut");
    }
    if !register_engine_scheduled_task(&install_dir.join(ENGINE_EXE_NAME).to_string_lossy()).success
    {
        eprintln!("FastFilesSetup: rollback could not re-register the engine scheduled task");
    }
    let _ = delete_directory_tree_safe(&backup_root_directory(install_dir), true);
    true
}

pub(crate) fn service_is_running() -> bool {
    // SAFETY: Opening local SCM with connect permission.
    let raw_scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    let Some(scm) = ScHandleGuard::from_raw(raw_scm) else {
        return false;
    };
    let name = to_wide_null(SERVICE_NAME);
    // SAFETY: Opening service with `SERVICE_QUERY_STATUS`.
    let raw_svc = unsafe { OpenServiceW(scm.as_raw(), name.as_ptr(), SERVICE_QUERY_STATUS) };
    let Some(svc) = ScHandleGuard::from_raw(raw_svc) else {
        return false;
    };
    let mut status = SERVICE_STATUS::default();
    // SAFETY: `svc` is open and `status` is writable.
    unsafe {
        QueryServiceStatus(svc.as_raw(), &mut status) != 0
            && status.dwCurrentState == SERVICE_RUNNING
    }
}

fn wait_for_service_running(timeout_ms: u32) -> bool {
    // SAFETY: `GetTickCount64` has no preconditions.
    let deadline = unsafe { GetTickCount64() } + u64::from(timeout_ms);
    loop {
        if service_is_running() {
            return true;
        }
        // SAFETY: Sleeping 200ms between running checks.
        unsafe {
            Sleep(200);
        }
        // SAFETY: `GetTickCount64` has no preconditions.
        if unsafe { GetTickCount64() } >= deadline {
            break;
        }
    }
    service_is_running()
}

fn machine_service_log_path() -> Option<PathBuf> {
    Some(
        program_data_dir()?
            .join("FastFiles")
            .join("Logs")
            .join("service.log"),
    )
}

fn verify_service_started_fresh() -> bool {
    let service_log_path = machine_service_log_path();
    let log_bytes_before = service_log_path
        .as_ref()
        .and_then(|p| fs::metadata(p).ok())
        .map_or(0, |m| m.len());

    start_index_service();
    if !wait_for_service_running(30_000) {
        eprintln!("FastFilesSetup: verification failed -- service did not reach RUNNING");
        return false;
    }
    // SAFETY: Settle window to ensure crash-on-start binaries do not pass.
    unsafe {
        Sleep(2500);
    }
    if !service_is_running() {
        eprintln!("FastFilesSetup: verification failed -- service did not stay running");
        return false;
    }

    let Some(ref log_path) = service_log_path else {
        eprintln!("FastFilesSetup: verification failed -- machine service log path unavailable");
        return false;
    };
    // The service moves a large log aside when it starts. Then every line is new.
    let was_rotated = fs::metadata(log_path).is_ok_and(|m| m.len() < log_bytes_before);
    let new_lines_at = if was_rotated { 0 } else { log_bytes_before };
    let Some(lines) = read_utf8_lines_from_offset(log_path, new_lines_at) else {
        eprintln!(
            "FastFilesSetup: verification failed -- machine service log absent or unreadable"
        );
        return false;
    };

    match evaluate_startup_token_lines(&lines) {
        StartupTokenVerdict::Passed => {
            eprintln!(
                "FastFilesSetup: verification passed -- fresh token has the raw-volume privilege"
            );
            true
        }
        StartupTokenVerdict::PrivilegeMissing => {
            eprintln!("FastFilesSetup: verification failed -- fresh token lacks SeBackupPrivilege");
            false
        }
        StartupTokenVerdict::DiagnosticAbsent => {
            eprintln!(
                "FastFilesSetup: verification failed -- service log has no startup-token line for this start"
            );
            false
        }
    }
}

fn reset_install_directory_acl(path: &Path) {
    let mut wide = path_to_wide_null(path);
    // SAFETY: Resetting DACL to inherited parent ACEs.
    unsafe {
        let _ = SetNamedSecurityInfoW(
            wide.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        );
    }
}

fn delete_installed_binaries(install_dir: &Path) {
    for exe in PACKAGE_BINARY_NAMES {
        let wide = path_to_wide_null(&install_dir.join(exe));
        // SAFETY: Removing staged binary during rollback.
        unsafe {
            let _ = DeleteFileW(wide.as_ptr());
        }
    }
    let manifest_wide = path_to_wide_null(&install_dir.join(PACKAGE_MANIFEST_FILE_NAME));
    let sig_wide = path_to_wide_null(&install_dir.join(PACKAGE_MANIFEST_SIGNATURE_FILE_NAME));
    // SAFETY: Removing staged manifest files during rollback.
    unsafe {
        let _ = DeleteFileW(manifest_wide.as_ptr());
        let _ = DeleteFileW(sig_wide.as_ptr());
    }
}

/// Runs a fresh install or transactional upgrade (`0` = success, `1` = failure).
///
/// `client_user` is the account that started Setup, if that was a process before elevation.
pub fn run_install(client_user: Option<&str>) -> i32 {
    let Some(mutex_sd) = build_admin_or_system_security_descriptor() else {
        eprintln!(
            "FastFilesSetup: failed to construct admin mutex security descriptor -- aborting"
        );
        return 1;
    };
    let sa = mutex_sd.as_security_attributes();
    let install_mutex = InstallMutexGuard::acquire(K_INSTALL_MUTEX_NAME, Some(&sa));
    if install_mutex.already_running() {
        eprintln!(
            "FastFilesSetup: another FastFiles install/uninstall is already in progress -- aborting"
        );
        return 1;
    }

    let (Some(source_dir), Some(install_dir)) = (get_source_directory(), get_install_directory())
    else {
        return 1;
    };

    let Some(source_manifest) =
        read_authenticated_package_manifest(&source_dir, &approved_package_signers(), None)
    else {
        eprintln!(
            "FastFilesSetup: authenticated package manifest or payload inventory is invalid -- aborting"
        );
        return 1;
    };
    // Setup can also be started from the installation, to repair it.
    let source_ok = if same_file_location(&source_dir, &install_dir) {
        validate_installed_set(&source_dir, &source_manifest)
    } else {
        validate_payload_set(&source_dir, &source_manifest)
    };
    if !source_ok {
        eprintln!(
            "FastFilesSetup: authenticated package manifest or payload inventory is invalid -- aborting"
        );
        return 1;
    }

    let Some(scratch_dir) = create_verified_scratch_directory() else {
        eprintln!("FastFilesSetup: could not create a verified scratch directory -- aborting");
        return 1;
    };
    let _scratch_guard = ScratchDirectoryGuard {
        path: scratch_dir.clone(),
    };

    let wide_install = path_to_wide_null(&install_dir);
    // SAFETY: Creating `%ProgramFiles%\FastFiles` if absent.
    let created_dir = unsafe { CreateDirectoryW(wide_install.as_ptr(), std::ptr::null()) != 0 };
    // SAFETY: Checking install dir attributes to reject missing/reparse-point directory.
    let install_attrs = unsafe { GetFileAttributesW(wide_install.as_ptr()) };
    if install_attrs == INVALID_FILE_ATTRIBUTES
        || (install_attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
        || (install_attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        eprintln!("FastFilesSetup: install directory is missing or a reparse point -- aborting");
        return 1;
    }

    let is_upgrade = service_is_registered();
    let broker_options = ServiceAccountOptions {
        account_type: ServiceAccountType::LocalSystem,
        user_name: String::new(),
    };

    let group_created_this_run = lookup_account_sid(AUTHORIZED_CLIENT_GROUP_NAME).is_none();
    let Some(user_name) = client_user_to_enrol(client_user) else {
        eprintln!("FastFilesSetup: failed to create/populate the authorized client group");
        return 1;
    };
    if !create_authorized_client_group_and_add_user(&user_name).success {
        eprintln!("FastFilesSetup: failed to create/populate the authorized client group");
        return 1;
    }
    println!("FastFilesSetup: {user_name} may use the index service");
    let Some(client_group_sid) = lookup_account_sid(AUTHORIZED_CLIENT_GROUP_NAME) else {
        eprintln!("FastFilesSetup: authorized client group did not resolve after creation");
        return 1;
    };

    if !stop_running_client_processes(&install_dir) {
        return 1;
    }

    if is_upgrade {
        let mut prior_manifest = read_valid_installation(&install_dir);
        if prior_manifest.is_none()
            && restore_service_state(&install_dir, &scratch_dir, client_group_sid.as_psid())
        {
            // An upgrade that was cut off had replaced some of the files. Its backup is intact.
            // The service was started again, and it refuses to stop before it is running.
            let _ = wait_for_service_running(30_000);
            prior_manifest = read_valid_installation(&install_dir);
        }
        let Some(prior_manifest) = prior_manifest else {
            eprintln!(
                "FastFilesSetup: prior installation is untrusted or incomplete; automatic rollback unavailable"
            );
            return 1;
        };
        let version_order = compare_product_versions(
            &source_manifest.release.product_version,
            &prior_manifest.release.product_version,
        );
        if version_order.is_none()
            || version_order < Some(0)
            || (version_order == Some(0)
                && (source_manifest.release.build_identity
                    != prior_manifest.release.build_identity
                    || !manifests_equal(&source_manifest, &prior_manifest)))
        {
            eprintln!(
                "FastFilesSetup: unauthenticated downgrade or ambiguous same-version package -- aborting"
            );
            return 1;
        }
        if !stop_index_service() {
            eprintln!("FastFilesSetup: failed to stop FastFilesIndexSvc for upgrade");
            return 1;
        }
        let Some(prior_account) = query_index_service_account() else {
            start_index_service();
            eprintln!(
                "FastFilesSetup: could not read the prior service account configuration -- aborting"
            );
            return 1;
        };
        if !backup_service_state(&install_dir, &prior_account, &prior_manifest) {
            start_index_service();
            eprintln!(
                "FastFilesSetup: failed to back up the prior service state -- aborting upgrade"
            );
            return 1;
        }
    }

    let artifacts = FreshInstallArtifacts {
        group_created_this_run,
        install_dir_created_this_run: created_dir,
    };

    let rollback = || {
        if is_upgrade {
            let _ = restore_service_state(&install_dir, &scratch_dir, client_group_sid.as_psid());
        } else {
            let plan = decide_fresh_install_rollback(artifacts);
            if plan.unregister_service {
                let _ = unregister_index_service();
            }
            if plan.unregister_task {
                let _ = unregister_engine_scheduled_task();
            }
            if plan.unregister_metadata {
                unregister_uninstall_metadata();
                remove_start_menu_shortcut();
            }
            if plan.reset_acl {
                reset_install_directory_acl(&install_dir);
            }
            if plan.delete_binaries {
                delete_installed_binaries(&install_dir);
            }
            if plan.delete_group {
                let _ = delete_authorized_client_group();
            }
            if plan.remove_install_dir {
                // SAFETY: Removing empty install directory created during this failed run.
                unsafe {
                    let _ = RemoveDirectoryW(wide_install.as_ptr());
                }
            }
        }
    };

    if !stage_and_install_binary(
        &scratch_dir,
        &source_dir,
        &install_dir,
        INDEX_SVC_EXE_NAME,
        &source_manifest,
    ) || !stage_and_install_binary(
        &scratch_dir,
        &source_dir,
        &install_dir,
        ENGINE_EXE_NAME,
        &source_manifest,
    ) || !stage_and_install_binary(
        &scratch_dir,
        &source_dir,
        &install_dir,
        UI_EXE_NAME,
        &source_manifest,
    ) || !stage_and_install_binary(
        &scratch_dir,
        &source_dir,
        &install_dir,
        SETUP_EXE_NAME,
        &source_manifest,
    ) || !stage_and_install_manifest(&scratch_dir, &install_dir, &source_manifest)
    {
        eprintln!("FastFilesSetup: failed to stage/install binaries");
        rollback();
        return 1;
    }

    let service_path = install_dir.join(INDEX_SVC_EXE_NAME);
    if is_upgrade && !unregister_index_service().success {
        eprintln!("FastFilesSetup: failed to remove the prior service registration for upgrade");
        rollback();
        return 1;
    }
    if !register_index_service(
        &service_path.to_string_lossy(),
        client_group_sid.as_psid(),
        &broker_options,
    )
    .success
    {
        eprintln!("FastFilesSetup: failed to register FastFilesIndexSvc");
        rollback();
        return 1;
    }

    if !apply_install_directory_security(&install_dir).success {
        eprintln!("FastFilesSetup: failed to ACL the install directory");
        rollback();
        return 1;
    }

    let engine_path = install_dir.join(ENGINE_EXE_NAME);
    if !register_engine_scheduled_task(&engine_path.to_string_lossy()).success {
        eprintln!("FastFilesSetup: failed to register the FastFilesEngine scheduled task");
        rollback();
        return 1;
    }

    let installer_path = install_dir.join(SETUP_EXE_NAME);
    if !register_uninstall_metadata(
        &installer_path,
        &install_dir,
        &source_manifest.release.product_version,
    ) {
        eprintln!("FastFilesSetup: failed to register uninstall metadata");
        rollback();
        return 1;
    }

    if !create_start_menu_shortcut(&install_dir.join(UI_EXE_NAME), &install_dir) {
        eprintln!("FastFilesSetup: failed to create the Start Menu shortcut");
        rollback();
        return 1;
    }

    if !verify_service_started_fresh() {
        rollback();
        return 1;
    }

    let _ = delete_directory_tree_safe(&backup_root_directory(&install_dir), true);
    0
}

/// Reverses installation (`0` = success, `1` = failure).
pub fn run_uninstall(running_installer_path: Option<&Path>) -> i32 {
    let Some(mutex_sd) = build_admin_or_system_security_descriptor() else {
        eprintln!(
            "FastFilesSetup: failed to construct admin mutex security descriptor -- aborting"
        );
        return 1;
    };
    let sa = mutex_sd.as_security_attributes();
    let install_mutex = InstallMutexGuard::acquire(K_INSTALL_MUTEX_NAME, Some(&sa));
    if install_mutex.already_running() {
        eprintln!(
            "FastFilesSetup: another FastFiles install/uninstall is already in progress -- aborting"
        );
        return 1;
    }

    let code = remove_installation(running_installer_path);
    // The entry in Settings is how the user tries again, as long as it leads to a program.
    let can_try_again =
        code != 0 && get_install_directory().is_some_and(|dir| dir.join(SETUP_EXE_NAME).is_file());
    if !can_try_again {
        unregister_uninstall_metadata();
    }
    code
}

fn remove_installation(running_installer_path: Option<&Path>) -> i32 {
    remove_start_menu_shortcut();
    let mut clean = true;
    for (what, result) in [
        ("scheduled task", unregister_engine_scheduled_task()),
        ("indexing service", unregister_index_service()),
        ("FastFilesUsers group", delete_authorized_client_group()),
    ] {
        // A service that is marked for deletion is gone once the last program lets go of it.
        if !result.success && result.error_code != ERROR_SERVICE_MARKED_FOR_DELETE {
            eprintln!(
                "FastFilesSetup: could not remove the {what} (error {:#x})",
                result.error_code
            );
            clean = false;
        }
    }

    let Some(install_dir) = get_install_directory() else {
        remove_diagnostic_state();
        return i32::from(!clean);
    };

    clean &= stop_running_client_processes(&install_dir);
    let expected_self_path = install_dir.join(SETUP_EXE_NAME);
    let self_is_installed =
        running_installer_path.is_some_and(|p| same_file_location(p, &expected_self_path));

    let wide_install = path_to_wide_null(&install_dir);
    // SAFETY: Checking install root attributes to reject reparse-point roots.
    let root_attrs = unsafe { GetFileAttributesW(wide_install.as_ptr()) };
    if root_attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        remove_diagnostic_state();
        clean &= err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND;
        return i32::from(!clean);
    }
    if (root_attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
        || (root_attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        eprintln!(
            "FastFilesSetup: refusing to uninstall through a reparse-point install directory"
        );
        return 1;
    }

    let pattern = path_to_wide_null(&install_dir.join("*"));
    let mut find_data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is NUL-terminated.
    let raw_find = unsafe { FindFirstFileW(pattern.as_ptr(), &mut find_data) };
    if let Some(guard) = FindGuard::from_raw(raw_find) {
        loop {
            let name = wide_null_to_string(&find_data.cFileName);
            if name != "." && name != ".." {
                let child = install_dir.join(&name);
                if !(self_is_installed && same_file_location(&child, &expected_self_path)) {
                    let wide_child = path_to_wide_null(&child);
                    if (find_data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                        if (find_data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            // SAFETY: Remove reparse child without traversing target.
                            if unsafe { RemoveDirectoryW(wide_child.as_ptr()) } == 0 {
                                clean = false;
                            }
                        } else {
                            let _ = delete_directory_tree_safe(&child, true);
                            // SAFETY: Verify child directory was removed.
                            if unsafe { GetFileAttributesW(wide_child.as_ptr()) }
                                != INVALID_FILE_ATTRIBUTES
                            {
                                clean = false;
                            }
                        }
                    } else {
                        // SAFETY: Deleting installed file.
                        let deleted = unsafe { DeleteFileW(wide_child.as_ptr()) } != 0;
                        if !deleted {
                            // SAFETY: Thread-local `GetLastError` read after `DeleteFileW`.
                            let err = unsafe { GetLastError() };
                            if err != ERROR_FILE_NOT_FOUND {
                                clean = false;
                            }
                        }
                    }
                }
            }
            // SAFETY: `guard` is valid.
            if unsafe { FindNextFileW(guard.as_raw(), &mut find_data) } == 0 {
                break;
            }
        }
    } else {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        if err != ERROR_FILE_NOT_FOUND && err != ERROR_PATH_NOT_FOUND {
            clean = false;
        }
    }

    // SAFETY: Removing install directory (expected to remain only when running installed uninstaller).
    if unsafe { RemoveDirectoryW(wide_install.as_ptr()) } == 0 && !self_is_installed {
        clean = false;
    }

    remove_diagnostic_state();
    i32::from(!clean)
}

/// Read-only installation status summary for `FastFilesSetup status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallStatus {
    pub install_dir: String,
    pub install_dir_exists: bool,
    pub service_registered: bool,
    pub service_running: bool,
    pub group_present: bool,
    pub installed_version: Option<String>,
}

/// Inspects current machine installation state without requiring elevation.
pub fn query_install_status() -> InstallStatus {
    let install_dir_path = get_install_directory().unwrap_or_default();
    let install_dir_exists = !install_dir_path.as_os_str().is_empty() && install_dir_path.is_dir();
    let service_registered = service_is_registered();
    let service_running = if service_registered {
        service_is_running()
    } else {
        false
    };
    let group_present = lookup_account_sid(AUTHORIZED_CLIENT_GROUP_NAME).is_some();
    let installed_version = if install_dir_exists {
        read_authenticated_package_manifest(&install_dir_path, &approved_package_signers(), None)
            .map(|m| m.release.product_version)
    } else {
        None
    };

    InstallStatus {
        install_dir: install_dir_path.to_string_lossy().into_owned(),
        install_dir_exists,
        service_registered,
        service_running,
        group_present,
        installed_version,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_persons_account_is_given_access_to_the_service() {
        let me = get_current_user_sam_name().expect("current user");
        assert_eq!(client_user_to_enrol(None).as_ref(), Some(&me));
        assert_eq!(client_user_to_enrol(Some(&me)).as_ref(), Some(&me));
        for not_a_person in ["", r"NT SERVICE\TrustedInstaller", r"no-such-host\nobody"] {
            assert_eq!(client_user_to_enrol(Some(not_a_person)), None);
        }
    }

    #[test]
    fn a_backup_left_by_an_interrupted_upgrade_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let backup = backup_root_directory(dir.path());
        let payload = backup_payload_directory(dir.path());
        fs::create_dir_all(&payload).unwrap();
        fs::write(payload.join(UI_EXE_NAME), b"old").unwrap();
        fs::write(backup_state_file_path(dir.path()), b"old").unwrap();

        // The temp directory belongs to the user who runs the test, not to an administrator.
        assert!(create_backup_directories(dir.path(), false));
        assert!(!backup_state_file_path(dir.path()).exists());
        assert_eq!(fs::read_dir(&payload).unwrap().count(), 0);

        // A link in its place is not followed and still stops the upgrade.
        fs::remove_dir_all(&backup).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("keep.txt"), b"keep").unwrap();
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&backup)
            .arg(&elsewhere)
            .output()
            .unwrap();
        assert!(linked.status.success());
        assert!(!create_backup_directories(dir.path(), false));
        assert!(elsewhere.join("keep.txt").exists());
    }
}
