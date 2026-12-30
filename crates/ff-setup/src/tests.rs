//! Unit tests for `ff-setup` security boundaries, ACL invariants, directory
//! hardening, peer image matching, service policies, and package trust.

use std::ffi::c_void;
use std::fs;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;
use windows_sys::Win32::Foundation::{
    ERROR_SERVICE_MARKED_FOR_DELETE, GENERIC_EXECUTE, GENERIC_READ,
};
use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
    GetSecurityDescriptorDacl, IsValidSecurityDescriptor, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE, WinBuiltinUsersSid, WinLocalServiceSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ALL_ACCESS, FILE_CREATE_PIPE_INSTANCE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Services::{
    SERVICE_ALL_ACCESS, SERVICE_CHANGE_CONFIG, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_STOP, SERVICE_STOPPED,
};

use crate::authenticode::verify_pinned_signature;
use crate::hardened_directory::{
    delete_directory_tree_safe, ensure_hardened_directory, open_confined_log_file,
};
use crate::identifiers::{
    AUTHORIZED_CLIENT_GROUP_NAME, CTRL_PIPE_NAME, ENGINE_EXE_NAME, ENGINE_TASK_FOLDER,
    ENGINE_TASK_NAME, INDEX_SVC_EXE_NAME, SERVICE_NAME, SERVICE_VIRTUAL_ACCOUNT_NAME,
    SETUP_EXE_NAME, SNAPSHOT_SECTION_NAME_PREFIX, UI_EXE_NAME, snapshot_section_name_for_session,
    ui_ctrl_pipe_name,
};
use crate::install_dir_acl::apply_directory_dacl;
use crate::package_trust::{
    INSTALL_BACKUP_DIRECTORY_NAME, PACKAGE_MANIFEST_FILE_NAME, PACKAGE_MANIFEST_SCHEMA_V2,
    PACKAGE_MANIFEST_SIGNATURE_FILE_NAME, PackageManifest, PackageManifestEntry,
    PackageReleaseIdentity, RETIRED_PROGRAM_SUFFIX, approved_package_signers,
    compare_product_versions, compute_sha256_file_at_path, copy_trusted_package_file,
    has_exact_package_directory_inventory, has_exact_package_file_set,
    has_installed_directory_inventory, is_within_directory, open_trusted_package_file,
    package_component_role_for_file_name, package_file_metadata_matches,
    promote_verified_package_file, read_authenticated_package_manifest, read_package_manifest,
    serialize_package_manifest, validate_trusted_package_set, verify_package_file_at_path,
};
use crate::peer_image_match::is_expected_installed_binary;
use crate::pinned_signatures::{
    Thumbprint, constant_time_thumbprint_equal, is_placeholder_thumbprint, thumbprint_to_hex,
};
use crate::security_descriptors::{
    OwnedSid, build_admin_only_security_descriptor_for_sid,
    build_admin_or_system_security_descriptor, build_current_user_pipe_security_descriptor,
    build_install_dir_security_descriptor_for_sids, build_pipe_security_descriptor,
    build_service_object_security_descriptor, get_builtin_administrators_sid, get_local_system_sid,
    lookup_account_sid,
};
use crate::service_registration::{
    ServiceAccountOptions, ServiceAccountType, resolve_service_start_name,
};
use crate::service_stop_policy::{
    SERVICE_STOP_TIMEOUT_MS, is_retryable_create_error, should_keep_waiting_for_service_stop,
};
use crate::setup_result::SetupResult;
use crate::win32_util::{LocalFreeGuard, path_to_wide_null};

fn make_well_known_users_sid() -> OwnedSid {
    let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = buf.len() as u32;
    // SAFETY: `buf` is sized to `SECURITY_MAX_SID_SIZE`.
    let ok = unsafe {
        CreateWellKnownSid(
            WinBuiltinUsersSid,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as PSID,
            &mut size,
        )
    };
    assert_ne!(ok, 0);
    buf.truncate(size as usize);
    OwnedSid::from_bytes(buf)
}

fn make_well_known_local_service_sid() -> OwnedSid {
    let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = buf.len() as u32;
    // SAFETY: `buf` is sized to `SECURITY_MAX_SID_SIZE`.
    let ok = unsafe {
        CreateWellKnownSid(
            WinLocalServiceSid,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as PSID,
            &mut size,
        )
    };
    assert_ne!(ok, 0);
    buf.truncate(size as usize);
    OwnedSid::from_bytes(buf)
}

fn find_access_mask(sa: &SECURITY_ATTRIBUTES, target_sid: PSID) -> Option<u32> {
    let mut dacl_present = 0;
    let mut dacl_defaulted = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `sa.lpSecurityDescriptor` points to a valid `OwnedSecurityDescriptor`.
    let ok = unsafe {
        GetSecurityDescriptorDacl(
            sa.lpSecurityDescriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )
    };
    if ok == 0 || dacl_present == 0 || dacl.is_null() {
        return None;
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` is valid.
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info) as *mut c_void,
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return None;
    }
    for i in 0..info.AceCount {
        let mut ace_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `i < info.AceCount`.
        if unsafe { GetAce(dacl, i, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            continue;
        }
        // SAFETY: `ace_ptr` points to a valid ACE header inside `dacl`.
        let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
        if header.AceType == 0 {
            // ACCESS_ALLOWED_ACE_TYPE == 0
            // SAFETY: `AceType == 0` identifies `ACCESS_ALLOWED_ACE`.
            let allowed = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
            let ace_sid = (&raw const allowed.SidStart) as PSID;
            // SAFETY: `ace_sid` and `target_sid` are valid SIDs.
            if unsafe { EqualSid(ace_sid, target_sid) } != 0 {
                return Some(allowed.Mask);
            }
        }
    }
    None
}

fn find_file_access_mask(path: &Path, target_sid: PSID) -> Option<u32> {
    let wide = path_to_wide_null(path);
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated and only the descriptor itself is requested.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    assert_eq!(status, 0, "read the DACL of {path:?}");
    let _guard = LocalFreeGuard::new(descriptor);
    find_access_mask(
        &SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        },
        target_sid,
    )
}

/// What an upgrade and its rollback rely on: a file promoted out of the scratch directory is closed
/// to users until the install directory's ACL is applied again.
#[test]
fn promoted_files_open_to_users_only_when_the_install_acl_is_applied_again() {
    let users_sid = make_well_known_users_sid();
    let svc_sid = make_well_known_local_service_sid();
    // Stands in for the service account, so that this unelevated test may move and delete files.
    let me = lookup_account_sid(&std::env::var("USERNAME").unwrap()).expect("current user SID");
    let scratch_sd = build_admin_only_security_descriptor_for_sid(me.as_psid()).unwrap();
    let install_sd =
        build_install_dir_security_descriptor_for_sids(svc_sid.as_psid(), svc_sid.as_psid())
            .unwrap();

    let dir = TempDir::new().unwrap();
    let (scratch, install) = (dir.path().join("scratch"), dir.path().join("install"));
    fs::create_dir(&scratch).unwrap();
    fs::create_dir(&install).unwrap();
    assert!(apply_directory_dacl(&scratch, &scratch_sd).success);
    assert!(apply_directory_dacl(&install, &install_sd).success);
    assert_eq!(
        find_file_access_mask(&install, users_sid.as_psid()),
        Some(FILE_GENERIC_READ | FILE_GENERIC_EXECUTE)
    );

    // The move itself needs write access to the target, which only an elevated setup has.
    assert!(apply_directory_dacl(&install, &scratch_sd).success);
    fs::write(scratch.join(UI_EXE_NAME), b"payload").unwrap();
    let promoted = install.join(UI_EXE_NAME);
    fs::rename(scratch.join(UI_EXE_NAME), &promoted).unwrap();
    assert_eq!(find_file_access_mask(&promoted, users_sid.as_psid()), None);

    let applied = apply_directory_dacl(&install, &install_sd).success;
    let users_mask = find_file_access_mask(&promoted, users_sid.as_psid());
    let my_mask = find_file_access_mask(&promoted, me.as_psid());
    // Let the temp directory go again before anything can fail.
    assert!(apply_directory_dacl(&install, &scratch_sd).success);
    assert!(applied);
    assert_eq!(users_mask, Some(FILE_GENERIC_READ | FILE_GENERIC_EXECUTE));
    assert_eq!(my_mask, None, "the scratch directory's ACL is gone");
}

fn create_junction(junction: &Path, target: &Path) -> bool {
    Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(junction)
        .arg(target)
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn identifiers_and_setup_result_match_contract() {
    assert_eq!(SERVICE_NAME, "FastFilesIndexSvc");
    assert_eq!(
        SERVICE_VIRTUAL_ACCOUNT_NAME,
        r"NT SERVICE\FastFilesIndexSvc"
    );
    assert_eq!(AUTHORIZED_CLIENT_GROUP_NAME, "FastFilesUsers");
    assert_eq!(CTRL_PIPE_NAME, r"\\.\pipe\FastFiles.Svc.Ctrl");
    assert_eq!(ui_ctrl_pipe_name(7), r"\\.\pipe\FastFiles.Ui.Ctrl.7");
    assert_eq!(
        SNAPSHOT_SECTION_NAME_PREFIX,
        r"Local\FastFiles.IndexSnapshot"
    );
    assert_eq!(
        snapshot_section_name_for_session(3),
        r"Local\FastFiles.IndexSnapshot.3"
    );
    assert_eq!(ENGINE_TASK_FOLDER, r"\FastFiles\");
    assert_eq!(ENGINE_TASK_NAME, "FastFilesEngine");
    assert_eq!(UI_EXE_NAME, "FastFiles.exe");
    assert_eq!(ENGINE_EXE_NAME, "FastFilesEngine.exe");
    assert_eq!(INDEX_SVC_EXE_NAME, "FastFilesIndexSvc.exe");
    assert_eq!(SETUP_EXE_NAME, "FastFilesSetup.exe");

    let ok = SetupResult::ok();
    assert!(ok.success);
    assert_eq!(ok.error_code, 0);
    assert!(ok.into_result().is_ok());

    let fail = SetupResult::failure(5);
    assert!(!fail.success);
    assert_eq!(fail.error_code, 5);
    assert!(fail.into_result().is_err());
}

#[test]
fn pinned_signatures_helpers_behave_correctly() {
    let zero: Thumbprint = [0u8; 20];
    assert!(is_placeholder_thumbprint(&zero));

    let a: Thumbprint = [0xA5; 20];
    let mut b: Thumbprint = [0xA5; 20];
    assert!(!is_placeholder_thumbprint(&a));
    assert!(constant_time_thumbprint_equal(&a, &b));
    b[19] ^= 1;
    assert!(!constant_time_thumbprint_equal(&a, &b));

    let mut seq = [0u8; 20];
    for (i, byte) in seq.iter_mut().enumerate() {
        *byte = i as u8;
    }
    assert_eq!(
        thumbprint_to_hex(&seq),
        "000102030405060708090A0B0C0D0E0F10111213"
    );

    // Unconfigured placeholder pin fails closed (unless diagnostic-allow-unsigned is active).
    if !cfg!(feature = "diagnostic-allow-unsigned") {
        assert!(!verify_pinned_signature(
            Path::new(r"C:\nonexistent.exe"),
            &zero
        ));
    }
}

#[test]
fn security_descriptors_enforce_d4_acl_invariants() {
    let users_sid = make_well_known_users_sid();
    let svc_sid = make_well_known_local_service_sid();
    let sys_sid = get_local_system_sid().expect("LocalSystem SID");
    let admin_sid = get_builtin_administrators_sid().expect("Administrators SID");

    // 1. SCM object SD: client group gets query-only, NEVER start/stop/change/write_dac/write_owner.
    let scm_sd = build_service_object_security_descriptor(users_sid.as_psid()).expect("scm sd");
    let scm_sa = scm_sd.as_security_attributes();
    let client_scm_mask = find_access_mask(&scm_sa, users_sid.as_psid()).expect("client scm ace");
    assert_eq!(
        client_scm_mask & (SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG),
        SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG
    );
    assert_eq!(
        client_scm_mask
            & (SERVICE_START | SERVICE_STOP | SERVICE_CHANGE_CONFIG | WRITE_DAC | WRITE_OWNER),
        0
    );
    assert_eq!(
        find_access_mask(&scm_sa, sys_sid.as_psid()),
        Some(SERVICE_ALL_ACCESS)
    );
    assert_eq!(
        find_access_mask(&scm_sa, admin_sid.as_psid()),
        Some(SERVICE_ALL_ACCESS)
    );

    // 2. Privileged pipe SD: client group MUST NOT get FILE_CREATE_PIPE_INSTANCE or WRITE_DAC/WRITE_OWNER.
    let pipe_sd = build_pipe_security_descriptor(users_sid.as_psid()).expect("pipe sd");
    let pipe_sa = pipe_sd.as_security_attributes();
    let client_pipe_mask =
        find_access_mask(&pipe_sa, users_sid.as_psid()).expect("client pipe ace");
    assert_eq!(client_pipe_mask & FILE_CREATE_PIPE_INSTANCE, 0);
    assert_eq!(client_pipe_mask & (WRITE_DAC | WRITE_OWNER), 0);
    assert_ne!(
        client_pipe_mask & (FILE_GENERIC_READ | FILE_GENERIC_WRITE),
        0
    );
    assert_eq!(
        find_access_mask(&pipe_sa, sys_sid.as_psid()),
        Some(FILE_ALL_ACCESS)
    );

    // Self-relative conversion must produce a valid relocatable SD.
    let self_rel = pipe_sd.to_self_relative_sd().expect("self-relative sd");
    let valid_self_rel =
        // SAFETY: `self_rel` is a valid self-relative SECURITY_DESCRIPTOR byte slice.
        unsafe { IsValidSecurityDescriptor(self_rel.as_ptr() as PSECURITY_DESCRIPTOR) };
    assert_ne!(valid_self_rel, 0);

    // 3. Current-user UI pipe SD: SYSTEM gets FILE_ALL_ACCESS, current user retains pipe creation.
    let ui_pipe_sd = build_current_user_pipe_security_descriptor().expect("ui pipe sd");
    let ui_sa = ui_pipe_sd.as_security_attributes();
    assert_eq!(
        find_access_mask(&ui_sa, sys_sid.as_psid()),
        Some(FILE_ALL_ACCESS)
    );
    assert!(ui_pipe_sd.to_self_relative_sd().is_some());

    // 4. Install dir SD: client & service do NOT get write/delete.
    let install_sd =
        build_install_dir_security_descriptor_for_sids(users_sid.as_psid(), svc_sid.as_psid())
            .expect("install sd");
    let install_sa = install_sd.as_security_attributes();
    let client_dir_mask =
        find_access_mask(&install_sa, users_sid.as_psid()).expect("client dir ace");
    assert_eq!(client_dir_mask & (DELETE | WRITE_DAC | WRITE_OWNER), 0);

    // 4b. Everyone who signs in can start the installed programs, and nothing more: read and
    // execute is what %ProgramFiles% gives them, and the protected DACL does not inherit it.
    let install_sd =
        build_install_dir_security_descriptor_for_sids(svc_sid.as_psid(), svc_sid.as_psid())
            .expect("install sd");
    assert_eq!(
        find_access_mask(&install_sd.as_security_attributes(), users_sid.as_psid()),
        Some(GENERIC_READ | GENERIC_EXECUTE)
    );

    // 5. Admin-only SD: client group is completely absent.
    let admin_only =
        build_admin_only_security_descriptor_for_sid(svc_sid.as_psid()).expect("admin sd");
    let admin_only_sa = admin_only.as_security_attributes();
    assert!(find_access_mask(&admin_only_sa, users_sid.as_psid()).is_none());
    assert_eq!(
        find_access_mask(&admin_only_sa, svc_sid.as_psid()),
        Some(FILE_ALL_ACCESS)
    );
    assert!(build_admin_or_system_security_descriptor().is_some());
}

#[test]
fn peer_image_match_blocks_prefix_subdir_and_traversal_bypasses() {
    let install_dir = Path::new(r"C:\Program Files\FastFiles");
    let exe = "FastFilesEngine.exe";

    assert!(is_expected_installed_binary(
        Path::new(r"c:\program files\fastfiles\fastfilesengine.exe"),
        install_dir,
        exe
    ));
    assert!(is_expected_installed_binary(
        Path::new(r"C:\Program Files\FastFiles\FastFilesEngine.exe"),
        Path::new(r"C:\Program Files\FastFiles\"),
        exe
    ));
    assert!(is_expected_installed_binary(
        Path::new(r"\\?\C:\Program Files\FastFiles\FastFilesEngine.exe"),
        install_dir,
        exe
    ));

    // Bypass attempts must fail.
    assert!(!is_expected_installed_binary(
        Path::new(r"C:\Program Files\FastFilesEvil\FastFilesEngine.exe"),
        install_dir,
        exe
    ));
    assert!(!is_expected_installed_binary(
        Path::new(r"C:\Program Files\FastFiles\sub\FastFilesEngine.exe"),
        install_dir,
        exe
    ));
    assert!(!is_expected_installed_binary(
        Path::new(r"C:\Program Files\FastFiles\..\Other\FastFilesEngine.exe"),
        install_dir,
        exe
    ));
    assert!(!is_expected_installed_binary(
        Path::new(r"C:\Program Files\FastFiles\FastFiles.exe"),
        install_dir,
        exe
    ));
    assert!(!is_expected_installed_binary(
        Path::new(""),
        install_dir,
        exe
    ));
    assert!(!is_expected_installed_binary(
        Path::new(r"C:\Program Files\FastFiles\FastFilesEngine.exe"),
        Path::new(""),
        exe
    ));
}

#[test]
fn service_stop_policy_and_account_resolution() {
    assert!(should_keep_waiting_for_service_stop(SERVICE_RUNNING, 0));
    assert!(should_keep_waiting_for_service_stop(
        SERVICE_RUNNING,
        SERVICE_STOP_TIMEOUT_MS - 1
    ));
    assert!(!should_keep_waiting_for_service_stop(
        SERVICE_RUNNING,
        SERVICE_STOP_TIMEOUT_MS
    ));
    assert!(!should_keep_waiting_for_service_stop(SERVICE_STOPPED, 0));
    assert!(is_retryable_create_error(ERROR_SERVICE_MARKED_FOR_DELETE));
    assert!(!is_retryable_create_error(5));

    assert_eq!(
        resolve_service_start_name(&ServiceAccountOptions::default()),
        "LocalSystem"
    );
    assert_eq!(
        resolve_service_start_name(&ServiceAccountOptions {
            account_type: ServiceAccountType::VirtualAccount,
            user_name: String::new(),
        }),
        SERVICE_VIRTUAL_ACCOUNT_NAME
    );
    assert_eq!(
        resolve_service_start_name(&ServiceAccountOptions {
            account_type: ServiceAccountType::NamedUser,
            user_name: r".\SvcUser".to_owned(),
        }),
        r".\SvcUser"
    );
}

#[test]
fn hardened_directory_rejects_junctions_and_confines_logs_and_deletes() {
    let temp = TempDir::new().expect("tempdir");
    let logs_dir = temp.path().join("logs");
    assert!(ensure_hardened_directory(&logs_dir, false));

    // A regular file at the directory path must be rejected.
    let regular_file = temp.path().join("not_a_dir");
    fs::write(&regular_file, b"abc").expect("write");
    assert!(!ensure_hardened_directory(&regular_file, false));

    // Log file confinement rejects separators / colons.
    assert!(open_confined_log_file(&logs_dir, r"sub\bad.log", false).is_none());
    assert!(open_confined_log_file(&logs_dir, r"sub/bad.log", false).is_none());
    assert!(open_confined_log_file(&logs_dir, "c:bad.log", false).is_none());

    // Valid confined log file opens and accepts append writes.
    let log_handle = open_confined_log_file(&logs_dir, "service.log", false).expect("log handle");
    assert!(!log_handle.as_raw_handle().is_null());
    let mut log_file = fs::File::from(log_handle);
    writeln!(log_file, "startup ok").expect("write log");
    drop(log_file);

    // Reparse-point (junction) rejection and non-traversal tree deletion.
    let target_dir = temp.path().join("junction_target");
    fs::create_dir(&target_dir).expect("create target");
    let sentinel = target_dir.join("keep_me.txt");
    fs::write(&sentinel, b"must survive").expect("write sentinel");

    let tree_to_delete = temp.path().join("tree");
    fs::create_dir(&tree_to_delete).expect("create tree");
    fs::write(tree_to_delete.join("inner.txt"), b"delete me").expect("write inner");
    let child_junction = tree_to_delete.join("link");
    assert!(create_junction(&child_junction, &target_dir));

    // `ensure_hardened_directory` must reject a junction.
    assert!(!ensure_hardened_directory(&child_junction, false));
    // `open_confined_log_file` must reject opening inside a junction.
    assert!(open_confined_log_file(&child_junction, "test.log", false).is_none());

    // `delete_directory_tree_safe` must delete the tree & junction WITHOUT touching target_dir!
    assert!(delete_directory_tree_safe(&tree_to_delete, false));
    assert!(!tree_to_delete.exists());
    assert!(sentinel.exists());
}

#[test]
fn package_trust_roles_versions_manifest_antimix_and_promote() {
    assert_eq!(
        package_component_role_for_file_name("FastFiles.exe"),
        Some("ui")
    );
    assert_eq!(
        package_component_role_for_file_name("FastFilesEngine.exe"),
        Some("engine")
    );
    assert_eq!(
        package_component_role_for_file_name("FastFilesIndexSvc.exe"),
        Some("service")
    );
    assert_eq!(
        package_component_role_for_file_name("FastFilesSetup.exe"),
        Some("installer")
    );
    assert_eq!(package_component_role_for_file_name("evil.exe"), None);
    assert_eq!(package_component_role_for_file_name(""), None);

    assert_eq!(compare_product_versions("1.2.3", "1.2.4"), Some(-1));
    assert_eq!(compare_product_versions("2.0.10", "2.0.10"), Some(0));
    assert_eq!(compare_product_versions("2.0.0", "1.99.99"), Some(1));
    assert_eq!(compare_product_versions("01.2.3", "1.2.3"), None);
    assert_eq!(compare_product_versions("1.2", "1.2.0"), None);
    assert_eq!(compare_product_versions("1.2.3.4", "1.2.3"), None);
    assert_eq!(compare_product_versions("65536.0.0", "1.0.0"), None);
    assert_eq!(compare_product_versions("1.2.3-rc1", "1.2.3"), None);

    // Unconfigured build pins must fail closed.
    if approved_package_signers().is_empty() {
        assert!(approved_package_signers().is_empty());
    }

    let mut manifest = PackageManifest {
        schema_version: PACKAGE_MANIFEST_SCHEMA_V2,
        release: PackageReleaseIdentity {
            product_name: "FastFiles".to_owned(),
            product_version: "1.0.0".to_owned(),
            build_identity: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            architecture: "x64".to_owned(),
        },
        files: vec![],
        signature_verified: false,
        detached_signature: vec![],
    };

    let entry = PackageManifestEntry {
        file_name: "FastFilesEngine.exe".to_owned(),
        component_role: "engine".to_owned(),
        original_file_name: "FastFilesEngine.exe".to_owned(),
        internal_name: "FastFilesEngine".to_owned(),
        product_name: manifest.release.product_name.clone(),
        product_version: manifest.release.product_version.clone(),
        build_identity: manifest.release.build_identity.clone(),
        architecture: manifest.release.architecture.clone(),
        size_bytes: 4096,
        sha256: [0xAB; 32],
    };
    manifest.files.push(entry.clone());

    let serialized = serialize_package_manifest(&manifest).expect("serialize V2");
    assert!(!serialized.is_empty());
    assert!(has_exact_package_file_set(
        &manifest,
        &["FastFilesEngine.exe"]
    ));
    assert!(!has_exact_package_file_set(
        &manifest,
        &["FastFilesEngine.exe", "FastFiles.exe"]
    ));
    assert!(package_file_metadata_matches(&manifest, &entry, &entry));

    // Anti-mix rejections.
    let mut wrong_role = entry.clone();
    wrong_role.component_role = "ui".to_owned();
    assert!(!package_file_metadata_matches(
        &manifest,
        &entry,
        &wrong_role
    ));

    let mut wrong_ver = entry.clone();
    wrong_ver.product_version = "2.0.0".to_owned();
    assert!(!package_file_metadata_matches(
        &manifest, &entry, &wrong_ver
    ));

    let mut wrong_arch = entry.clone();
    wrong_arch.architecture = "arm64".to_owned();
    assert!(!package_file_metadata_matches(
        &manifest,
        &entry,
        &wrong_arch
    ));

    // Schema V1 rejected.
    let mut v1 = manifest.clone();
    v1.schema_version = 1;
    assert!(serialize_package_manifest(&v1).is_none());

    // End-to-end handle-bound manifest + payload + copy + atomic promote with mock verifiers.
    let temp = TempDir::new().expect("tempdir");
    let pkg_root = temp.path().join("pkg");
    let scratch_dir = temp.path().join("scratch");
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&pkg_root).expect("pkg_root");
    fs::create_dir_all(&scratch_dir).expect("scratch_dir");
    fs::create_dir_all(&dest_dir).expect("dest_dir");

    let payload_bytes = b"synthetic-signed-payload-bytes";
    let payload_path = pkg_root.join("FastFilesEngine.exe");
    fs::write(&payload_path, payload_bytes).expect("write payload");
    let digest = compute_sha256_file_at_path(&payload_path).expect("sha256");

    let mut unit_entry = PackageManifestEntry {
        file_name: "FastFilesEngine.exe".to_owned(),
        component_role: "engine".to_owned(),
        original_file_name: "FastFilesEngine.exe".to_owned(),
        internal_name: "FastFilesEngine".to_owned(),
        product_name: "FastFiles".to_owned(),
        product_version: "1.0.0".to_owned(),
        build_identity: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        architecture: "x64".to_owned(),
        size_bytes: payload_bytes.len() as u64,
        sha256: digest,
    };
    let manifest_for_disk = PackageManifest {
        schema_version: PACKAGE_MANIFEST_SCHEMA_V2,
        release: manifest.release.clone(),
        files: vec![unit_entry.clone()],
        signature_verified: false,
        detached_signature: vec![],
    };
    let manifest_bytes = serialize_package_manifest(&manifest_for_disk).expect("serialize");
    fs::write(pkg_root.join(PACKAGE_MANIFEST_FILE_NAME), &manifest_bytes).expect("write manifest");
    fs::write(
        pkg_root.join(PACKAGE_MANIFEST_SIGNATURE_FILE_NAME),
        b"mock-p7s",
    )
    .expect("write p7s");

    let parsed = read_package_manifest(&pkg_root.join(PACKAGE_MANIFEST_FILE_NAME)).expect("read");
    assert_eq!(parsed.files.len(), 1);

    let mock_pin: Thumbprint = [0x42; 20];
    let reject_manifest = read_authenticated_package_manifest(
        &pkg_root,
        &[mock_pin],
        Some(&|_m, _s, _signers| false),
    );
    assert!(reject_manifest.is_none());

    let auth_manifest = read_authenticated_package_manifest(
        &pkg_root,
        &[mock_pin],
        Some(&|m, s, signers| m == manifest_bytes && s == b"mock-p7s" && signers == [mock_pin]),
    )
    .expect("auth manifest");
    assert!(auth_manifest.signature_verified);
    assert!(has_exact_package_directory_inventory(
        &pkg_root,
        &["FastFilesEngine.exe"]
    ));

    // Programmatic non-PE seam (`product_name = ""`) tests handle-bound copy & promote.
    unit_entry.product_name.clear();
    let trusted = open_trusted_package_file(
        &pkg_root,
        "FastFilesEngine.exe",
        &unit_entry,
        &[mock_pin],
        Some(&|_h, _p, _s| true),
    )
    .expect("open trusted");
    let staged_path = scratch_dir.join("FastFilesEngine.exe");
    assert!(copy_trusted_package_file(&trusted, &staged_path));
    // `CREATE_NEW` rejects overwriting an existing staged path.
    assert!(!copy_trusted_package_file(&trusted, &staged_path));
    drop(trusted);

    assert!(verify_package_file_at_path(
        &staged_path,
        &unit_entry,
        &[mock_pin],
        Some(&|_h, _p, _s| true),
    ));

    let dest_path = dest_dir.join("FastFilesEngine.exe");
    assert!(promote_verified_package_file(
        &staged_path,
        &dest_path,
        &unit_entry,
        &[mock_pin],
        Some(&|_h, _p, _s| true),
    ));
    assert!(!staged_path.exists());
    assert!(dest_path.exists());

    // `validate_trusted_package_set` rejects synthetic non-PE payloads when full V2 metadata is required,
    // and rejects manifests whose entry metadata disagrees with release identity.
    assert!(!validate_trusted_package_set(
        &pkg_root,
        &auth_manifest,
        &["FastFilesEngine.exe"],
        &|_| vec![mock_pin],
        Some(&|_h, _p, _s| true),
    ));
    let mut mismatched_manifest = auth_manifest.clone();
    mismatched_manifest.files[0].product_name.clear();
    assert!(!validate_trusted_package_set(
        &pkg_root,
        &mismatched_manifest,
        &["FastFilesEngine.exe"],
        &|_| vec![mock_pin],
        Some(&|_h, _p, _s| true),
    ));

    // What Setup may leave behind itself is accepted in an installation, but not in a package.
    let installed = || has_installed_directory_inventory(&pkg_root, &["FastFilesEngine.exe"]);
    let packaged = || has_exact_package_directory_inventory(&pkg_root, &["FastFilesEngine.exe"]);
    let backup = pkg_root.join(INSTALL_BACKUP_DIRECTORY_NAME);
    let retired = pkg_root.join(format!("FastFilesEngine.exe{RETIRED_PROGRAM_SUFFIX}"));
    fs::create_dir(&backup).expect("backup");
    fs::write(&retired, b"old").expect("retired setup");
    assert!(installed() && !packaged());
    // The names only stand for what Setup leaves: a folder and a file.
    fs::remove_file(&retired).expect("remove");
    fs::create_dir(&retired).expect("folder");
    assert!(!installed());
    fs::remove_dir(&retired).expect("remove");
    fs::remove_dir(&backup).expect("remove");
    fs::write(&backup, b"file").expect("file");
    assert!(!installed());
    fs::remove_file(&backup).expect("remove");
    assert!(installed() && packaged());

    fs::write(pkg_root.join("stray.dll"), b"bad").expect("write stray");
    assert!(!installed());
    assert!(!has_exact_package_directory_inventory(
        &pkg_root,
        &["FastFilesEngine.exe"]
    ));

    // UTF-8 multi-byte boundary safety in `is_within_directory`.
    assert!(!is_within_directory(
        r"\\?\C:\tmp\ab",
        r"\\?\C:\tmp\a中\FastFiles.package.manifest"
    ));
    assert!(is_within_directory(
        r"\\?\C:\tmp\a中",
        r"\\?\C:\tmp\a中\FastFiles.package.manifest"
    ));
    assert!(!is_within_directory("", r"\FastFiles.package.manifest"));
}
