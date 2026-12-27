//! Black-box acceptance and regression tests for `ff-setup`.

use std::ffi::c_void;
use std::fs;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::Command;

use ff_setup::authenticode::verify_pinned_signature;
use ff_setup::hardened_directory::{
    delete_directory_tree_safe, ensure_hardened_directory, open_confined_log_file,
};
use ff_setup::identifiers::{
    AUTHORIZED_CLIENT_GROUP_NAME, CTRL_PIPE_NAME, ENGINE_EXE_NAME, ENGINE_TASK_FOLDER,
    ENGINE_TASK_NAME, INDEX_SVC_EXE_NAME, SERVICE_DISPLAY_NAME, SERVICE_NAME,
    SERVICE_VIRTUAL_ACCOUNT_NAME, SETUP_EXE_NAME, SNAPSHOT_SECTION_NAME_PREFIX, UI_EXE_NAME,
    snapshot_section_name_for_session, ui_ctrl_pipe_name,
};
use ff_setup::package_trust::{
    PACKAGE_MANIFEST_FILE_NAME, PACKAGE_MANIFEST_SCHEMA_V2, PACKAGE_MANIFEST_SIGNATURE_FILE_NAME,
    PackageManifest, PackageManifestEntry, PackageReleaseIdentity, approved_package_signers,
    compare_product_versions, compute_sha256_file_at_path, copy_trusted_package_file,
    has_exact_package_directory_inventory, has_exact_package_file_set, open_trusted_package_file,
    package_component_role_for_file_name, package_file_metadata_matches,
    promote_verified_package_file, read_authenticated_package_manifest, read_package_manifest,
    serialize_package_manifest, validate_trusted_package_set, verify_package_file_at_path,
};
use ff_setup::peer_image_match::is_expected_installed_binary;
use ff_setup::pinned_signatures::{
    Thumbprint, constant_time_thumbprint_equal, is_placeholder_thumbprint, thumbprint_to_hex,
};
use ff_setup::security_descriptors::{
    OwnedSid, build_admin_only_security_descriptor_for_sid,
    build_admin_or_system_security_descriptor, build_current_user_pipe_security_descriptor,
    build_install_dir_security_descriptor_for_sids, build_pipe_security_descriptor,
    build_service_object_security_descriptor, get_builtin_administrators_sid, get_local_system_sid,
};
use ff_setup::service_registration::{
    ServiceAccountOptions, ServiceAccountType, resolve_service_start_name,
};
use ff_setup::service_stop_policy::{
    SERVICE_STOP_TIMEOUT_MS, is_retryable_create_error, should_keep_waiting_for_service_stop,
};
use ff_setup::setup_result::SetupResult;
use tempfile::TempDir;
use windows_sys::Win32::Foundation::ERROR_SERVICE_MARKED_FOR_DELETE;
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CreateWellKnownSid, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorDacl,
    IsValidSecurityDescriptor, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SECURITY_MAX_SID_SIZE, WinBuiltinUsersSid, WinLocalServiceSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ALL_ACCESS, FILE_CREATE_PIPE_INSTANCE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Services::{
    SERVICE_ALL_ACCESS, SERVICE_CHANGE_CONFIG, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_STOP, SERVICE_STOPPED,
};

fn make_well_known_sid(sid_type: i32) -> OwnedSid {
    let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = buf.len() as u32;
    // SAFETY: `buf` has capacity `SECURITY_MAX_SID_SIZE`.
    let ok = unsafe {
        CreateWellKnownSid(
            sid_type,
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
    // SAFETY: `sa.lpSecurityDescriptor` points to an `OwnedSecurityDescriptor`.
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
    // SAFETY: `dacl` is a valid Win32 ACL.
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
            // SAFETY: `AceType == 0` identifies `ACCESS_ALLOWED_ACE`.
            let allowed = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
            let ace_sid = (&raw const allowed.SidStart) as PSID;
            // SAFETY: `ace_sid` and `target_sid` are valid Win32 SIDs.
            if unsafe { EqualSid(ace_sid, target_sid) } != 0 {
                return Some(allowed.Mask);
            }
        }
    }
    None
}

fn create_junction(junction: &Path, target: &Path) -> bool {
    Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(junction)
        .arg(target)
        .output()
        .is_ok_and(|o| o.status.success())
}

// ---------------------------------------------------------------------------
// Identifiers & SetupResult
// ---------------------------------------------------------------------------

#[test]
fn identifiers_and_setup_result_match_contract() {
    assert_eq!(SERVICE_NAME, "FastFilesIndexSvc");
    assert_eq!(SERVICE_DISPLAY_NAME, "FastFiles Index Service");
    assert_eq!(
        SERVICE_VIRTUAL_ACCOUNT_NAME,
        r"NT SERVICE\FastFilesIndexSvc"
    );
    assert_eq!(AUTHORIZED_CLIENT_GROUP_NAME, "FastFilesUsers");
    assert_eq!(CTRL_PIPE_NAME, r"\\.\pipe\FastFiles.Svc.Ctrl");
    assert_eq!(ui_ctrl_pipe_name(1), r"\\.\pipe\FastFiles.Ui.Ctrl.1");
    assert_eq!(
        SNAPSHOT_SECTION_NAME_PREFIX,
        r"Local\FastFiles.IndexSnapshot"
    );
    assert_eq!(
        snapshot_section_name_for_session(42),
        r"Local\FastFiles.IndexSnapshot.42"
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

// ---------------------------------------------------------------------------
// SecurityDescriptors ACL inspection
// ---------------------------------------------------------------------------

#[test]
fn security_descriptors_enforce_query_only_scm_and_no_pipe_create() {
    let users_sid = make_well_known_sid(WinBuiltinUsersSid);
    let svc_sid = make_well_known_sid(WinLocalServiceSid);
    let sys_sid = get_local_system_sid().expect("LocalSystem SID");
    let admin_sid = get_builtin_administrators_sid().expect("Administrators SID");

    // 1) SCM service DACL: client group gets query-only, NEVER start/stop/change/write_dac/write_owner.
    let scm_sd = build_service_object_security_descriptor(users_sid.as_psid()).expect("scm sd");
    let scm_sa = scm_sd.as_security_attributes();
    let client_scm_mask = find_access_mask(&scm_sa, users_sid.as_psid()).expect("client scm ACE");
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

    // 2) Privileged pipe DACL: client MUST NOT receive FILE_CREATE_PIPE_INSTANCE or WRITE_DAC/WRITE_OWNER.
    let pipe_sd = build_pipe_security_descriptor(users_sid.as_psid()).expect("pipe sd");
    let pipe_sa = pipe_sd.as_security_attributes();
    let client_pipe_mask =
        find_access_mask(&pipe_sa, users_sid.as_psid()).expect("client pipe ACE");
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
    assert_eq!(
        find_access_mask(&pipe_sa, admin_sid.as_psid()),
        Some(FILE_ALL_ACCESS)
    );

    let self_rel = pipe_sd.to_self_relative_sd().expect("self-relative SD");
    // SAFETY: `self_rel` is a self-relative SECURITY_DESCRIPTOR byte slice.
    let valid_sd = unsafe { IsValidSecurityDescriptor(self_rel.as_ptr() as PSECURITY_DESCRIPTOR) };
    assert_ne!(valid_sd, 0);

    // 3) Current-user UI pipe DACL
    let ui_sd = build_current_user_pipe_security_descriptor().expect("ui pipe sd");
    let ui_sa = ui_sd.as_security_attributes();
    assert_eq!(
        find_access_mask(&ui_sa, sys_sid.as_psid()),
        Some(FILE_ALL_ACCESS)
    );

    // 4) Install directory DACL: client/service read+execute only, no delete/write_dac/write_owner
    let install_sd =
        build_install_dir_security_descriptor_for_sids(users_sid.as_psid(), svc_sid.as_psid())
            .expect("install sd");
    let install_sa = install_sd.as_security_attributes();
    let client_dir_mask =
        find_access_mask(&install_sa, users_sid.as_psid()).expect("client dir ACE");
    assert_eq!(client_dir_mask & (DELETE | WRITE_DAC | WRITE_OWNER), 0);

    // 5) Admin-only DACL excludes client group
    let admin_only =
        build_admin_only_security_descriptor_for_sid(svc_sid.as_psid()).expect("admin sd");
    let admin_sa = admin_only.as_security_attributes();
    assert_eq!(find_access_mask(&admin_sa, users_sid.as_psid()), None);
    assert_eq!(
        find_access_mask(&admin_sa, svc_sid.as_psid()),
        Some(FILE_ALL_ACCESS)
    );
    assert!(build_admin_or_system_security_descriptor().is_some());
}

// ---------------------------------------------------------------------------
// PeerImageMatch bypass prevention
// ---------------------------------------------------------------------------

#[test]
fn peer_image_match_prevents_prefix_subdir_and_traversal_bypasses() {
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

    // Bypass vectors MUST fail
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

// ---------------------------------------------------------------------------
// HardenedDirectory reparse/junction refusal & safe delete
// ---------------------------------------------------------------------------

#[test]
fn hardened_directory_refuses_junctions_and_deletes_without_traversing() {
    let temp = TempDir::new().expect("tempdir");
    let logs_dir = temp.path().join("logs");
    assert!(ensure_hardened_directory(&logs_dir, false));

    // Regular file rejected
    let regular = temp.path().join("not_a_dir");
    fs::write(&regular, b"x").expect("write file");
    assert!(!ensure_hardened_directory(&regular, false));

    // Log confinement rejects separators / colons
    assert!(open_confined_log_file(&logs_dir, r"sub\bad.log", false).is_none());
    assert!(open_confined_log_file(&logs_dir, r"sub/bad.log", false).is_none());
    assert!(open_confined_log_file(&logs_dir, "c:bad.log", false).is_none());

    // Valid confined log file
    let handle = open_confined_log_file(&logs_dir, "service.log", false).expect("open confined");
    assert!(!handle.as_raw_handle().is_null());
    let mut file = fs::File::from(handle);
    writeln!(file, "ok").expect("write confined log");
    drop(file);

    // Junction refusal and safe tree delete
    let target_dir = temp.path().join("target");
    fs::create_dir(&target_dir).expect("create target");
    let sentinel = target_dir.join("keep.txt");
    fs::write(&sentinel, b"important").expect("write sentinel");

    let tree = temp.path().join("tree");
    fs::create_dir(&tree).expect("create tree");
    fs::write(tree.join("inner.txt"), b"remove").expect("write inner");
    let junction = tree.join("link");
    assert!(create_junction(&junction, &target_dir));

    assert!(!ensure_hardened_directory(&junction, false));
    assert!(open_confined_log_file(&junction, "test.log", false).is_none());

    assert!(delete_directory_tree_safe(&tree, false));
    assert!(!tree.exists());
    assert!(sentinel.exists());
}

// ---------------------------------------------------------------------------
// PackageTrust V2 manifest canonicalization & anti-mix verification
// ---------------------------------------------------------------------------

#[test]
fn package_trust_v2_manifest_canonicalization_and_antimix() {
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

    let release = PackageReleaseIdentity {
        product_name: "FastFiles".to_owned(),
        product_version: "1.0.0".to_owned(),
        build_identity: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        architecture: "x64".to_owned(),
    };
    let entry = PackageManifestEntry {
        file_name: "FastFilesEngine.exe".to_owned(),
        component_role: "engine".to_owned(),
        original_file_name: "FastFilesEngine.exe".to_owned(),
        internal_name: "FastFilesEngine".to_owned(),
        product_name: release.product_name.clone(),
        product_version: release.product_version.clone(),
        build_identity: release.build_identity.clone(),
        architecture: release.architecture.clone(),
        size_bytes: 4096,
        sha256: [0xAB; 32],
    };
    let manifest = PackageManifest {
        schema_version: PACKAGE_MANIFEST_SCHEMA_V2,
        release: release.clone(),
        files: vec![entry.clone()],
        signature_verified: false,
        detached_signature: Vec::new(),
    };

    let canonical_bytes = serialize_package_manifest(&manifest).expect("serialize V2");
    assert!(!canonical_bytes.contains(&b'\r'));
    assert!(has_exact_package_file_set(
        &manifest,
        &["FastFilesEngine.exe"]
    ));
    assert!(!has_exact_package_file_set(
        &manifest,
        &["FastFilesEngine.exe", "FastFiles.exe"]
    ));
    assert!(package_file_metadata_matches(&manifest, &entry, &entry));

    // Anti-mix metadata rejections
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

    let mut wrong_build = entry.clone();
    wrong_build.build_identity = "fedcba9876543210fedcba9876543210fedcba98".to_owned();
    assert!(!package_file_metadata_matches(
        &manifest,
        &entry,
        &wrong_build
    ));

    let mut wrong_arch = entry.clone();
    wrong_arch.architecture = "arm64".to_owned();
    assert!(!package_file_metadata_matches(
        &manifest,
        &entry,
        &wrong_arch
    ));

    // Schema V1 rejected
    let mut v1 = manifest;
    v1.schema_version = 1;
    assert_eq!(serialize_package_manifest(&v1), None);

    // Disk canonicalization & handle-bound copy/promote
    let temp = TempDir::new().expect("tempdir");
    let pkg_root = temp.path().join("pkg");
    let scratch_dir = temp.path().join("scratch");
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&pkg_root).expect("pkg_root");
    fs::create_dir_all(&scratch_dir).expect("scratch_dir");
    fs::create_dir_all(&dest_dir).expect("dest_dir");

    let payload = b"synthetic-signed-payload-bytes";
    let payload_path = pkg_root.join("FastFilesEngine.exe");
    fs::write(&payload_path, payload).expect("write payload");
    let digest = compute_sha256_file_at_path(&payload_path).expect("sha256");

    let mut disk_entry = PackageManifestEntry {
        file_name: "FastFilesEngine.exe".to_owned(),
        component_role: "engine".to_owned(),
        original_file_name: "FastFilesEngine.exe".to_owned(),
        internal_name: "FastFilesEngine".to_owned(),
        product_name: "FastFiles".to_owned(),
        product_version: "1.0.0".to_owned(),
        build_identity: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        architecture: "x64".to_owned(),
        size_bytes: payload.len() as u64,
        sha256: digest,
    };
    let disk_manifest = PackageManifest {
        schema_version: PACKAGE_MANIFEST_SCHEMA_V2,
        release,
        files: vec![disk_entry.clone()],
        signature_verified: false,
        detached_signature: Vec::new(),
    };
    let manifest_bytes = serialize_package_manifest(&disk_manifest).expect("serialize");

    // Non-canonical CRLF manifest must be rejected by read_package_manifest
    let manifest_file = pkg_root.join(PACKAGE_MANIFEST_FILE_NAME);
    let crlf_bytes: Vec<u8> = manifest_bytes
        .iter()
        .flat_map(|&b| {
            if b == b'\n' {
                vec![b'\r', b'\n']
            } else {
                vec![b]
            }
        })
        .collect();
    fs::write(&manifest_file, &crlf_bytes).expect("write crlf manifest");
    assert_eq!(read_package_manifest(&manifest_file), None);

    fs::write(&manifest_file, &manifest_bytes).expect("write canonical LF manifest");
    fs::write(
        pkg_root.join(PACKAGE_MANIFEST_SIGNATURE_FILE_NAME),
        b"mock-p7s",
    )
    .expect("write p7s");
    assert!(read_package_manifest(&manifest_file).is_some());

    let mock_pin: Thumbprint = [0x42; 20];
    assert!(
        read_authenticated_package_manifest(&pkg_root, &[mock_pin], Some(&|_, _, _| false))
            .is_none()
    );
    let auth = read_authenticated_package_manifest(
        &pkg_root,
        &[mock_pin],
        Some(&|m, s, signers| m == manifest_bytes && s == b"mock-p7s" && signers == [mock_pin]),
    )
    .expect("authenticated manifest");
    assert!(auth.signature_verified);
    assert!(has_exact_package_directory_inventory(
        &pkg_root,
        &["FastFilesEngine.exe"]
    ));

    // Handle-bound copy & atomic promote
    disk_entry.product_name.clear();
    let trusted = open_trusted_package_file(
        &pkg_root,
        "FastFilesEngine.exe",
        &disk_entry,
        &[mock_pin],
        Some(&|_, _, _| true),
    )
    .expect("open trusted");
    let staged = scratch_dir.join("FastFilesEngine.exe");
    assert!(copy_trusted_package_file(&trusted, &staged));
    assert!(!copy_trusted_package_file(&trusted, &staged));
    drop(trusted);

    assert!(verify_package_file_at_path(
        &staged,
        &disk_entry,
        &[mock_pin],
        Some(&|_, _, _| true)
    ));
    let dest = dest_dir.join("FastFilesEngine.exe");
    assert!(promote_verified_package_file(
        &staged,
        &dest,
        &disk_entry,
        &[mock_pin],
        Some(&|_, _, _| true)
    ));
    assert!(!staged.exists());
    assert!(dest.exists());

    // validate_trusted_package_set rejects non-PE dummy bytes when V2 metadata is required
    assert!(!validate_trusted_package_set(
        &pkg_root,
        &auth,
        &["FastFilesEngine.exe"],
        &|_| vec![mock_pin],
        Some(&|_, _, _| true)
    ));

    fs::write(pkg_root.join("stray.dll"), b"bad").expect("write stray");
    assert!(!has_exact_package_directory_inventory(
        &pkg_root,
        &["FastFilesEngine.exe"]
    ));
}

// ---------------------------------------------------------------------------
// PinnedSignatures constant-time equality & ServiceStopPolicy
// ---------------------------------------------------------------------------

#[test]
fn pinned_signatures_constant_time_equality_and_policies() {
    let zero: Thumbprint = [0u8; 20];
    assert!(is_placeholder_thumbprint(&zero));
    assert!(constant_time_thumbprint_equal(&zero, &zero));

    let a: Thumbprint = [0xA5; 20];
    let mut b: Thumbprint = [0xA5; 20];
    assert!(!is_placeholder_thumbprint(&a));
    assert!(constant_time_thumbprint_equal(&a, &b));
    for idx in 0..20 {
        b[idx] ^= 0x01;
        assert!(!constant_time_thumbprint_equal(&a, &b));
        b[idx] ^= 0x01;
    }

    let mut seq = [0u8; 20];
    for (i, byte) in seq.iter_mut().enumerate() {
        *byte = i as u8;
    }
    assert_eq!(
        thumbprint_to_hex(&seq),
        "000102030405060708090A0B0C0D0E0F10111213"
    );

    // Unconfigured pins fail closed (unless diagnostic-allow-unsigned feature is enabled).
    if !cfg!(feature = "diagnostic-allow-unsigned") {
        assert!(!verify_pinned_signature(
            Path::new(r"C:\missing.exe"),
            &zero
        ));
    }
    if !ff_setup::are_pinned_signatures_configured() {
        assert!(approved_package_signers().is_empty());
    }

    // Service stop & account policy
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
