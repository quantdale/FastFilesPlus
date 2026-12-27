//! Black-box acceptance and regression tests for `ff-installer`.
//!
//! Covers `InstallLifecycle` quiescence constants & single-instance mutex,
//! `decide_fresh_install_rollback`, `evaluate_startup_token_lines` (startup vs
//! shutdown tokens, missing/stale log failure), `read_utf8_lines_from_offset`,
//! and `ScratchPath` verified non-reparse directory creation.

use std::path::Path;

use ff_installer::install_lifecycle::{
    FreshInstallArtifacts, InstallMutexGuard, K_CLIENT_CLOSE_WINDOW_TIMEOUT_MS,
    K_CLIENT_TERMINATE_TIMEOUT_MS, StartupTokenVerdict, backup_payload_directory,
    backup_root_directory, backup_state_file_path, client_process_image_names,
    decide_fresh_install_rollback, evaluate_startup_token_lines, read_utf8_lines_from_offset,
    same_file_location,
};
use ff_installer::scratch_path::create_verified_scratch_directory;
use ff_setup::identifiers::{ENGINE_EXE_NAME, UI_EXE_NAME};
use tempfile::TempDir;

#[test]
fn install_lifecycle_quiescence_mutex_and_rollback_decisions() {
    assert_eq!(client_process_image_names(), [ENGINE_EXE_NAME, UI_EXE_NAME]);
    assert_eq!(K_CLIENT_CLOSE_WINDOW_TIMEOUT_MS, 10_000);
    assert_eq!(K_CLIENT_TERMINATE_TIMEOUT_MS, 5_000);

    // Per-test unique local mutex verifies single-instance exclusion and Drop release.
    let mutex_name = format!(r"Local\FastFiles.AcceptanceTest.{}", std::process::id());
    {
        let first = InstallMutexGuard::acquire(&mutex_name, None);
        assert!(!first.already_running());
        let second = InstallMutexGuard::acquire(&mutex_name, None);
        assert!(second.already_running());
    }
    let reacquired = InstallMutexGuard::acquire(&mutex_name, None);
    assert!(!reacquired.already_running());

    // Pre-existing group/dir are preserved on rollback; newly created ones are removed.
    let keep_existing = decide_fresh_install_rollback(FreshInstallArtifacts {
        group_created_this_run: false,
        install_dir_created_this_run: false,
    });
    assert!(keep_existing.unregister_service);
    assert!(keep_existing.unregister_task);
    assert!(keep_existing.unregister_metadata);
    assert!(keep_existing.reset_acl);
    assert!(keep_existing.delete_binaries);
    assert!(!keep_existing.delete_group);
    assert!(!keep_existing.remove_install_dir);

    let remove_created = decide_fresh_install_rollback(FreshInstallArtifacts {
        group_created_this_run: true,
        install_dir_created_this_run: true,
    });
    assert!(remove_created.delete_group);
    assert!(remove_created.remove_install_dir);

    let install_dir = Path::new(r"C:\Program Files\FastFiles");
    assert_eq!(
        backup_root_directory(install_dir),
        Path::new(r"C:\Program Files\FastFiles\Backup")
    );
    assert_eq!(
        backup_payload_directory(install_dir),
        Path::new(r"C:\Program Files\FastFiles\Backup\payload")
    );
    assert_eq!(
        backup_state_file_path(install_dir),
        Path::new(r"C:\Program Files\FastFiles\Backup\install-state.txt")
    );

    assert!(same_file_location(
        Path::new(r"C:\Program Files\FastFiles\FastFilesSetup.exe"),
        Path::new(r"c:\program files\fastfiles\fastfilessetup.exe"),
    ));
    assert!(!same_file_location(
        Path::new(r"C:\Program Files\FastFiles\FastFilesSetup.exe"),
        Path::new(r"C:\Temp\FastFilesSetup.exe"),
    ));
}

#[test]
fn startup_token_evaluation_distinguishes_startup_shutdown_and_stale_logs() {
    // Passed when startup-token line has privilegeEnabled=1.
    assert_eq!(
        evaluate_startup_token_lines(&[
            "booting service".to_owned(),
            "state=startup-token account=NT AUTHORITY\\SYSTEM privilegeEnabled=1".to_owned(),
        ]),
        StartupTokenVerdict::Passed
    );

    // PrivilegeMissing when privilegeEnabled=0.
    assert_eq!(
        evaluate_startup_token_lines(&["state=startup-token privilegeEnabled=0".to_owned(),]),
        StartupTokenVerdict::PrivilegeMissing
    );

    // Shutdown token or unrelated lines do NOT satisfy startup-token check.
    assert_eq!(
        evaluate_startup_token_lines(&[
            "state=shutdown-token privilegeEnabled=1".to_owned(),
            "service stopped cleanly".to_owned(),
        ]),
        StartupTokenVerdict::DiagnosticAbsent
    );
    assert_eq!(
        evaluate_startup_token_lines(&[]),
        StartupTokenVerdict::DiagnosticAbsent
    );

    // Offset-based log reading isolates current start from stale prior start lines.
    let dir = TempDir::new().expect("tempdir");
    let log_path = dir.path().join("service.log");
    let prior = "state=startup-token privilegeEnabled=1\r\n";
    let current = "state=shutdown-token privilegeEnabled=1\r\n";
    std::fs::write(&log_path, format!("{prior}{current}")).unwrap();

    let stale_offset_lines =
        read_utf8_lines_from_offset(&log_path, prior.len() as u64).expect("read from offset");
    assert_eq!(
        stale_offset_lines,
        vec!["state=shutdown-token privilegeEnabled=1"]
    );
    assert_eq!(
        evaluate_startup_token_lines(&stale_offset_lines),
        StartupTokenVerdict::DiagnosticAbsent
    );

    // Missing log returns None -> fail closed.
    assert!(read_utf8_lines_from_offset(&dir.path().join("missing.log"), 0).is_none());
    // Directory path returns None -> fail closed.
    assert!(read_utf8_lines_from_offset(dir.path(), 0).is_none());
}

#[test]
fn scratch_path_verified_non_reparse_directory_creation() {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    // `create_verified_scratch_directory` creates `%ProgramData%\FastFiles\InstallScratch\<GUID>`
    // with admin-only owner/DACL. Under non-elevated accounts, `ensure_hardened_directory` may
    // fail closed (returning `None`) if the non-admin user lacks privilege to assign Admin owner
    // or write to `%ProgramData%\FastFiles`. When it succeeds, verify every safety invariant.
    if let Some(scratch) = create_verified_scratch_directory() {
        let meta = std::fs::symlink_metadata(&scratch).expect("scratch metadata");
        assert!(meta.is_dir());
        assert_eq!(meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT, 0);
        let leaf = scratch
            .file_name()
            .and_then(|s| s.to_str())
            .expect("32-hex guid leaf");
        assert_eq!(leaf.len(), 32);
        assert!(leaf.chars().all(|c| c.is_ascii_hexdigit()));
        let _ = std::fs::remove_dir(&scratch);
    }

    // Also verify `ensure_hardened_directory` directly on a user-owned temp directory
    // (`require_trusted_admin_owner = false`) creates a non-reparse directory cleanly.
    let dir = TempDir::new().expect("tempdir");
    let target = dir.path().join("verified_scratch");
    assert!(ff_setup::hardened_directory::ensure_hardened_directory(
        &target, false
    ));
    let meta = std::fs::symlink_metadata(&target).expect("hardened metadata");
    assert!(meta.is_dir());
    assert_eq!(meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT, 0);
}
