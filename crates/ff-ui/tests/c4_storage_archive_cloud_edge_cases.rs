//! Gate 2 C4 empirical probes & regression tests for `ff-ui`:
//! - `ParallelStorageScanner` 20x repeated multi-dir work-stealing wakeup/stall stress & mutual junction cycles
//! - `ArchiveOperations` junction-cycle compression safety, decompression bomb/size guard, mixed-case `.TAR.GZ`, cancellation
//! - `PreviewController` cloud-placeholder attribute matrix & directory-with-text-extension handling

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ff_ui::features::preview_controller::{
    is_dehydrated_cloud_placeholder, is_dehydrated_cloud_placeholder_path,
};
use ff_ui::features::{ArchiveOperations, ParallelStorageScanner, PreviewController, ScanOptions};
use ff_ui::shell_bridge::{BridgePreviewDescriptor, BridgePreviewKind, BridgePreviewState};
use ff_ui_core::preview_model::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
};
use ff_ui_win32::util::to_wide_null;
use flate2::Compression;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_SPARSE_FILE, FILE_ATTRIBUTE_UNPINNED, FILE_FLAGS_AND_ATTRIBUTES,
    SetFileAttributesW,
};
use windows_core::PCWSTR;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn create_directory_junction(junction: &Path, target: &Path) -> bool {
    let status = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .output();
    match status {
        Ok(out) => out.status.success(),
        Err(_) => false,
    }
}

#[test]
fn c4_parallel_storage_scanner_20x_work_stealing_stress_and_mutual_junction_cycles() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("stress_root");

    // Build 64 nested/sibling directories with 320 files total + mutual junction cycles.
    let mut expected_bytes = 0u64;
    for g in 0..8 {
        let group = root.join(format!("grp_{g}"));
        fs::create_dir_all(&group).expect("mkdir group");
        for s in 0..7 {
            let sub = group.join(format!("sub_{s}"));
            fs::create_dir_all(&sub).expect("mkdir sub");
            for f in 0..5 {
                let sz = ((g * 7 + s + f) * 13 + 32) as u64;
                fs::write(sub.join(format!("file_{f}.txt")), vec![b'x'; sz as usize])
                    .expect("write file");
                expected_bytes += sz;
            }
        }
    }
    // 8 group dirs + 56 sub dirs = 64 folders, 8 * 7 * 5 = 280 files.
    // Add mutual junction cycle `grp_0/to_grp_1 -> grp_1` and `grp_1/to_grp_0 -> grp_0`,
    // plus `grp_2/to_root -> root`.
    assert!(create_directory_junction(
        &root.join("grp_0").join("to_grp_1"),
        &root.join("grp_1")
    ));
    assert!(create_directory_junction(
        &root.join("grp_1").join("to_grp_0"),
        &root.join("grp_0")
    ));
    assert!(create_directory_junction(
        &root.join("grp_2").join("to_root"),
        &root
    ));

    let root_str = root.to_string_lossy().into_owned();
    for iter in 0..20 {
        let result: Arc<Mutex<Option<Arc<ff_ui_core::storage::StorageTree>>>> =
            Arc::new(Mutex::new(None));
        let res_clone = Arc::clone(&result);
        let done = Arc::new(AtomicBool::new(false));
        let done_clone = Arc::clone(&done);

        let scanner = ParallelStorageScanner::new();
        let start = Instant::now();
        let ok = scanner.start_scan(
            &root_str,
            Some(Box::new(move |_f, _d, _b, tree| {
                if let Some(t) = tree {
                    *res_clone.lock() = Some(t);
                    done_clone.store(true, Ordering::Release);
                }
            })),
            ScanOptions {
                worker_threads: 4,
                progress_interval_ms: 50,
                snapshot_interval_ms: 100,
                use_allocated_for_order: false,
                emit_progressive_snapshots: iter % 2 == 0,
            },
        );
        assert!(ok, "start_scan failed on iter {iter}");

        // Poll with explicit 10s stall guard before joining.
        while !done.load(Ordering::Acquire) {
            if start.elapsed() > Duration::from_secs(10) {
                scanner.cancel();
                panic!("ParallelStorageScanner stalled / missed wakeup on iteration {iter}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        scanner.wait();

        let tree = result.lock().take().expect("final tree emitted");
        assert!(tree.scan_complete, "iter {iter} scan_complete=false");
        assert!(!tree.is_partial, "iter {iter} unexpected is_partial");
        assert_eq!(tree.nodes[0].file_count, 280, "iter {iter} file_count");
        assert_eq!(tree.nodes[0].folder_count, 64, "iter {iter} folder_count");
        assert_eq!(
            tree.nodes[0].logical_bytes, expected_bytes,
            "iter {iter} logical_bytes"
        );
    }
}

#[test]
fn c4_archive_compress_skips_windows_directory_junction_cycles() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("src_tree");
    let sub = src.join("sub");
    fs::create_dir_all(&sub).expect("mkdir sub");
    fs::write(sub.join("data.txt"), b"hello-junction").expect("write data");

    // Self-referential NTFS directory junction `src_tree/sub/loop_back -> src_tree`
    assert!(create_directory_junction(&sub.join("loop_back"), &src));

    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).expect("mkdir out");

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let src_str = src.to_string_lossy().into_owned();
    let out_str = out_dir.to_string_lossy().into_owned();

    let handle = std::thread::spawn(move || {
        ArchiveOperations::compress_to_zip_sync(&[src_str], &out_str, &cancel_worker)
    });

    // If `add_path_to_zip` fails to recognize NTFS junctions (because `FileType::is_symlink`
    // only checks symlinks, not mount-point junctions), it will infinitely recurse until cancelled or error!
    let start = Instant::now();
    while !handle.is_finished() && start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !handle.is_finished() {
        cancel.store(true, Ordering::Release);
    }
    let res = handle.join().expect("join compress worker");
    assert!(
        res.succeeded,
        "compress_to_zip_sync must skip NTFS directory junction cycles instead of recursing/failing: {}",
        res.summary
    );
    assert!(
        res.summary.contains("1 file; 1 link"),
        "a link that is not in the ZIP must be mentioned: {}",
        res.summary
    );
}

#[test]
fn c4_archive_extract_mixed_case_targz_and_cancellation_cleanup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("bundle");
    fs::create_dir_all(&src).expect("mkdir");
    fs::write(src.join("item.txt"), b"payload").expect("write");

    let tgz_path = dir.path().join("MY_ARCHIVE.TAR.GZ");
    {
        let gz_file = File::create(&tgz_path).expect("create MY_ARCHIVE.TAR.GZ");
        let encoder = GzEncoder::new(gz_file, Compression::default());
        let mut builder = tar::Builder::new(encoder);
        builder.append_dir_all("bundle", &src).expect("append_dir");
        builder.into_inner().unwrap().finish().unwrap();
    }

    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).expect("mkdir out");

    // Pre-cancelled extraction must fail cleanly and leave zero leftover dir
    let pre_cancel = AtomicBool::new(true);
    let cancel_res = ArchiveOperations::extract_archive_sync(
        &tgz_path.to_string_lossy(),
        &out_dir.to_string_lossy(),
        &pre_cancel,
    );
    assert!(!cancel_res.succeeded);
    assert_eq!(fs::read_dir(&out_dir).unwrap().count(), 0);

    // Normal extraction on uppercase `.TAR.GZ`
    let no_cancel = AtomicBool::new(false);
    let ok_res = ArchiveOperations::extract_archive_sync(
        &tgz_path.to_string_lossy(),
        &out_dir.to_string_lossy(),
        &no_cancel,
    );
    assert!(ok_res.succeeded, "{}", ok_res.summary);
    let extracted_folder_name = Path::new(&ok_res.output_path)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        extracted_folder_name, "MY_ARCHIVE",
        "Mixed-case .TAR.GZ stem must strip `.TAR.GZ`, got `{extracted_folder_name}`"
    );
}

#[test]
fn c4_archive_extract_rejects_zip_bomb_exceeding_uncompressed_safety_limit() {
    // Craft a small compressed ZIP containing a 64 MiB all-zero entry (~64 KiB compressed)
    // to probe whether ArchiveOperations enforces an uncompressed size / bomb guard.
    let dir = tempfile::tempdir().expect("tempdir");
    let bomb_zip = dir.path().join("bomb.zip");
    {
        let f = File::create(&bomb_zip).expect("create bomb.zip");
        let mut w = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        w.start_file("zeros.bin", opts).expect("start_file");
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..64 {
            w.write_all(&chunk).expect("write bomb chunk");
        }
        w.finish().expect("finish bomb");
    }

    // Also probe a 64 MiB .gz bomb
    let bomb_gz = dir.path().join("bomb.bin.gz");
    {
        let f = File::create(&bomb_gz).expect("create bomb.bin.gz");
        let mut enc = GzEncoder::new(f, Compression::fast());
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..64 {
            enc.write_all(&chunk).expect("write gz bomb");
        }
        enc.finish().expect("finish gz bomb");
    }

    let out_dir = dir.path().join("out");
    fs::create_dir_all(&out_dir).expect("mkdir out");
    let cancel = AtomicBool::new(false);

    // Note: Check compressed size is tiny (~64 KB) vs 64 MiB uncompressed.
    let zip_len = fs::metadata(&bomb_zip).unwrap().len();
    assert!(zip_len < 512 * 1024, "zip bomb compressed len = {zip_len}");

    // Note: we only test whether there's a bomb limit; if none exists, 64 MiB writes quickly
    // without filling disk, and we report the lack of decompression bomb cap!
    let zip_res = ArchiveOperations::extract_archive_sync(
        &bomb_zip.to_string_lossy(),
        &out_dir.to_string_lossy(),
        &cancel,
    );
    // Clean up extracted file immediately if extracted
    if zip_res.succeeded && !zip_res.output_path.is_empty() {
        let _ = fs::remove_dir_all(&zip_res.output_path);
    }
    assert!(
        !zip_res.succeeded,
        "ZIP decompression bomb (compressed {zip_len}B -> 64 MiB, ratio >1000x) was extracted without any safety cap!"
    );
}

#[test]
fn c4_preview_controller_cloud_placeholder_attribute_matrix_and_dir_handling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let text_file = dir.path().join("hello.txt");
    fs::write(&text_file, "hello cloud safety").expect("write txt");

    // 1. Pure attribute+tag matrix for `is_dehydrated_cloud_placeholder`
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
    const IO_REPARSE_TAG_CLOUD_1: u32 = 0x9000_101A;

    // UNPINNED alone or combined with SPARSE_FILE (non-reparse) must NOT be treated as dehydrated!
    assert!(!is_dehydrated_cloud_placeholder(
        FILE_ATTRIBUTE_UNPINNED.0,
        0
    ));
    assert!(!is_dehydrated_cloud_placeholder(
        FILE_ATTRIBUTE_UNPINNED.0 | FILE_ATTRIBUTE_SPARSE_FILE.0,
        0
    ));
    // Non-cloud reparse points (mount point / symlink) + UNPINNED must NOT be treated as dehydrated!
    assert!(!is_dehydrated_cloud_placeholder(
        FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_UNPINNED.0,
        IO_REPARSE_TAG_MOUNT_POINT
    ));
    assert!(!is_dehydrated_cloud_placeholder(
        FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_UNPINNED.0,
        IO_REPARSE_TAG_SYMLINK
    ));
    // Real cloud reparse tag + REPARSE_POINT + UNPINNED (without IN_SYNC or with OFFLINE)
    assert!(is_dehydrated_cloud_placeholder(
        FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_UNPINNED.0,
        IO_REPARSE_TAG_CLOUD
    ));
    assert!(is_dehydrated_cloud_placeholder(
        FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_UNPINNED.0 | FILE_ATTRIBUTE_SPARSE_FILE.0,
        IO_REPARSE_TAG_CLOUD_1
    ));
    // OFFLINE, RECALL_ON_OPEN, RECALL_ON_DATA_ACCESS with or without UNPINNED / SPARSE_FILE
    for base in [
        FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_RECALL_ON_OPEN,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    ] {
        assert!(is_dehydrated_cloud_placeholder(base, 0));
        assert!(is_dehydrated_cloud_placeholder(
            base | FILE_ATTRIBUTE_UNPINNED.0 | FILE_ATTRIBUTE_SPARSE_FILE.0,
            0
        ));
    }

    // 2. PreviewController evaluate_sync with UNPINNED+SPARSE on real file vs OFFLINE on real file
    let ctrl = PreviewController::with_completion(Box::new(|_, _| {}));
    let unpinned_sparse = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: text_file.to_string_lossy().into_owned(),
        attributes: FILE_ATTRIBUTE_UNPINNED.0 | FILE_ATTRIBUTE_SPARSE_FILE.0,
        ..Default::default()
    });
    assert_eq!(unpinned_sparse.state, BridgePreviewState::Ready);
    assert_eq!(unpinned_sparse.kind, BridgePreviewKind::Text);

    // Real on-disk OFFLINE file must be detected even if caller passed attributes = 0
    let disk_offline = dir.path().join("disk_offline.txt");
    fs::write(&disk_offline, [0xFFu8; 64]).expect("write disk_offline");
    let disk_offline_w = to_wide_null(&disk_offline.to_string_lossy());
    // SAFETY: Setting OFFLINE attribute on temp file.
    unsafe {
        SetFileAttributesW(
            PCWSTR(disk_offline_w.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_OFFLINE),
        )
        .expect("SetFileAttributesW");
    }
    assert!(is_dehydrated_cloud_placeholder_path(
        &disk_offline.to_string_lossy()
    ));
    let disk_offline_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: disk_offline.to_string_lossy().into_owned(),
        attributes: 0,
        ..Default::default()
    });
    // Reset attribute for tempdir cleanup
    // SAFETY: Restoring normal attribute on temp file.
    unsafe {
        let _ = SetFileAttributesW(PCWSTR(disk_offline_w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
    }
    assert_eq!(disk_offline_res.state, BridgePreviewState::CloudPlaceholder);

    // 3. Directory named `folder.txt` or `photos.png` must return `Unsupported`, not `PermissionDenied`!
    let dir_txt = dir.path().join("folder.txt");
    fs::create_dir_all(&dir_txt).expect("mkdir folder.txt");
    let dir_res = ctrl.evaluate_sync(&BridgePreviewDescriptor {
        path: dir_txt.to_string_lossy().into_owned(),
        is_directory: true,
        attributes: FILE_ATTRIBUTE_DIRECTORY.0,
        ..Default::default()
    });
    assert_eq!(
        dir_res.state,
        BridgePreviewState::Unsupported,
        "Directory named `folder.txt` should be Unsupported, got {:?}",
        dir_res.state
    );
}
