//! Windows integration tests for `ParallelStorageScanner` and `ArchiveOperations`.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ff_ui::features::{
    ArchiveOperationResult, ArchiveOperations, ArchiveWorker, ParallelStorageScanner, ScanOptions,
};
use ff_ui_core::storage::{
    CushionTreemap, K_STORAGE_CATEGORY_CODE, K_STORAGE_CATEGORY_DOCUMENTS,
    K_STORAGE_CATEGORY_VIDEOS, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_CLOUD_PLACEHOLDER,
    K_STORAGE_FLAG_DIR, StorageTree, TreemapLayoutOptions,
};
use ff_ui_win32::util::to_wide_null;
use flate2::Compression;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW,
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

fn find_node<'a>(
    tree: &'a StorageTree,
    name: &str,
) -> Option<&'a ff_ui_core::storage::StorageNode> {
    tree.nodes
        .iter()
        .enumerate()
        .find(|&(idx, _)| tree.name_of(idx as u32) == name)
        .map(|(_, n)| n)
}

#[test]
fn scanner_scans_real_tree_skips_junction_loops_and_verifies_rollups() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("scan_root");
    let docs = root.join("docs");
    let media = root.join("media");
    let code = root.join("code");
    let offline_dir = root.join("offline_dir");

    fs::create_dir_all(&docs).expect("mkdir docs");
    fs::create_dir_all(&media).expect("mkdir media");
    fs::create_dir_all(&code).expect("mkdir code");
    fs::create_dir_all(&offline_dir).expect("mkdir offline_dir");

    fs::write(docs.join("readme.txt"), vec![b't'; 100]).expect("write readme");
    fs::write(media.join("clip.mp4"), vec![b'v'; 4096]).expect("write clip");
    fs::write(code.join("lib.rs"), vec![b'c'; 512]).expect("write lib");
    let cloud_path = offline_dir.join("cloud.txt");
    fs::write(&cloud_path, vec![b'o'; 256]).expect("write cloud");

    // Mark `cloud.txt` with `FILE_ATTRIBUTE_OFFLINE` on NTFS without touching file content.
    let cloud_w = to_wide_null(&cloud_path.to_string_lossy());
    // SAFETY: `cloud_w` is a NUL-terminated UTF-16 path pointing to our temp file.
    let set_ok = unsafe { SetFileAttributesW(PCWSTR(cloud_w.as_ptr()), FILE_ATTRIBUTE_OFFLINE) };
    assert!(set_ok.is_ok(), "SetFileAttributesW(OFFLINE) failed");

    // Create a reparse-point junction loop pointing `docs/loop_to_root` -> `scan_root`
    // AND a junction to an external directory with an 8 KiB file.
    let outside = dir.path().join("outside_target");
    fs::create_dir_all(&outside).expect("mkdir outside");
    fs::write(outside.join("ignored.bin"), vec![b'x'; 8192]).expect("write outside");

    let loop_junc = docs.join("loop_to_root");
    assert!(
        create_directory_junction(&loop_junc, &root),
        "mklink /J loop_to_root failed"
    );
    let ext_junc = docs.join("link_outside");
    assert!(
        create_directory_junction(&ext_junc, &outside),
        "mklink /J link_outside failed"
    );

    let tree = ParallelStorageScanner::scan_sync(
        &root.to_string_lossy(),
        ScanOptions {
            worker_threads: 4,
            use_allocated_for_order: false,
            emit_progressive_snapshots: false,
            ..Default::default()
        },
    )
    .expect("scan_sync returned tree");

    // Reset attribute so tempdir cleanup succeeds cleanly.
    // SAFETY: `cloud_w` is a valid NUL-terminated UTF-16 path.
    unsafe {
        let _ = SetFileAttributesW(PCWSTR(cloud_w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
    }

    assert!(tree.scan_complete);
    assert!(!tree.is_partial);
    assert_eq!(tree.nodes[0].file_count, 4);
    assert_eq!(tree.nodes[0].folder_count, 4);
    assert_eq!(tree.nodes[0].logical_bytes, 100 + 4096 + 512 + 256);

    // Ensure neither junction nor `ignored.bin` entered the tree.
    assert!(find_node(&tree, "loop_to_root").is_none());
    assert!(find_node(&tree, "link_outside").is_none());
    assert!(find_node(&tree, "ignored.bin").is_none());

    // Verify per-node flags, categories, and rollups.
    let media_node = find_node(&tree, "media").expect("media folder");
    assert_ne!(media_node.flags & K_STORAGE_FLAG_DIR, 0);
    assert_eq!(media_node.logical_bytes, 4096);
    assert_eq!(media_node.file_count, 1);

    let clip_node = find_node(&tree, "clip.mp4").expect("clip.mp4");
    assert_eq!(clip_node.category_index, K_STORAGE_CATEGORY_VIDEOS);
    assert_ne!(clip_node.flags & K_STORAGE_FLAG_ALLOCATED_KNOWN, 0);
    assert_eq!(clip_node.flags & K_STORAGE_FLAG_CLOUD_PLACEHOLDER, 0);

    let lib_node = find_node(&tree, "lib.rs").expect("lib.rs");
    assert_eq!(lib_node.category_index, K_STORAGE_CATEGORY_CODE);

    let readme_node = find_node(&tree, "readme.txt").expect("readme.txt");
    assert_eq!(readme_node.category_index, K_STORAGE_CATEGORY_DOCUMENTS);

    let cloud_node = find_node(&tree, "cloud.txt").expect("cloud.txt");
    assert_ne!(
        cloud_node.flags & K_STORAGE_FLAG_CLOUD_PLACEHOLDER,
        0,
        "FILE_ATTRIBUTE_OFFLINE file must carry K_STORAGE_FLAG_CLOUD_PLACEHOLDER"
    );

    // Verify CushionTreemap consumes the live scanned tree cleanly.
    let mut treemap = CushionTreemap::new();
    let opts = TreemapLayoutOptions {
        width: 400.0,
        height: 240.0,
        ..Default::default()
    };
    treemap.build_layout(&tree, &opts);
    assert_eq!(treemap.leaf_tiles().len(), 4);
}

#[test]
fn scanner_mid_scan_cancellation_terminates_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    for d in 0..40 {
        let sub = dir.path().join(format!("dir_{d:02}"));
        fs::create_dir_all(&sub).expect("mkdir sub");
        for f in 0..5 {
            fs::write(sub.join(format!("file_{f}.txt")), vec![b'a'; 128]).expect("write");
        }
    }

    let scanner = ParallelStorageScanner::new();
    let callback_count = Arc::new(AtomicUsize::new(0));
    let cb_clone = Arc::clone(&callback_count);
    let final_trees: Arc<Mutex<Vec<Arc<StorageTree>>>> = Arc::new(Mutex::new(Vec::new()));
    let trees_clone = Arc::clone(&final_trees);

    let started = scanner.start_scan(
        &dir.path().to_string_lossy(),
        Some(Box::new(move |_files, _folders, _bytes, tree| {
            cb_clone.fetch_add(1, Ordering::Relaxed);
            if let Some(t) = tree {
                trees_clone.lock().push(t);
            }
        })),
        ScanOptions {
            worker_threads: 4,
            progress_interval_ms: 50,
            snapshot_interval_ms: 100,
            use_allocated_for_order: false,
            emit_progressive_snapshots: true,
        },
    );
    assert!(started);

    scanner.cancel();
    scanner.cancel_and_wait();
    assert!(!scanner.is_scanning());

    // Final callback runs once coordinator finishes, without emitting a `scan_complete` tree.
    assert!(callback_count.load(Ordering::Relaxed) >= 1);
    for t in final_trees.lock().iter() {
        assert!(!t.scan_complete);
    }
}

#[test]
fn archive_operations_zip_tar_targz_round_trip_and_async_worker() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("bundle");
    fs::create_dir_all(src.join("nested")).expect("mkdir nested");
    fs::write(src.join("alpha.txt"), b"alpha-content").expect("write alpha");
    fs::write(src.join("nested").join("beta.bin"), b"beta-binary-payload").expect("write beta");

    assert!(ArchiveOperations::is_supported_archive_path("a.zip"));
    assert!(ArchiveOperations::is_supported_archive_path("a.tar"));
    assert!(ArchiveOperations::is_supported_archive_path("a.tar.gz"));
    assert!(ArchiveOperations::is_supported_archive_path("a.tgz"));
    assert!(!ArchiveOperations::is_supported_archive_path("a.txt"));

    // 1. Async Zip compress + extract via ArchiveWorker.
    let zip_out_dir = dir.path().join("zip_out");
    fs::create_dir_all(&zip_out_dir).expect("mkdir zip_out");
    let worker = ArchiveWorker::new();
    let (tx, rx) = crossbeam_channel::unbounded::<ArchiveOperationResult>();
    worker.compress_to_zip_async(
        vec![src.to_string_lossy().into_owned()],
        zip_out_dir.to_string_lossy().into_owned(),
        move |res| {
            let _ = tx.send(res);
        },
    );
    let comp_res = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("compress recv");
    assert!(comp_res.succeeded, "{}", comp_res.summary);
    assert!(Path::new(&comp_res.output_path).is_file());

    let extract_zip_parent = dir.path().join("extract_zip");
    fs::create_dir_all(&extract_zip_parent).expect("mkdir extract_zip");
    let (tx2, rx2) = crossbeam_channel::unbounded::<ArchiveOperationResult>();
    worker.extract_archive_async(
        comp_res.output_path.clone(),
        extract_zip_parent.to_string_lossy().into_owned(),
        move |res| {
            let _ = tx2.send(res);
        },
    );
    let ext_res = rx2
        .recv_timeout(Duration::from_secs(5))
        .expect("extract recv");
    assert!(ext_res.succeeded, "{}", ext_res.summary);
    let ext_root = PathBuf::from(&ext_res.output_path);
    assert_eq!(
        fs::read(ext_root.join("bundle").join("alpha.txt")).expect("read alpha"),
        b"alpha-content"
    );
    assert_eq!(
        fs::read(ext_root.join("bundle").join("nested").join("beta.bin")).expect("read beta"),
        b"beta-binary-payload"
    );
    worker.cancel_and_join();

    // 2. Build and extract `.tar` archive.
    let tar_path = dir.path().join("sample.tar");
    {
        let tar_file = File::create(&tar_path).expect("create tar");
        let mut builder = tar::Builder::new(tar_file);
        builder
            .append_dir_all("bundle", &src)
            .expect("append_dir_all tar");
        builder.finish().expect("finish tar");
    }
    let cancel = AtomicBool::new(false);
    let extract_tar_parent = dir.path().join("extract_tar");
    fs::create_dir_all(&extract_tar_parent).expect("mkdir extract_tar");
    let tar_res = ArchiveOperations::extract_archive_sync(
        &tar_path.to_string_lossy(),
        &extract_tar_parent.to_string_lossy(),
        &cancel,
    );
    assert!(tar_res.succeeded, "tar extract failed: {}", tar_res.summary);
    assert_eq!(
        fs::read(
            Path::new(&tar_res.output_path)
                .join("bundle")
                .join("nested")
                .join("beta.bin")
        )
        .expect("read tar beta"),
        b"beta-binary-payload"
    );

    // 3. Build and extract `.tar.gz` archive.
    let targz_path = dir.path().join("sample.tar.gz");
    {
        let gz_file = File::create(&targz_path).expect("create tar.gz");
        let encoder = GzEncoder::new(gz_file, Compression::default());
        let mut builder = tar::Builder::new(encoder);
        builder
            .append_dir_all("bundle", &src)
            .expect("append_dir_all tar.gz");
        let encoder = builder.into_inner().expect("into_inner");
        encoder.finish().expect("finish gz");
    }
    let extract_tgz_parent = dir.path().join("extract_tgz");
    fs::create_dir_all(&extract_tgz_parent).expect("mkdir extract_tgz");
    let tgz_res = ArchiveOperations::extract_archive_sync(
        &targz_path.to_string_lossy(),
        &extract_tgz_parent.to_string_lossy(),
        &cancel,
    );
    assert!(
        tgz_res.succeeded,
        "tar.gz extract failed: {}",
        tgz_res.summary
    );
    assert_eq!(
        fs::read(
            Path::new(&tgz_res.output_path)
                .join("bundle")
                .join("alpha.txt")
        )
        .expect("read tgz alpha"),
        b"alpha-content"
    );
}

fn write_raw_tar_with_header(tar_path: &Path, entry_path: &str, entry_type: tar::EntryType) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_size(if entry_type.is_file() { 4 } else { 0 });
    header.set_mode(0o644);
    let path_bytes = entry_path.as_bytes();
    let raw = header.as_mut_bytes();
    // Write raw name directly into the 100-byte ustar/GNU name field to bypass Builder sanitization.
    let copy_len = path_bytes.len().min(100);
    raw[..copy_len].copy_from_slice(&path_bytes[..copy_len]);
    if copy_len < 100 {
        raw[copy_len..100].fill(0);
    }
    if entry_type.is_symlink() || entry_type.is_hard_link() {
        let target = b"target.txt";
        raw[157..157 + target.len()].copy_from_slice(target);
    }
    header.set_cksum();

    let mut f = File::create(tar_path).expect("create raw tar");
    f.write_all(header.as_bytes()).expect("write header");
    if entry_type.is_file() {
        let mut block = [0u8; 512];
        block[..4].copy_from_slice(b"evil");
        f.write_all(&block).expect("write payload");
    }
    // Two 512-byte zero blocks terminate a tar stream.
    f.write_all(&[0u8; 1024]).expect("write eof");
}

#[test]
fn archive_extract_rejects_zip_slip_drive_letters_absolute_and_symlinks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out_dir = dir.path().join("extract_target");
    fs::create_dir_all(&out_dir).expect("mkdir out");
    let cancel = AtomicBool::new(false);

    let malicious_zip_entries = [
        "../escape.txt",
        "sub/../../escape.txt",
        "sub\\..\\escape.txt",
        "/etc/passwd",
        r"\Windows\evil.txt",
        r"C:\evil.txt",
        r"\\server\share\evil.txt",
    ];
    for (idx, bad_name) in malicious_zip_entries.iter().enumerate() {
        let zip_path = dir.path().join(format!("evil_{idx}.zip"));
        {
            let f = File::create(&zip_path).expect("create evil zip");
            let mut w = ZipWriter::new(f);
            w.start_file(
                *bad_name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .expect("start_file");
            w.write_all(b"pwn").expect("write");
            w.finish().expect("finish");
        }
        let res = ArchiveOperations::extract_archive_sync(
            &zip_path.to_string_lossy(),
            &out_dir.to_string_lossy(),
            &cancel,
        );
        assert!(!res.succeeded, "ZIP entry `{bad_name}` should be rejected");
        assert!(!dir.path().join("escape.txt").exists());
    }

    // Reject symlink entry inside ZIP (`ZipWriter::add_symlink`).
    let symlink_zip = dir.path().join("symlink.zip");
    {
        let f = File::create(&symlink_zip).expect("create symlink zip");
        let mut w = ZipWriter::new(f);
        w.add_symlink("bad_link", "../escape.txt", SimpleFileOptions::default())
            .expect("add_symlink");
        w.finish().expect("finish");
    }
    let sym_res = ArchiveOperations::extract_archive_sync(
        &symlink_zip.to_string_lossy(),
        &out_dir.to_string_lossy(),
        &cancel,
    );
    assert!(!sym_res.succeeded, "ZIP symlink entry must be rejected");

    // Reject malicious TAR entries: traversal, absolute, drive letter, symlink, hardlink.
    let tar_cases = [
        (
            "tar_traversal.tar",
            "../tar_escape.txt",
            tar::EntryType::Regular,
        ),
        ("tar_abs.tar", "/abs_tar.txt", tar::EntryType::Regular),
        (
            "tar_drive.tar",
            r"C:\drive_tar.txt",
            tar::EntryType::Regular,
        ),
        ("tar_symlink.tar", "sym", tar::EntryType::Symlink),
        ("tar_hardlink.tar", "hard", tar::EntryType::Link),
    ];
    for (fname, entry_name, kind) in tar_cases {
        let tar_path = dir.path().join(fname);
        write_raw_tar_with_header(&tar_path, entry_name, kind);
        let res = ArchiveOperations::extract_archive_sync(
            &tar_path.to_string_lossy(),
            &out_dir.to_string_lossy(),
            &cancel,
        );
        assert!(
            !res.succeeded,
            "TAR case `{fname}` (`{entry_name}`) must be rejected"
        );
        assert!(!dir.path().join("tar_escape.txt").exists());
    }

    // Reject malicious TAR.GZ entry as well.
    let tgz_evil = dir.path().join("evil.tar.gz");
    let raw_tar = dir.path().join("evil_inner.tar");
    write_raw_tar_with_header(&raw_tar, "../tgz_escape.txt", tar::EntryType::Regular);
    {
        let raw_bytes = fs::read(&raw_tar).expect("read inner tar");
        let gz_f = File::create(&tgz_evil).expect("create evil tgz");
        let mut enc = GzEncoder::new(gz_f, Compression::default());
        enc.write_all(&raw_bytes).expect("write gz");
        enc.finish().expect("finish gz");
    }
    let tgz_res = ArchiveOperations::extract_archive_sync(
        &tgz_evil.to_string_lossy(),
        &out_dir.to_string_lossy(),
        &cancel,
    );
    assert!(!tgz_res.succeeded, "TAR.GZ traversal must be rejected");
    assert!(!dir.path().join("tgz_escape.txt").exists());
    let _ = Instant::now();
}

#[test]
fn scans_nested_unicode_tree_accurately_with_lock_free_workers() {
    let dir = tempfile::tempdir().expect("tempdir");
    for i in 0..16usize {
        let sub = dir
            .path()
            .join(format!("café_{i:02}"))
            .join("nested_日本語");
        fs::create_dir_all(&sub).expect("mkdir unicode");
        fs::write(sub.join(format!("doc_{i}.RS")), vec![b'x'; 256]).expect("write rs");
        fs::write(sub.join(format!("clip_{i}.MP4")), vec![b'y'; 1024]).expect("write mp4");
    }
    let tree = ParallelStorageScanner::scan_sync(
        &dir.path().to_string_lossy(),
        ScanOptions {
            worker_threads: 4,
            ..Default::default()
        },
    )
    .expect("scan_sync returned tree");

    assert!(tree.scan_complete);
    assert_eq!(tree.nodes[0].file_count, 32);
    assert_eq!(tree.nodes[0].folder_count, 32);
    assert_eq!(tree.nodes[0].logical_bytes, 16 * (256 + 1024));
    assert!(tree.extensions.iter().any(|e| e == ".rs"));
    assert!(tree.extensions.iter().any(|e| e == ".mp4"));
}

#[test]
fn archive_operations_exclusive_outputs_collision_rejection_and_self_inclusion() {
    use std::sync::Barrier;

    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("project");
    fs::create_dir_all(src.join("sub")).expect("mkdir");
    fs::write(src.join("sub").join("notes.txt"), b"ARCHIVE_SENTINEL").expect("write");

    // 1. Self-inclusion rejected before creating output.
    let cancel = AtomicBool::new(false);
    let inside = ArchiveOperations::compress_to_zip_sync(
        &[src.to_string_lossy().into_owned()],
        &src.join("sub").to_string_lossy(),
        &cancel,
    );
    assert!(!inside.succeeded);
    assert!(!src.join("sub").join("project.zip").exists());

    // 2. Concurrent compression + extraction claim distinct outputs without truncation.
    let zip_dir = dir.path().join("zips");
    fs::create_dir_all(&zip_dir).expect("mkdir zips");
    let b = Arc::new(Barrier::new(3));
    let mut threads = Vec::new();
    for _ in 0..3 {
        let barrier = Arc::clone(&b);
        let s = src.to_string_lossy().into_owned();
        let o = zip_dir.to_string_lossy().into_owned();
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            ArchiveOperations::compress_to_zip_sync(&[s], &o, &AtomicBool::new(false))
        }));
    }
    let results: Vec<_> = threads.into_iter().map(|h| h.join().unwrap()).collect();
    for r in &results {
        assert!(r.succeeded, "{}", r.summary);
        assert!(Path::new(&r.output_path).is_file());
    }
    let unique_paths: std::collections::BTreeSet<_> =
        results.iter().map(|r| r.output_path.clone()).collect();
    assert_eq!(unique_paths.len(), 3);

    // 3. Duplicate entries inside TAR.GZ fail explicitly and preserve competing sentinel.
    let dup_tgz = dir.path().join("bundle.tar.gz");
    {
        let f = File::create(&dup_tgz).expect("create tgz");
        let enc = GzEncoder::new(f, Compression::fast());
        let mut builder = tar::Builder::new(enc);
        for (name, payload) in [
            ("Dir/Alpha.txt", b"FIRST".as_slice()),
            ("Dir/alpha.txt", b"SECOND".as_slice()),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(payload.len() as u64);
            h.set_cksum();
            builder.append_data(&mut h, name, payload).expect("append");
        }
        builder.into_inner().unwrap().finish().unwrap();
    }
    let ext_dir = dir.path().join("ext_out");
    let competing = ext_dir.join("bundle");
    fs::create_dir_all(&competing).expect("mkdir competing");
    fs::write(competing.join("sentinel.txt"), b"DO_NOT_DELETE").expect("write sentinel");

    let dup_res = ArchiveOperations::extract_archive_sync(
        &dup_tgz.to_string_lossy(),
        &ext_dir.to_string_lossy(),
        &cancel,
    );
    assert!(!dup_res.succeeded);
    assert_eq!(
        fs::read(competing.join("sentinel.txt")).expect("sentinel intact"),
        b"DO_NOT_DELETE"
    );
    assert!(!ext_dir.join("bundle (2)").exists());
}

#[test]
fn a4_a5_a6_ntfs_hard_links_alias_removal_scope_change_and_sparse_known_zero() {
    use ff_ui_core::storage::{AllocationCoverage, format_node_allocated_label};

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("hl_root");
    let folder_a = root.join("alpha");
    let folder_b = root.join("beta");
    let folder_c = root.join("gamma");
    fs::create_dir_all(&folder_a).expect("mkdir alpha");
    fs::create_dir_all(&folder_b).expect("mkdir beta");
    fs::create_dir_all(&folder_c).expect("mkdir gamma");

    // Create 3 hard-link aliases of one 64 KiB file across 3 separate folders.
    let link_a = folder_a.join("shared.bin");
    let link_b = folder_b.join("shared_b.bin");
    let link_c = folder_c.join("shared_c.bin");
    fs::write(&link_a, vec![0xA5u8; 65_536]).expect("write shared");
    fs::hard_link(&link_a, &link_b).expect("hard_link b");
    fs::hard_link(&link_a, &link_c).expect("hard_link c");

    // Create a genuine NTFS sparse file with 1 MiB logical length and 0 bytes allocated on disk!
    let sparse_path = folder_c.join("sparse_zero.bin");
    {
        let _f = File::create(&sparse_path).expect("create sparse");
    }
    let sparse_status = Command::new("fsutil")
        .args(["sparse", "setflag", &sparse_path.to_string_lossy()])
        .output()
        .expect("run fsutil sparse setflag");
    assert!(
        sparse_status.status.success(),
        "fsutil sparse setflag failed: {}",
        String::from_utf8_lossy(&sparse_status.stderr)
    );
    {
        let f = fs::OpenOptions::new()
            .write(true)
            .open(&sparse_path)
            .expect("open sparse");
        f.set_len(1_048_576).expect("set_len 1 MiB sparse");
    }

    // Compare repeated scan orders (1 thread vs 4 threads x 5 runs): identical deterministic ownership!
    for &(threads, run) in &[(1u32, 0), (4, 1), (4, 2), (4, 3), (4, 4)] {
        let tree = ParallelStorageScanner::scan_sync(
            &root.to_string_lossy(),
            ScanOptions {
                worker_threads: threads,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
        )
        .expect("scan_sync");

        assert!(tree.is_listing_complete(), "run {run} must be complete");
        assert!(!tree.identity_uncertain, "run {run} NTFS IDs are certain");
        assert_eq!(tree.root_allocation_coverage(), AllocationCoverage::Exact);
        assert_eq!(tree.nodes[0].file_count, 4, "all 3 aliases + sparse file");
        assert_eq!(
            tree.nodes[0].logical_bytes,
            3 * 65_536 + 1_048_576,
            "logical bytes preserve every path"
        );
        assert_eq!(
            tree.nodes[0].allocated_bytes, 65_536,
            "physical bytes charge shared file once and sparse zero as 0"
        );
        assert_eq!(tree.shared_file_groups, 1);
        assert_eq!(tree.shared_alias_count, 2);
        assert_eq!(tree.shared_bytes_saved, 2 * 65_536);

        let a_dir = find_node(&tree, "alpha").expect("alpha");
        let b_dir = find_node(&tree, "beta").expect("beta");
        let c_dir = find_node(&tree, "gamma").expect("gamma");
        assert_eq!(a_dir.allocated_bytes, 65_536);
        assert_eq!(b_dir.allocated_bytes, 0);
        assert_eq!(b_dir.logical_bytes, 65_536);
        assert_eq!(c_dir.allocated_bytes, 0);

        let shared_a = find_node(&tree, "shared.bin").expect("shared.bin");
        let shared_b = find_node(&tree, "shared_b.bin").expect("shared_b.bin");
        let sparse = find_node(&tree, "sparse_zero.bin").expect("sparse_zero.bin");
        assert!(!shared_a.is_hard_link_alias());
        assert!(shared_b.is_hard_link_alias());
        assert_eq!(format_node_allocated_label(shared_b), "0 B (shared)");
        assert!(sparse.is_allocated_known());
        assert!(sparse.is_sparse_or_compressed());
        assert_eq!(sparse.allocated_bytes, 0);
        assert_eq!(sparse.logical_bytes, 1_048_576);
        assert_eq!(format_node_allocated_label(sparse), "0 B");
    }

    // Scope change: scanning only `beta` charges `beta\shared_b.bin` since it's the sole alias in scope!
    let beta_only = ParallelStorageScanner::scan_sync(
        &folder_b.to_string_lossy(),
        ScanOptions {
            worker_threads: 2,
            emit_progressive_snapshots: false,
            ..Default::default()
        },
    )
    .expect("scan beta only");
    assert_eq!(beta_only.nodes[0].allocated_bytes, 65_536);
    assert_eq!(beta_only.shared_alias_count, 0);
    assert!(
        !find_node(&beta_only, "shared_b.bin")
            .unwrap()
            .is_hard_link_alias()
    );

    // Alias removal: delete the previously charged `alpha\shared.bin`; `beta\shared_b.bin` must inherit charge!
    fs::remove_file(&link_a).expect("remove link_a");
    let after_remove = ParallelStorageScanner::scan_sync(
        &root.to_string_lossy(),
        ScanOptions {
            worker_threads: 4,
            emit_progressive_snapshots: false,
            ..Default::default()
        },
    )
    .expect("scan after remove");
    assert_eq!(after_remove.nodes[0].file_count, 3);
    assert_eq!(after_remove.nodes[0].logical_bytes, 2 * 65_536 + 1_048_576);
    assert_eq!(after_remove.nodes[0].allocated_bytes, 65_536);
    assert_eq!(after_remove.shared_alias_count, 1);
    assert_eq!(
        find_node(&after_remove, "alpha").unwrap().allocated_bytes,
        0
    );
    assert_eq!(
        find_node(&after_remove, "beta").unwrap().allocated_bytes,
        65_536
    );
    assert!(
        !find_node(&after_remove, "shared_b.bin")
            .unwrap()
            .is_hard_link_alias()
    );
    assert!(
        find_node(&after_remove, "shared_c.bin")
            .unwrap()
            .is_hard_link_alias()
    );
}

#[test]
fn s4_s5_s6_s7_end_to_end_scanner_custom_categories_views_and_concurrent_replacement() {
    use std::time::Duration;

    use ff_ui::features::disk_map_view::DiskMapView;
    use ff_ui::features::storage_analysis_view::{LeaderboardTab, StorageAnalysisView};
    use ff_ui::shell_bridge::{BridgeRectF, StorageAnalysisHost};
    use ff_ui_core::storage::{
        CushionTreemap, K_STORAGE_CATEGORY_OTHER, StorageCategoryRuleset, TreemapLayoutOptions,
    };
    use ff_ui_win32::treemap_simd::render_treemap_into_bgra_bytes;

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("s4_s7_root");
    let sparse_dir = root.join("sparse_bucket");
    let phys_dir = root.join("physical_bucket");
    let docs_dir = root.join("docs_bucket");
    fs::create_dir_all(&sparse_dir).expect("mkdir sparse");
    fs::create_dir_all(&phys_dir).expect("mkdir phys");
    fs::create_dir_all(&docs_dir).expect("mkdir docs");

    // 1. Real NTFS sparse file (16 MiB logical, 0 B physical) vs physical file (11 MiB logical & physical).
    let sparse_file = sparse_dir.join("huge_sparse.rs");
    {
        let _f = File::create(&sparse_file).expect("create sparse");
    }
    let sparse_out = Command::new("fsutil")
        .args(["sparse", "setflag", &sparse_file.to_string_lossy()])
        .output()
        .expect("run fsutil sparse setflag");
    assert!(
        sparse_out.status.success(),
        "fsutil sparse setflag failed: {}",
        String::from_utf8_lossy(&sparse_out.stderr)
    );
    {
        let f = fs::OpenOptions::new()
            .write(true)
            .open(&sparse_file)
            .expect("open sparse");
        f.set_len(16 * 1024 * 1024).expect("set_len 16 MiB sparse");
    }

    let phys_file = phys_dir.join("real_code.rs");
    fs::write(&phys_file, vec![0x5Au8; 11 * 1024 * 1024]).expect("write 11 MiB physical file");

    // 2. Document + unknown extension (.xyzzy) + duplicate-precedence target (.toml).
    fs::write(docs_dir.join("spec.pdf"), vec![0x22u8; 12 * 1024 * 1024]).expect("write pdf");
    fs::write(docs_dir.join("Cargo.toml"), vec![0x33u8; 64 * 1024]).expect("write toml");
    fs::write(docs_dir.join("blob.xyzzy"), vec![0x44u8; 32 * 1024]).expect("write unknown ext");

    // Committed custom ruleset:
    // - Duplicate extension `.toml` defined in both "ConfigOld" and "RustCustom" -> last-defined ("RustCustom") wins.
    // - Unknown `.xyzzy` falls back to Other (0).
    let committed_rs = Arc::new(StorageCategoryRuleset::from_settings(
        &[
            ("ConfigOld".to_owned(), ".toml".to_owned()),
            ("RustCustom".to_owned(), ".rs;.toml".to_owned()),
            ("Papers".to_owned(), ".pdf".to_owned()),
        ],
        1,
    ));
    let rust_idx = committed_rs.find_category_index("RustCustom").unwrap();
    let papers_idx = committed_rs.find_category_index("Papers").unwrap();
    assert_eq!(committed_rs.classify_extension(".toml"), rust_idx);
    assert_eq!(
        committed_rs.classify_extension(".xyzzy"),
        K_STORAGE_CATEGORY_OTHER
    );

    let scanned = ParallelStorageScanner::scan_sync_with_categories(
        &root.to_string_lossy(),
        ScanOptions {
            worker_threads: 2,
            emit_progressive_snapshots: false,
            ..Default::default()
        },
        Some(Arc::clone(&committed_rs)),
    )
    .expect("scan_sync_with_categories");

    // Verify scanned tree carries committed custom categories directly.
    assert_eq!(scanned.category_ruleset_revision, 1);
    assert_eq!(
        find_node(&scanned, "Cargo.toml").unwrap().category_index,
        rust_idx
    );
    assert_eq!(
        find_node(&scanned, "spec.pdf").unwrap().category_index,
        papers_idx
    );
    assert_eq!(
        find_node(&scanned, "blob.xyzzy").unwrap().category_index,
        K_STORAGE_CATEGORY_OTHER
    );

    // Attach to StorageAnalysisView + DiskMapView.
    let mut analysis = StorageAnalysisView::new();
    analysis.set_bounds(BridgeRectF {
        left: 0.0,
        top: 0.0,
        right: 1200.0,
        bottom: 800.0,
    });
    analysis.set_category_ruleset(Arc::clone(&committed_rs));
    analysis.set_tree(Some(Arc::clone(&scanned)));

    // Under RustCustom + Logical: huge_sparse.rs (16 MiB) leads real_code.rs (11 MiB), sparse_bucket leads physical_bucket.
    analysis.set_active_category_filter(rust_idx as i8);
    assert!(analysis.wait_for_ranking_ready(Duration::from_secs(5)));
    assert_eq!(
        analysis.leaderboard_row_summary(0).unwrap().name,
        "huge_sparse.rs"
    );
    assert_eq!(
        analysis.leaderboard_row_summary(1).unwrap().name,
        "real_code.rs"
    );
    analysis.set_active_tab(LeaderboardTab::LargestFolders);
    assert_eq!(
        analysis.leaderboard_row_summary(0).unwrap().name,
        "sparse_bucket"
    );
    assert_eq!(
        analysis.leaderboard_row_summary(1).unwrap().name,
        "physical_bucket"
    );

    // Toggle to On Disk (Allocated): real_code.rs (11 MiB physical) overtakes huge_sparse.rs (0 B physical),
    // physical_bucket overtakes sparse_bucket, and RecentLarge drops huge_sparse.rs (< 10 MiB allocated)!
    analysis.set_use_allocated(true);
    assert!(analysis.wait_for_ranking_ready(Duration::from_secs(5)));
    assert_eq!(
        analysis.leaderboard_row_summary(0).unwrap().name,
        "physical_bucket"
    );
    analysis.set_active_tab(LeaderboardTab::LargestFiles);
    assert_eq!(
        analysis.leaderboard_row_summary(0).unwrap().name,
        "real_code.rs"
    );
    analysis.set_active_tab(LeaderboardTab::RecentLarge);
    assert_eq!(analysis.leaderboard_row_count(), 1);
    assert_eq!(
        analysis.leaderboard_row_summary(0).unwrap().name,
        "real_code.rs"
    );

    // Simulate a cancelled settings edit: a draft ruleset is constructed & discarded without committing.
    let _cancelled_draft = StorageCategoryRuleset::from_settings(
        &[("DiscardedDraft".to_owned(), ".pdf;.rs;.toml".to_owned())],
        99,
    );
    assert_eq!(analysis.category_ruleset().revision(), 1);
    assert_eq!(
        analysis.leaderboard_row_summary(0).unwrap().name,
        "real_code.rs"
    );

    // Verify DiskMapView + SIMD treemap rasterizer reflect committed custom category colors
    // and reclassify in-memory (no filesystem rescan) when a new category revision commits!
    let mut disk_map = DiskMapView::new();
    disk_map.set_category_ruleset(Arc::clone(&committed_rs));
    disk_map.set_tree(Some(Arc::clone(&scanned)));

    let opts = TreemapLayoutOptions {
        width: 240.0,
        height: 160.0,
        ..Default::default()
    };
    let mut tm_before = CushionTreemap::new();
    tm_before.build_layout(disk_map.tree().unwrap(), &opts);
    let mut bgra_before = Vec::new();
    render_treemap_into_bgra_bytes(
        &tm_before,
        disk_map.tree().unwrap(),
        &opts,
        &mut bgra_before,
    );

    // Commit a new ruleset moving .pdf and .rs into a higher-index custom category (index 11 -> distinct color!).
    let mut custom_entries: Vec<(String, String)> = (1..=10)
        .map(|i| (format!("Filler{i}"), format!(".f{i}")))
        .collect();
    custom_entries.push(("MovedAll".to_owned(), ".pdf;.rs;.toml".to_owned()));
    let committed_rs_v2 = Arc::new(StorageCategoryRuleset::from_settings(&custom_entries, 2));
    let moved_idx = committed_rs_v2.find_category_index("MovedAll").unwrap();
    assert_eq!(moved_idx, 11);

    // Reclassify BOTH views in-memory with zero rescan.
    disk_map.set_category_ruleset(Arc::clone(&committed_rs_v2));
    assert!(disk_map.wait_for_classification(Duration::from_secs(5)));
    analysis.set_category_ruleset(Arc::clone(&committed_rs_v2));
    analysis.set_active_category_filter(moved_idx as i8);
    analysis.set_active_tab(LeaderboardTab::FileExtensions);
    assert!(analysis.wait_for_ranking_ready(Duration::from_secs(5)));
    assert_eq!(analysis.leaderboard_row_count(), 3);
    assert_eq!(
        analysis.leaderboard_row_summary(0).unwrap().secondary_text,
        "MovedAll"
    );

    let mut tm_after = CushionTreemap::new();
    tm_after.build_layout(disk_map.tree().unwrap(), &opts);
    let mut bgra_after = Vec::new();
    render_treemap_into_bgra_bytes(&tm_after, disk_map.tree().unwrap(), &opts, &mut bgra_after);
    assert_ne!(
        bgra_before, bgra_after,
        "Disk Map SIMD rasterizer must use reclassified custom category colors"
    );

    // Concurrent tree replacement while rapidly switching filters settles cleanly on the final tree.
    let sub_tree = ParallelStorageScanner::scan_sync_with_categories(
        &docs_dir.to_string_lossy(),
        ScanOptions {
            worker_threads: 1,
            emit_progressive_snapshots: false,
            ..Default::default()
        },
        Some(Arc::clone(&committed_rs_v2)),
    )
    .expect("scan docs_dir");
    analysis.set_active_tab(LeaderboardTab::LargestFiles);
    analysis.set_use_allocated(false);
    analysis.set_active_category_filter(-1);
    analysis.set_tree(Some(sub_tree));
    analysis.set_active_category_filter(moved_idx as i8);
    assert!(analysis.wait_for_ranking_ready(Duration::from_secs(5)));
    assert_eq!(analysis.leaderboard_row_count(), 2); // spec.pdf + Cargo.toml (blob.xyzzy is Other!)
    assert_eq!(
        analysis.leaderboard_row_summary(0).unwrap().name,
        "spec.pdf"
    );
    assert_eq!(
        analysis.leaderboard_row_summary(1).unwrap().name,
        "Cargo.toml"
    );
}
