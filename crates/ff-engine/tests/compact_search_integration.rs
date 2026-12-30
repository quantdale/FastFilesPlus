//! Integration tests and real-scale benchmark for the UFFS-inspired `CompactSearchIndex`
//! and `fastfiles.ffidx` binary cache wired through `IndexPipeline`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use ff_engine::index_pipeline::{
    CompactRebuildOutcome, CompactRefreshAction, CompactRefreshConfig, CompactRefreshScheduler,
    CompactTestHooks, IndexPipeline, SearchTimings, ShutdownCompactSnapshot,
};
use ff_indexstore::compact_cache::{
    is_compact_cache_fresh_for_db, load_compact_cache, save_compact_cache,
};
use ff_indexstore::compact_index::CompactSearchIndex;
use ff_indexstore::identity::VolumeKey;
use ff_protocol::records::{
    K_USN_FIELD_MASK_ALL, MftRecordFixedV2, MftRecordV2, UsnDeltaFixedV2, UsnDeltaV2,
};
use ff_protocol::settings::VolumeSetting;
use ff_protocol::ui_protocol::{IndexedSearchRequest, IndexedSearchStatus};
use tempfile::TempDir;

const K_USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
const K_USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
const K_USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;

const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;

fn make_mft(frn: u64, parent: u64, name: &str, size: u64, is_dir: bool) -> MftRecordV2 {
    let u16_name: Vec<u16> = name.encode_utf16().collect();
    MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: frn,
            parent_file_reference_number: parent,
            creation_time: 100,
            last_modified_time: 200,
            last_access_time: 300,
            size_bytes: size,
            allocated_size_bytes: size,
            file_attributes: if is_dir {
                K_FILE_ATTRIBUTE_DIRECTORY
            } else {
                K_FILE_ATTRIBUTE_ARCHIVE
            },
            file_name_length_chars: u16_name.len() as u16,
        },
        file_name: u16_name,
    }
}

#[test]
fn compact_index_end_to_end_pipeline_cache_and_filter_chips() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("test.db");
    let cache_path = tmp.path().join("test.ffidx");

    let pipeline = IndexPipeline::new();
    assert!(pipeline.open(&db_path.to_string_lossy(), None));

    let vol_id = pipeline.resolve_volume(&VolumeKey::new([0x44; 16], 77));
    assert!(pipeline.set_volume_available(vol_id, true, 1));
    pipeline.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    let batch = vec![
        make_mft(5, 5, "D:", 0, true),
        make_mft(10, 5, "Projects", 0, true),
        make_mft(20, 10, "FastFiles-rs", 0, true),
        make_mft(30, 20, "Cargo.toml", 2048, false),
        make_mft(31, 20, "main.rs", 16_384, false),
        make_mft(32, 20, "screenshot.png", 500_000, false),
        make_mft(33, 10, "archive.zip", 25_000_000, false),
    ];
    assert!(pipeline.apply_mft_batch_v2(vol_id, &batch));
    assert!(pipeline.rebuild_compact_index(Some(&cache_path)));
    assert!(cache_path.exists());
    pipeline.close();

    // Fresh pipeline WITHOUT opening SQLite: load ONLY binary compact cache!
    let cold_pipeline = IndexPipeline::new();
    assert!(cold_pipeline.load_compact_cache(&cache_path));
    assert_eq!(cold_pipeline.compact_record_count(), 7);

    // 1. Substring trigram search works BEFORE SQLite is even opened
    let mut t = SearchTimings::default();
    let resp = cold_pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "Cargo".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        Some(&mut t),
        None,
    );
    assert_eq!(resp.status, IndexedSearchStatus::Completed);
    assert_eq!(resp.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&resp.candidates[0].name),
        "Cargo.toml"
    );
    assert_eq!(
        String::from_utf16_lossy(&resp.candidates[0].folder),
        r"D:\Projects\FastFiles-rs"
    );

    // 2. Kind filter chip (`kind:image`)
    let resp_img = cold_pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 2,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "kind:image".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_img.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_img.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&resp_img.candidates[0].name),
        "screenshot.png"
    );

    // 3. Size filter chip (`size:>10mb`)
    let resp_big = cold_pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 3,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "size:>10mb".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_big.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_big.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&resp_big.candidates[0].name),
        "archive.zip"
    );

    // 4. Folder filter chip (`is:folder`)
    let resp_dirs = cold_pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 4,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "is:folder".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_dirs.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_dirs.candidates.len(), 2);

    // 5. Fuzzy subsequence search (`fuzzy:ffrs` -> `FastFiles-rs`, `fuzzy:cgtml` -> `Cargo.toml`)
    let resp_fuzzy = cold_pipeline.search_indexed(
        &IndexedSearchRequest {
            request_id: 5,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "fuzzy:cgtml".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_fuzzy.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_fuzzy.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&resp_fuzzy.candidates[0].name),
        "Cargo.toml"
    );
}

#[test]
fn low_rss_cold_start_stale_cache_invalidation_usn_updates_and_snapshots() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("cold_rss.db");
    let cache_path = tmp.path().join("cold_rss.ffidx");
    let vol_key = VolumeKey::new([0x55; 16], 88);

    // Phase 1: Populate DB and close cleanly WITHOUT saving `.ffidx`.
    {
        let seed = IndexPipeline::new();
        assert!(seed.open(&db_path.to_string_lossy(), None));
        let vol_id = seed.resolve_volume(&vol_key);
        assert!(seed.set_volume_available(vol_id, true, 1));
        seed.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"D:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        let batch = vec![
            make_mft(5, 5, "D:", 0, true),
            make_mft(10, 5, "Projects", 0, true),
            make_mft(20, 10, "FastFiles_project_main.rs", 12_345, false),
            make_mft(21, 10, "file_001.rs", 1024, false),
            make_mft(22, 10, "stale_only_file.txt", 512, false),
        ];
        assert!(seed.apply_mft_batch_v2(vol_id, &batch));
        seed.close();
    }
    assert!(!cache_path.exists());

    // Phase 2: Cold open WITHOUT `rebuild_all()` (Projection remains empty/cold) ->
    // `rebuild_compact_index` streams directly from Store, produces searchable results, and saves `.ffidx`.
    let cold_pipe = IndexPipeline::new();
    assert!(cold_pipe.open(&db_path.to_string_lossy(), None));
    let vol_id = cold_pipe.resolve_volume(&vol_key);
    cold_pipe.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(cold_pipe.is_volume_evicted(vol_id));
    assert_eq!(
        cold_pipe
            .get_projection_memory_diagnostics()
            .estimated_bytes,
        0,
        "Projection must remain empty before low-RSS compact build"
    );

    assert!(cold_pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(cache_path.exists());
    assert_eq!(cold_pipe.compact_record_count(), 5);
    assert!(
        cold_pipe.is_volume_evicted(vol_id),
        "rebuild_compact_index must stream from Store without populating Projection"
    );

    // Search via CompactSearchIndex works (regex prefilter + fuzzy) while Projection is cold.
    let resp_re = cold_pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: r"regex:^file_[0-9]+\.rs$".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_re.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_re.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&resp_re.candidates[0].name),
        "file_001.rs"
    );

    let resp_fz = cold_pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 2,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "fuzzy:ffpmain".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_fz.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_fz.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&resp_fz.candidates[0].name),
        "FastFiles_project_main.rs"
    );

    // Bounded directory snapshot export (used by `UiServer::publish_snapshot`) works while
    // Projection stays cold (does NOT reload the full volume into Projection!).
    let root_prefix: Vec<u16> = "D:".encode_utf16().collect();
    let snap = cold_pipe.export_directory_snapshot_bounded_pooled(vol_id, &root_prefix, 64);
    assert!(
        snap.len() >= 2,
        "expected root and Projects dir in bounded snapshot, got {}",
        snap.len()
    );
    assert!(
        cold_pipe.is_volume_evicted(vol_id),
        "bounded directory snapshot export must not reload Projection while CompactSearchIndex is active"
    );

    // Clean shutdown settles DB and stamps `.ffidx` so fresh check passes.
    let snap_compact = cold_pipe.compact_index_snapshot().expect("compact snap");
    cold_pipe.close();
    assert!(IndexPipeline::persist_compact_cache_settled(
        &cache_path,
        &db_path,
        &snap_compact
    ));
    assert!(
        is_compact_cache_fresh_for_db(&cache_path, &db_path),
        "settled .ffidx must pass pre-open freshness check"
    );

    // Phase 3: Modify DB while engine is closed (delete `stale_only_file.txt`, add `brand_new.rs`),
    // keeping `.ffidx` untouched -> Guardrail #3 MUST detect stale `.ffidx` and rebuild!
    {
        let writer = IndexPipeline::new();
        assert!(writer.open(&db_path.to_string_lossy(), None));
        let vid = writer.resolve_volume(&vol_key);
        let usn_changes = vec![
            UsnDeltaV2 {
                fixed: UsnDeltaFixedV2 {
                    file_reference_number: 22,
                    parent_file_reference_number: 10,
                    usn: 100,
                    reason: K_USN_REASON_FILE_DELETE,
                    field_mask: K_USN_FIELD_MASK_ALL,
                    ..Default::default()
                },
                file_name: Vec::new(),
            },
            UsnDeltaV2 {
                fixed: UsnDeltaFixedV2 {
                    file_reference_number: 23,
                    parent_file_reference_number: 10,
                    usn: 101,
                    reason: K_USN_REASON_FILE_CREATE,
                    field_mask: K_USN_FIELD_MASK_ALL,
                    size_bytes: 2048,
                    file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                    file_name_length_chars: "brand_new.rs".len() as u16,
                    ..Default::default()
                },
                file_name: "brand_new.rs".encode_utf16().collect(),
            },
        ];
        assert!(writer.apply_usn_batch_v2(vid, &usn_changes));
        writer.close();
    }

    assert!(
        !is_compact_cache_fresh_for_db(&cache_path, &db_path),
        "modified DB must invalidate stale .ffidx before open"
    );

    let relaunched = IndexPipeline::new();
    assert!(
        !relaunched.load_compact_cache_if_fresh(&cache_path, &db_path),
        "stale .ffidx must be rejected on relaunch"
    );
    assert!(relaunched.open(&db_path.to_string_lossy(), None));
    let vid = relaunched.resolve_volume(&vol_key);
    relaunched.set_volume_rules(
        vid,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(!relaunched.verify_compact_cache_matches_open_store());
    assert!(relaunched.rebuild_compact_index(Some(&cache_path)));

    // Stale deleted file MUST NOT appear; newly added file MUST appear!
    let resp_stale = relaunched.search_indexed(
        &IndexedSearchRequest {
            request_id: 10,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "stale_only_file".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert!(resp_stale.candidates.is_empty());

    let resp_new = relaunched.search_indexed(
        &IndexedSearchRequest {
            request_id: 11,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "brand_new".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_new.candidates.len(), 1);

    // Phase 4: Live incremental USN rename on a low-RSS cold-started pipeline MUST be
    // searchable IMMEDIATELY (even before `rebuild_compact_index` runs) AND trigger refresh!
    let live_rename = vec![UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            file_reference_number: 23,
            parent_file_reference_number: 10,
            usn: 102,
            reason: K_USN_REASON_RENAME_NEW_NAME,
            field_mask: K_USN_FIELD_MASK_ALL,
            size_bytes: 2048,
            file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
            file_name_length_chars: "renamed_live.rs".len() as u16,
            ..Default::default()
        },
        file_name: "renamed_live.rs".encode_utf16().collect(),
    }];
    assert!(relaunched.apply_usn_batch_v2(vid, &live_rename));
    assert!(relaunched.compact_refresh_due(1));

    // Immediate search BEFORE compact rebuild must see `renamed_live.rs` and NOT `brand_new.rs`!
    let resp_live = relaunched.search_indexed(
        &IndexedSearchRequest {
            request_id: 12,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "renamed_live".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_live.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_live.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&resp_live.candidates[0].name),
        "renamed_live.rs"
    );

    // Refresh compact index and verify it now serves `renamed_live.rs` from CompactSearchIndex.
    assert!(relaunched.rebuild_compact_index(Some(&cache_path)));
    assert!(!relaunched.compact_refresh_due(1));
    let resp_after_refresh = relaunched.search_indexed(
        &IndexedSearchRequest {
            request_id: 13,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "fuzzy:rnlive".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp_after_refresh.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_after_refresh.candidates.len(), 1);
    assert_eq!(
        String::from_utf16_lossy(&resp_after_refresh.candidates[0].name),
        "renamed_live.rs"
    );
    relaunched.close();
}

/// Regression test for Issue #1 (steady live `FastFilesEngine.exe` RAM growth):
/// 1. Cold volumes (`needs_reload == true`) stay at 0 bytes in `Projection` across MFT scans
///    (including `set_bulk_scan_active(true -> false)`) and live USN streams.
/// 2. Self-induced USN events for engine artifacts (`fastfiles.ffidx*`, `fastfiles.db*`,
///    `diagnostics.log*`) do not trigger `compact_refresh_due` feedback loops.
/// 3. Repeated `rebuild_compact_index` calls keep compact buffers tightly shrunk with bounded
///    steady-state capacity.
#[test]
fn cold_volume_mft_usn_and_repeated_compact_rebuilds_stay_memory_bounded() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("fastfiles.db");
    let cache_path = tmp.path().join("fastfiles.ffidx");
    let vol_key = VolumeKey::new([0x77u8; 16], 0xDEAD_BEEF);

    // Seed a persisted database with one volume and close it.
    {
        let seed = IndexPipeline::new();
        assert!(seed.open(&db_path.to_string_lossy(), None));
        let vol_id = seed.resolve_volume(&vol_key);
        assert!(seed.set_volume_available(vol_id, true, 1));
        assert!(seed.apply_mft_batch_v2(
            vol_id,
            &[
                make_mft(5, 5, "C:", 0, true),
                make_mft(10, 5, "Work", 0, true),
                make_mft(11, 10, "seed_file.txt", 128, false),
            ],
        ));
        seed.close();
    }

    // Reopen cold (matching production `FastFilesEngine` startup on persisted DBs).
    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    let vol_id = pipe.resolve_volume(&vol_key);
    pipe.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(pipe.is_volume_evicted(vol_id));
    assert_eq!(pipe.get_projection_memory_diagnostics().estimated_bytes, 0);

    // Simulate an active MFT scan streaming 5,000 records across batches while volume is cold.
    pipe.set_bulk_scan_active(true);
    for batch_idx in 0..10u64 {
        let mut records = Vec::with_capacity(500);
        for i in 0..500u64 {
            let frn = 1000 + batch_idx * 500 + i;
            records.push(make_mft(
                frn,
                10,
                &format!("scanned_item_{frn:05}.bin"),
                4096,
                false,
            ));
        }
        assert!(pipe.apply_mft_batch_v2(vol_id, &records));
    }
    pipe.set_bulk_scan_active(false);

    // Projection MUST remain completely cold (0 entries, 0 bytes) — never duplicating CompactSearchIndex.
    assert!(pipe.is_volume_evicted(vol_id));
    assert_eq!(
        pipe.get_projection_memory_diagnostics().estimated_bytes,
        0,
        "MFT batches on cold volume must not populate Projection"
    );
    assert_eq!(pipe.get_projection_memory_breakdown().entry_count, 0);

    // Register synthetic managed engine directories inside C:\ so J4 ownership checks
    // recognize genuine managed engine writes while user files elsewhere still invalidate.
    let managed_data_dir = PathBuf::from(r"C:\AppData\FastFiles");
    let managed_log_dir = PathBuf::from(r"C:\AppData\FastFiles\logs");
    pipe.set_managed_artifact_dirs(
        std::slice::from_ref(&managed_data_dir),
        std::slice::from_ref(&managed_log_dir),
    );
    assert!(pipe.apply_mft_batch_v2(
        vol_id,
        &[
            make_mft(20, 5, "AppData", 0, true),
            make_mft(21, 20, "FastFiles", 0, true),
            make_mft(22, 21, "logs", 0, true),
        ],
    ));
    // Rebuild compact index so the managed directory hierarchy is included cleanly.
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));
    let snap1 = pipe.compact_index_snapshot().expect("compact snapshot 1");
    assert_eq!(snap1.record_count(), 5006);
    assert_eq!(
        snap1.records.capacity(),
        snap1.records.len(),
        "CompactSearchIndex.records must shrink_to_fit after build"
    );

    // Self-induced USN events for engine DB/cache/log artifacts INSIDE proven managed locations
    // must NOT mark compact refresh due and must NOT populate Projection.
    let self_usn = vec![
        UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: 90_001,
                parent_file_reference_number: 21,
                usn: 500,
                reason: K_USN_REASON_FILE_CREATE,
                field_mask: K_USN_FIELD_MASK_ALL,
                size_bytes: 1024,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                file_name_length_chars: "fastfiles.ffidx.tmp.1234".len() as u16,
                ..Default::default()
            },
            file_name: "fastfiles.ffidx.tmp.1234".encode_utf16().collect(),
        },
        UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: 90_002,
                parent_file_reference_number: 21,
                usn: 501,
                reason: K_USN_REASON_RENAME_NEW_NAME,
                field_mask: K_USN_FIELD_MASK_ALL,
                size_bytes: 2048,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                file_name_length_chars: "fastfiles.ffidx".len() as u16,
                ..Default::default()
            },
            file_name: "fastfiles.ffidx".encode_utf16().collect(),
        },
        UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: 90_003,
                parent_file_reference_number: 22,
                usn: 502,
                reason: K_USN_REASON_FILE_CREATE,
                field_mask: K_USN_FIELD_MASK_ALL,
                size_bytes: 512,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                file_name_length_chars: "diagnostics.log".len() as u16,
                ..Default::default()
            },
            file_name: "diagnostics.log".encode_utf16().collect(),
        },
    ];
    assert!(pipe.apply_usn_batch_v2(vol_id, &self_usn));
    assert!(
        !pipe.compact_refresh_due(1),
        "internal engine artifact USN churn in managed locations must not trigger self-rebuild feedback loop"
    );
    assert_eq!(pipe.get_projection_memory_diagnostics().estimated_bytes, 0);

    // Normal user USN mutations DO mark compact refresh due while still keeping Projection at 0 bytes.
    for round in 0..5u64 {
        let user_usn = vec![UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: 80_000 + round,
                parent_file_reference_number: 10,
                usn: 600 + round,
                reason: K_USN_REASON_FILE_CREATE,
                field_mask: K_USN_FIELD_MASK_ALL,
                size_bytes: 256,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                file_name_length_chars: format!("user_doc_{round}.txt").len() as u16,
                ..Default::default()
            },
            file_name: format!("user_doc_{round}.txt").encode_utf16().collect(),
        }];
        assert!(pipe.apply_usn_batch_v2(vol_id, &user_usn));
        assert!(pipe.compact_refresh_due(1));
        assert_eq!(
            pipe.get_projection_memory_diagnostics().estimated_bytes,
            0,
            "USN batches on cold volume must not populate Projection"
        );
        assert!(pipe.rebuild_compact_index(None));
        assert!(!pipe.compact_refresh_due(1));
    }

    let snap_final = pipe.compact_index_snapshot().expect("final compact snap");
    assert_eq!(snap_final.records.capacity(), snap_final.records.len());
    assert_eq!(
        snap_final.names_utf8.capacity(),
        snap_final.names_utf8.len()
    );
    assert_eq!(
        snap_final.names_folded.capacity(),
        snap_final.names_folded.len()
    );
    assert_eq!(pipe.get_projection_memory_diagnostics().estimated_bytes, 0);
    pipe.close();
}

/// Regression test for Change 6 (I1):
/// 1. Concurrent rename committing between compact snapshot capture and publication is immediately
///    visible to search and cannot have its pending mutation cleared by the older build.
/// 2. Out-of-order older builders finishing late cannot replace a newer generation in memory OR
///    on disk (both before publication and before disk replacement).
#[test]
fn i1_barrier_commit_at_publication_and_out_of_order_builders() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("i1.db");
    let cache_path = tmp.path().join("i1.ffidx");
    let vol_key = VolumeKey::new([0xA1; 16], 101);

    let pipe = Arc::new(IndexPipeline::new());
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    let vol_id = pipe.resolve_volume(&vol_key);
    assert!(pipe.set_volume_available(vol_id, true, 1));
    pipe.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(pipe.apply_mft_batch_v2(
        vol_id,
        &[
            make_mft(5, 5, "C:", 0, true),
            make_mft(10, 5, "Docs", 0, true),
            make_mft(20, 10, "before_rename_alpha.txt", 128, false),
        ],
    ));
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));

    // --- Part A: Commit between capture and publication ---
    let entered_hook = Arc::new(Barrier::new(2));
    let release_hook = Arc::new(Barrier::new(2));
    let hook_armed = Arc::new(AtomicBool::new(true));
    {
        let entered = Arc::clone(&entered_hook);
        let release = Arc::clone(&release_hook);
        let armed = Arc::clone(&hook_armed);
        pipe.set_compact_test_hooks(CompactTestHooks {
            on_before_publish: Some(Arc::new(move |_gen| {
                if armed.swap(false, Ordering::AcqRel) {
                    entered.wait();
                    release.wait();
                }
            })),
            ..Default::default()
        });
    }

    // Trigger an unrelated mutation so we have a fresh build_gen to build, then start Builder A.
    assert!(pipe.apply_mft_batch_v2(vol_id, &[make_mft(21, 10, "seed_trigger.txt", 64, false)],));
    let pipe_a = Arc::clone(&pipe);
    let cache_a = cache_path.clone();
    let builder_a = thread::spawn(move || pipe_a.rebuild_compact_index_detailed(Some(&cache_a)));

    // Wait until Builder A captured the pre-rename snapshot and paused before publishing.
    entered_hook.wait();

    // Commit rename while Builder A is paused between capture and publish.
    assert!(pipe.apply_usn_batch_v2(
        vol_id,
        &[UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: 20,
                parent_file_reference_number: 10,
                usn: 50,
                reason: K_USN_REASON_RENAME_NEW_NAME,
                field_mask: K_USN_FIELD_MASK_ALL,
                size_bytes: 128,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                file_name_length_chars: "after_rename_beta.txt".len() as u16,
                ..Default::default()
            },
            file_name: "after_rename_beta.txt".encode_utf16().collect(),
        }],
    ));

    // Search beginning immediately after commit sees new name and NOT old name.
    let search = |q: &str| {
        pipe.search_indexed(
            &IndexedSearchRequest {
                request_id: 1,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 50,
                query: q.encode_utf16().collect(),
                scope_path: Vec::new(),
            },
            None,
            None,
        )
    };
    assert_eq!(search("after_rename_beta").candidates.len(), 1);
    assert!(search("before_rename_alpha").candidates.is_empty());

    // Release Builder A -> older build must NOT publish or clear the outstanding rename!
    release_hook.wait();
    let outcome_a = builder_a.join().expect("join builder A");
    assert!(outcome_a.built);
    assert!(!outcome_a.published);
    assert!(outcome_a.superseded);
    assert!(
        pipe.compact_refresh_due(1),
        "older build must never clear pending mutations committed after capture"
    );
    assert_eq!(search("after_rename_beta").candidates.len(), 1);
    assert!(search("before_rename_alpha").candidates.is_empty());

    // --- Part B: Newer builder publishes & saves BEFORE older builder finishes ---
    let entered_b = Arc::new(Barrier::new(2));
    let release_b = Arc::new(Barrier::new(2));
    let armed_b = Arc::new(AtomicBool::new(true));
    {
        let entered = Arc::clone(&entered_b);
        let release = Arc::clone(&release_b);
        let armed = Arc::clone(&armed_b);
        pipe.set_compact_test_hooks(CompactTestHooks {
            on_before_publish: Some(Arc::new(move |_gen| {
                if armed.swap(false, Ordering::AcqRel) {
                    entered.wait();
                    release.wait();
                }
            })),
            ..Default::default()
        });
    }

    let pipe_old = Arc::clone(&pipe);
    let cache_old = cache_path.clone();
    let older_builder =
        thread::spawn(move || pipe_old.rebuild_compact_index_detailed(Some(&cache_old)));
    entered_b.wait();

    // Commit a newer file and let a newer builder publish + save to disk first.
    assert!(pipe.apply_mft_batch_v2(
        vol_id,
        &[make_mft(22, 10, "newer_generation_only.rs", 256, false)],
    ));
    let newer_outcome = pipe.rebuild_compact_index_detailed(Some(&cache_path));
    assert!(newer_outcome.published);
    assert!(newer_outcome.save.saved);
    let newer_gen = newer_outcome.covered_generation;

    // Now release the older builder -> cannot replace newer generation in memory or on disk.
    release_b.wait();
    let older_outcome = older_builder.join().expect("join older");
    assert!(!older_outcome.published);
    assert!(older_outcome.superseded);
    assert!(!older_outcome.save.saved);
    assert_eq!(pipe.compact_published_generation(), Some(newer_gen));
    assert_eq!(search("newer_generation_only").candidates.len(), 1);
    let on_disk = load_compact_cache(&cache_path).expect("reload disk cache");
    assert!(
        on_disk
            .records
            .iter()
            .any(|r| on_disk.name_utf8_at(r) == "newer_generation_only.rs"),
        "older builder must not overwrite newer generation on disk"
    );

    // --- Part C: Older builder publishes, then pauses BEFORE disk save while newer saves ---
    let entered_c = Arc::new(Barrier::new(2));
    let release_c = Arc::new(Barrier::new(2));
    let armed_c = Arc::new(AtomicBool::new(true));
    {
        let entered = Arc::clone(&entered_c);
        let release = Arc::clone(&release_c);
        let armed = Arc::clone(&armed_c);
        pipe.set_compact_test_hooks(CompactTestHooks {
            on_before_disk_save: Some(Arc::new(move |_gen| {
                if armed.swap(false, Ordering::AcqRel) {
                    entered.wait();
                    release.wait();
                }
            })),
            ..Default::default()
        });
    }

    assert!(pipe.apply_mft_batch_v2(vol_id, &[make_mft(23, 10, "gen_c_first.rs", 128, false)],));
    let pipe_disk_old = Arc::clone(&pipe);
    let cache_disk_old = cache_path.clone();
    let older_saver =
        thread::spawn(move || pipe_disk_old.rebuild_compact_index_detailed(Some(&cache_disk_old)));
    entered_c.wait();

    // Commit gen C2, publish, and save to disk BEFORE older_saver reaches disk save.
    assert!(pipe.apply_mft_batch_v2(
        vol_id,
        &[make_mft(24, 10, "gen_c_newest_on_disk.rs", 128, false)],
    ));
    let newest_disk_outcome = pipe.rebuild_compact_index_detailed(Some(&cache_path));
    assert!(newest_disk_outcome.published);
    assert!(newest_disk_outcome.save.saved);

    release_c.wait();
    let older_save_outcome = older_saver.join().expect("join older saver");
    assert!(older_save_outcome.published);
    assert!(older_save_outcome.save.skipped_superseded);
    assert!(!older_save_outcome.save.saved);

    let on_disk_final = load_compact_cache(&cache_path).expect("reload disk cache");
    assert!(
        on_disk_final
            .records
            .iter()
            .any(|r| on_disk_final.name_utf8_at(r) == "gen_c_newest_on_disk.rs"),
        "older disk save finishing late must never replace newer cache on disk"
    );

    pipe.set_compact_test_hooks(CompactTestHooks::default());
    pipe.close();
}

/// Regression test for Change 6 (I2):
/// Building a two-volume index while volume B is disabled and then re-enabling B without any
/// file mutation MUST immediately expose matching entries on both volumes in all-locations search.
#[test]
fn i2_reenabling_volume_without_file_mutation_exposes_both_volumes() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("i2.db");
    let cache_path = tmp.path().join("i2.ffidx");

    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));

    let vol_a = pipe.resolve_volume(&VolumeKey::new([0xB1; 16], 201));
    let vol_b = pipe.resolve_volume(&VolumeKey::new([0xB2; 16], 202));
    assert!(pipe.set_volume_available(vol_a, true, 1));
    assert!(pipe.set_volume_available(vol_b, true, 1));

    pipe.set_volume_rules(
        vol_a,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    pipe.set_volume_rules(
        vol_b,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(pipe.apply_mft_batch_v2(
        vol_a,
        &[
            make_mft(5, 5, "C:", 0, true),
            make_mft(10, 5, "Work", 0, true),
            make_mft(11, 10, "quarterly_budget_2026.xlsx", 4096, false),
        ],
    ));
    assert!(pipe.apply_mft_batch_v2(
        vol_b,
        &[
            make_mft(5, 5, "D:", 0, true),
            make_mft(10, 5, "Backup", 0, true),
            make_mft(12, 10, "quarterly_budget_2026.xlsx", 4096, false),
            make_mft(13, 10, "volume_b_exclusive.txt", 512, false),
        ],
    ));

    // Disable volume B, then build compact index (omits volume B).
    pipe.set_volume_rules(
        vol_b,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: false,
            rules: Vec::new(),
        },
    );
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert_eq!(pipe.compact_record_count(), 3);

    // Re-enable volume B WITHOUT any file mutation.
    pipe.set_volume_rules(
        vol_b,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(
        pipe.compact_refresh_due(1),
        "re-enabling a previously omitted volume must mark compact refresh due"
    );

    let search_all = |q: &str| {
        pipe.search_indexed(
            &IndexedSearchRequest {
                request_id: 1,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 50,
                query: q.encode_utf16().collect(),
                scope_path: Vec::new(),
            },
            None,
            None,
        )
    };

    // Immediately before any rebuild, all-locations search MUST return both A and B matches.
    let resp_shared_before = search_all("quarterly_budget_2026");
    assert_eq!(resp_shared_before.status, IndexedSearchStatus::Completed);
    assert_eq!(
        resp_shared_before.candidates.len(),
        2,
        "all-locations search must include both A and B immediately after re-enabling B"
    );
    let resp_b_before = search_all("volume_b_exclusive");
    assert_eq!(resp_b_before.candidates.len(), 1);

    // Rebuild now covers both volumes; fast compact search must return both volumes too.
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));
    assert_eq!(pipe.compact_record_count(), 7);

    let resp_shared_after = search_all("quarterly_budget_2026");
    assert_eq!(resp_shared_after.status, IndexedSearchStatus::Completed);
    assert_eq!(resp_shared_after.candidates.len(), 2);
    assert_eq!(search_all("volume_b_exclusive").candidates.len(), 1);

    pipe.close();
}

/// Regression test for Change 6 (I3):
/// Covers late same-count edit, failed final shutdown rebuild, unproven v3 cache rejection,
/// dirty WAL fallback, clean warm startup, first search before full initialization, and
/// preserving 0-byte cold Projection across startup rule registration.
#[test]
fn i3_restart_late_same_count_edit_failed_shutdown_rebuild_dirty_wal_and_warm_startup() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("i3.db");
    let cache_path = tmp.path().join("i3.ffidx");
    let vol_key = VolumeKey::new([0xC3; 16], 303);

    let make_req = |q: &str| IndexedSearchRequest {
        request_id: 1,
        scope: 3,
        sort_field: 0,
        descending: false,
        max_results: 50,
        query: q.encode_utf16().collect(),
        scope_path: Vec::new(),
    };

    // Phase 1: Seed DB and cleanly settle shutdown v4 cache.
    {
        let p = IndexPipeline::new();
        assert!(p.open(&db_path.to_string_lossy(), None));
        let vid = p.resolve_volume(&vol_key);
        assert!(p.set_volume_available(vid, true, 1));
        p.set_volume_rules(
            vid,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        assert!(p.apply_mft_batch_v2(
            vid,
            &[
                make_mft(5, 5, "C:", 0, true),
                make_mft(10, 5, "Notes", 0, true),
                make_mft(20, 10, "same_count_alpha.txt", 1024, false),
            ],
        ));
        let settled = match p.prepare_settled_compact_snapshot_for_shutdown() {
            ShutdownCompactSnapshot::Settled(snap) => snap,
            _ => panic!("expected settled compact snapshot"),
        };
        p.close();
        assert!(IndexPipeline::persist_compact_cache_settled(
            &cache_path,
            &db_path,
            &settled
        ));
    }

    // Phase 2: Clean warm startup -> pre-open first search succeeds immediately AND registering
    // default volume rules after open does NOT invalidate the warm cache or duplicate Projection.
    {
        let warm = IndexPipeline::new();
        assert!(
            warm.load_compact_cache_if_fresh(&cache_path, &db_path),
            "clean v4 cache must load before DB open"
        );
        let pre_open_resp = warm.search_indexed(&make_req("same_count_alpha"), None, None);
        assert_eq!(pre_open_resp.status, IndexedSearchStatus::Completed);
        assert_eq!(pre_open_resp.candidates.len(), 1);

        assert!(warm.open(&db_path.to_string_lossy(), None));
        assert!(warm.verify_compact_cache_matches_open_store());
        let vid = warm.resolve_volume(&vol_key);
        warm.set_volume_rules(
            vid,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        assert!(
            !warm.compact_refresh_due(1),
            "registering already-covered default rules on warm startup must not force rebuild"
        );
        assert_eq!(
            warm.get_projection_memory_diagnostics().estimated_bytes,
            0,
            "warm startup must keep Projection cold without duplicate RAM"
        );
        warm.close();
    }

    // Phase 3: Late same-count in-place rename + failed final shutdown rebuild.
    {
        let p = IndexPipeline::new();
        assert!(p.open(&db_path.to_string_lossy(), None));
        let vid = p.resolve_volume(&vol_key);
        p.set_volume_rules(
            vid,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        assert!(p.rebuild_compact_index(Some(&cache_path)));

        // Commit a same-count in-place rename (FRN 20: alpha -> omega, exact same COUNT(*)).
        assert!(p.apply_usn_batch_v2(
            vid,
            &[UsnDeltaV2 {
                fixed: UsnDeltaFixedV2 {
                    file_reference_number: 20,
                    parent_file_reference_number: 10,
                    usn: 77,
                    reason: K_USN_REASON_RENAME_NEW_NAME,
                    field_mask: K_USN_FIELD_MASK_ALL,
                    size_bytes: 1024,
                    file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                    file_name_length_chars: "same_count_omega.txt".len() as u16,
                    ..Default::default()
                },
                file_name: "same_count_omega.txt".encode_utf16().collect(),
            }],
        ));

        // Inject final shutdown rebuild failure.
        p.set_compact_test_hooks(CompactTestHooks {
            fail_next_build: Some(Arc::new(|| true)),
            ..Default::default()
        });
        assert!(matches!(
            p.prepare_settled_compact_snapshot_for_shutdown(),
            ShutdownCompactSnapshot::Uncertain
        ));
        p.close();
        // Even if the obsolete `.ffidx` file is NOT deleted (simulating hard crash before unlink),
        // it was NOT restamped, so restart MUST reject it before open!
    }

    // Phase 4: Restart BEFORE full initialization must NEVER serve `same_count_alpha.txt`!
    {
        let restarted = IndexPipeline::new();
        assert!(
            !restarted.load_compact_cache_if_fresh(&cache_path, &db_path),
            "obsolete cache after late same-count edit and failed rebuild must be rejected"
        );
        // First search before open completes returns Unavailable, never stale alpha.
        let before_init = restarted.search_indexed(&make_req("same_count_alpha"), None, None);
        assert_eq!(before_init.status, IndexedSearchStatus::Unavailable);
        assert!(before_init.candidates.is_empty());

        assert!(restarted.open(&db_path.to_string_lossy(), None));
        let vid = restarted.resolve_volume(&vol_key);
        restarted.set_volume_rules(
            vid,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        assert!(!restarted.verify_compact_cache_matches_open_store());
        assert!(restarted.rebuild_compact_index(Some(&cache_path)));

        assert!(
            restarted
                .search_indexed(&make_req("same_count_alpha"), None, None)
                .candidates
                .is_empty()
        );
        let omega = restarted.search_indexed(&make_req("same_count_omega"), None, None);
        assert_eq!(omega.candidates.len(), 1);

        let settled = match restarted.prepare_settled_compact_snapshot_for_shutdown() {
            ShutdownCompactSnapshot::Settled(snap) => snap,
            _ => panic!("expected settled snapshot"),
        };
        restarted.close();
        assert!(IndexPipeline::persist_compact_cache_settled(
            &cache_path,
            &db_path,
            &settled
        ));
    }

    // Phase 5: Dirty WAL fallback -> non-empty `-wal` rejects pre-open cache.
    {
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = std::path::PathBuf::from(wal_os);
        std::fs::write(&wal_path, b"dirty-wal-bytes").expect("write dirty wal");
        let dirty = IndexPipeline::new();
        assert!(
            !dirty.load_compact_cache_if_fresh(&cache_path, &db_path),
            "non-empty WAL must prevent pre-open cache load"
        );
        let _ = std::fs::remove_file(&wal_path);
    }

    // Phase 6: Unproven legacy v3 (`FFIDX003`) cache is rejected on startup even if size/mtime match.
    {
        let mut raw = std::fs::read(&cache_path).expect("read v4 cache");
        raw[0..8].copy_from_slice(b"FFIDX003");
        raw[8..12].copy_from_slice(&3u32.to_le_bytes());
        std::fs::write(&cache_path, &raw).expect("write v3 cache");

        let legacy = IndexPipeline::new();
        assert!(
            !legacy.load_compact_cache_if_fresh(&cache_path, &db_path),
            "unproven legacy v3 cache must be rejected on startup"
        );
    }
}

/// Regression test for Change 6 (I4):
/// When an in-memory build succeeds but disk replacement fails, search remains correct,
/// dirty disk state is retained with bounded fake-clock retry backoff (no 250ms spin, no
/// rebuild-to-retry), and once disk replacement becomes possible a delayed retry persists
/// the cache without any further user mutation and survives restart.
#[test]
fn i4_disk_save_failure_retains_dirty_state_bounded_fake_clock_retry_and_restart() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("i4.db");
    let cache_path = tmp.path().join("i4.ffidx");
    let vol_key = VolumeKey::new([0xD4; 16], 404);

    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    let vid = pipe.resolve_volume(&vol_key);
    assert!(pipe.set_volume_available(vid, true, 1));
    pipe.set_volume_rules(
        vid,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(pipe.apply_mft_batch_v2(
        vid,
        &[
            make_mft(5, 5, "C:", 0, true),
            make_mft(10, 5, "Data", 0, true),
            make_mft(20, 10, "persisted_after_retry.rs", 2048, false),
        ],
    ));

    let fail_save = Arc::new(AtomicBool::new(true));
    let save_attempts = Arc::new(AtomicUsize::new(0));
    {
        let fail_flag = Arc::clone(&fail_save);
        let attempts = Arc::clone(&save_attempts);
        pipe.set_compact_test_hooks(CompactTestHooks {
            fail_disk_save: Some(Arc::new(move |_p| {
                attempts.fetch_add(1, Ordering::AcqRel);
                fail_flag.load(Ordering::Acquire)
            })),
            ..Default::default()
        });
    }

    let cfg = CompactRefreshConfig::default();
    let mut sched = CompactRefreshScheduler::new(Duration::ZERO, cfg);

    // Observe mutation at t=0, wait through quiesce (3s) + cooldown (2s).
    assert_eq!(
        sched.decide(
            Duration::from_secs(0),
            false,
            pipe.compact_pending_mutations(),
            pipe.compact_record_count(),
            cache_path.exists()
        ),
        CompactRefreshAction::None
    );
    let t_build = Duration::from_secs(4);
    assert_eq!(
        sched.decide(
            t_build,
            false,
            pipe.compact_pending_mutations(),
            pipe.compact_record_count(),
            cache_path.exists()
        ),
        CompactRefreshAction::Rebuild { persist_disk: true }
    );

    // A build that changes made useless is not repeated at once, or it would never end.
    let mut busy = sched.clone();
    let superseded = CompactRebuildOutcome {
        built: true,
        superseded: true,
        ..Default::default()
    };
    for (at, wait) in [(4, 5), (9, 10), (19, 20)] {
        busy.record_rebuild_outcome(Duration::from_secs(at), true, superseded);
        for t in at..at + wait {
            assert_eq!(
                busy.decide(Duration::from_secs(t), false, 1, 1, true),
                CompactRefreshAction::None
            );
        }
        assert!(matches!(
            busy.decide(Duration::from_secs(at + wait), false, 1, 1, true),
            CompactRefreshAction::Rebuild { .. }
        ));
    }

    // Build succeeds in memory, disk replacement fails.
    let outcome = pipe.rebuild_compact_index_detailed(Some(&cache_path));
    assert!(outcome.built);
    assert!(outcome.published);
    assert!(outcome.save.attempted);
    assert!(!outcome.save.saved);
    assert_eq!(pipe.compact_pending_mutations(), 0);
    assert!(!cache_path.exists());

    // Search is immediately correct from in-memory compact index despite disk write failure.
    let resp = pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "persisted_after_retry".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(resp.status, IndexedSearchStatus::Completed);
    assert_eq!(resp.candidates.len(), 1);

    sched.record_rebuild_outcome(t_build, true, outcome);
    assert!(sched.is_disk_cache_dirty());
    assert_eq!(
        sched.next_save_retry_at(),
        Some(t_build + Duration::from_secs(5))
    );

    // Polling every 250ms before the 5s retry deadline must NOT spin or rebuild.
    for step in 1..20 {
        let t = t_build + Duration::from_millis(step * 250);
        assert_eq!(
            sched.decide(
                t,
                false,
                0,
                pipe.compact_record_count(),
                cache_path.exists()
            ),
            CompactRefreshAction::None
        );
    }

    // At t = t_build + 5s (no further user mutations), scheduler triggers SaveOnly (no rebuild).
    let t_retry1 = t_build + Duration::from_secs(5);
    assert_eq!(
        sched.decide(
            t_retry1,
            false,
            0,
            pipe.compact_record_count(),
            cache_path.exists()
        ),
        CompactRefreshAction::SaveOnly
    );
    let save1 = pipe.save_compact_cache_now_detailed(&cache_path);
    assert!(save1.attempted && !save1.saved);
    sched.record_save_outcome(t_retry1, save1);
    assert!(sched.is_disk_cache_dirty());
    // Exponential backoff doubled from 5s -> 10s.
    assert_eq!(
        sched.next_save_retry_at(),
        Some(t_retry1 + Duration::from_secs(10))
    );

    // Disk replacement becomes possible (still zero further user mutations).
    fail_save.store(false, Ordering::Release);
    assert_eq!(
        sched.decide(
            t_retry1 + Duration::from_secs(9),
            false,
            0,
            pipe.compact_record_count(),
            cache_path.exists()
        ),
        CompactRefreshAction::None
    );

    let t_retry2 = t_retry1 + Duration::from_secs(10);
    assert_eq!(
        sched.decide(
            t_retry2,
            false,
            0,
            pipe.compact_record_count(),
            cache_path.exists()
        ),
        CompactRefreshAction::SaveOnly
    );
    let save2 = pipe.save_compact_cache_now_detailed(&cache_path);
    assert!(save2.attempted && save2.saved);
    sched.record_save_outcome(t_retry2, save2);
    assert!(!sched.is_disk_cache_dirty());
    assert_eq!(sched.next_save_retry_at(), None);
    assert!(cache_path.exists());
    assert_eq!(save_attempts.load(Ordering::Acquire), 3);

    // Cleanly settle shutdown and verify restart warm-loads the persisted cache.
    pipe.set_compact_test_hooks(CompactTestHooks::default());
    let settled = match pipe.prepare_settled_compact_snapshot_for_shutdown() {
        ShutdownCompactSnapshot::Settled(snap) => snap,
        _ => panic!("expected settled snapshot"),
    };
    pipe.close();
    assert!(IndexPipeline::persist_compact_cache_settled(
        &cache_path,
        &db_path,
        &settled
    ));

    let restarted = IndexPipeline::new();
    assert!(restarted.load_compact_cache_if_fresh(&cache_path, &db_path));
    let restart_resp = restarted.search_indexed(
        &IndexedSearchRequest {
            request_id: 2,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "persisted_after_retry".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(restart_resp.status, IndexedSearchStatus::Completed);
    assert_eq!(restart_resp.candidates.len(), 1);
}

/// Regression test for Change 7 (S1–S3):
/// Verifies identical ordered `(volume_id, id)` results and `truncated` flags across:
/// 1. Cold compact search (`fastfiles.ffidx`),
/// 2. Live SQLite/Projection read plane (after a USN mutation marks compact index dirty), and
/// 3. Refreshed compact search (after `rebuild_compact_index`)
///
/// Covers all 7 sort fields, both directions, Path-vs-Name conflicts, unknown allocations,
/// word boundaries, and extended-mode regexes.
#[test]
fn s1_s2_s3_cold_compact_dirty_live_and_refreshed_compact_order_parity() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("parity.db");
    let cache_path = tmp.path().join("parity.ffidx");

    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));

    let vol_a = pipe.resolve_volume(&VolumeKey::new([0xE1; 16], 501));
    let vol_b = pipe.resolve_volume(&VolumeKey::new([0xE2; 16], 502));
    assert!(pipe.set_volume_available(vol_a, true, 1));
    assert!(pipe.set_volume_available(vol_b, true, 1));
    pipe.set_volume_rules(
        vol_a,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    pipe.set_volume_rules(
        vol_b,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    let make_rec =
        |frn: u64, parent: u64, name: &str, size: u64, alloc: u64, mtime: u64, is_dir: bool| {
            let u16_name: Vec<u16> = name.encode_utf16().collect();
            MftRecordV2 {
                fixed: MftRecordFixedV2 {
                    file_reference_number: frn,
                    parent_file_reference_number: parent,
                    creation_time: mtime,
                    last_modified_time: mtime,
                    last_access_time: mtime,
                    size_bytes: size,
                    allocated_size_bytes: alloc,
                    file_attributes: if is_dir {
                        K_FILE_ATTRIBUTE_DIRECTORY
                    } else {
                        K_FILE_ATTRIBUTE_ARCHIVE
                    },
                    file_name_length_chars: u16_name.len() as u16,
                },
                file_name: u16_name,
            }
        };

    assert!(pipe.apply_mft_batch_v2(
        vol_a,
        &[
            make_rec(5, 5, "C:", 0, 0, 10, true),
            make_rec(10, 5, "A", 0, 0, 10, true),
            make_rec(11, 5, "Z", 0, 0, 10, true),
            make_rec(12, 5, "node_modules", 0, 0, 10, true),
            make_rec(100, 10, "z_foo.txt", 500, 4096, 300, false),
            make_rec(101, 11, "a_foo.txt", 500, 8192, 300, false),
            make_rec(102, 10, "foo.txt", 100, 4096, 200, false),
            make_rec(103, 12, "foo.txt", 100, 4096, 200, false),
            make_rec(104, 10, "myFooBar.txt", 250, 4096, 250, false),
            make_rec(105, 10, "_foo.txt", 100, 4096, 200, false),
            make_rec(106, 10, "xfooy.txt", 250, 4096, 250, false),
            make_rec(108, 10, "bar_non_foo.txt", 300, 4096, 260, false),
            make_rec(109, 11, "alpha_non_foo.txt", 300, 8192, 260, false),
        ],
    ));
    assert!(pipe.apply_mft_batch_v2(
        vol_b,
        &[
            make_rec(5, 5, "D:", 0, 0, 10, true),
            make_rec(10, 5, "A", 0, 0, 10, true),
            make_rec(102, 10, "foo.txt", 100, 4096, 200, false),
        ],
    ));
    // Add an entry via USN V2 (which leaves `allocated_size_known = false`).
    assert!(pipe.apply_usn_batch_v2(
        vol_a,
        &[UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: 107,
                parent_file_reference_number: 10,
                usn: 10,
                reason: K_USN_REASON_FILE_CREATE,
                field_mask: K_USN_FIELD_MASK_ALL,
                size_bytes: 50,
                creation_time: 180,
                last_modified_time: 180,
                last_access_time: 180,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                file_name_length_chars: "foo_unknown_alloc.txt".len() as u16,
                ..Default::default()
            },
            file_name: "foo_unknown_alloc.txt".encode_utf16().collect(),
        }],
    ));

    let settled = match pipe.prepare_settled_compact_snapshot_for_shutdown() {
        ShutdownCompactSnapshot::Settled(s) => s,
        _ => panic!("expected settled snapshot"),
    };
    pipe.close();
    assert!(IndexPipeline::persist_compact_cache_settled(
        &cache_path,
        &db_path,
        &settled
    ));

    // 1. Cold compact search (before opening SQLite)
    let cold = IndexPipeline::new();
    assert!(cold.load_compact_cache_if_fresh(&cache_path, &db_path));

    // 2. Open SQLite and run live read plane (trigger dirty via unrelated file on vol_b)
    let live = IndexPipeline::new();
    assert!(live.open(&db_path.to_string_lossy(), None));
    let live_va = live.resolve_volume(&VolumeKey::new([0xE1; 16], 501));
    let live_vb = live.resolve_volume(&VolumeKey::new([0xE2; 16], 502));
    live.set_volume_rules(
        live_va,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    live.set_volume_rules(
        live_vb,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(live.apply_usn_batch_v2(
        live_vb,
        &[UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: 999,
                parent_file_reference_number: 10,
                usn: 20,
                reason: K_USN_REASON_FILE_CREATE,
                field_mask: K_USN_FIELD_MASK_ALL,
                size_bytes: 12,
                creation_time: 99,
                last_modified_time: 99,
                last_access_time: 99,
                file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                file_name_length_chars: "unrelated_trigger.bin".len() as u16,
                ..Default::default()
            },
            file_name: "unrelated_trigger.bin".encode_utf16().collect(),
        }],
    ));
    assert!(live.compact_refresh_due(1));

    let run_query = |p: &IndexPipeline, q: &str, sf: u8, desc: bool, limit: u32| {
        let resp = p.search_indexed(
            &IndexedSearchRequest {
                request_id: 1,
                scope: 3,
                sort_field: sf,
                descending: desc,
                max_results: limit,
                query: q.encode_utf16().collect(),
                scope_path: Vec::new(),
            },
            None,
            None,
        );
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        let ids: Vec<(i64, u64)> = resp
            .candidates
            .iter()
            .map(|c| (c.volume_id, c.id))
            .collect();
        (ids, resp.truncated)
    };

    let queries = [
        "foo",
        "regex:(?x)foo#comment",
        "is:file -regex:(?x)foo#comment",
    ];
    let mut live_results = Vec::new();
    for &q in &queries {
        for sf in 0u8..=6u8 {
            for desc in [false, true] {
                for limit in [1u32, 2, 50] {
                    let live_out = run_query(&live, q, sf, desc, limit);
                    if !q.contains("-regex:") {
                        // Positive queries exclude `unrelated_trigger.bin`, so cold compact MUST match live!
                        let cold_out = run_query(&cold, q, sf, desc, limit);
                        assert_eq!(
                            cold_out, live_out,
                            "cold compact vs dirty live mismatch q={q:?} sf={sf} desc={desc} limit={limit}"
                        );
                    }
                    live_results.push((q, sf, desc, limit, live_out));
                }
            }
        }
    }

    // 3. Rebuild compact index on `live` -> refreshed compact MUST match dirty live 100%!
    assert!(live.rebuild_compact_index(Some(&cache_path)));
    assert!(!live.compact_refresh_due(1));
    for (q, sf, desc, limit, expected) in live_results {
        let refreshed_out = run_query(&live, q, sf, desc, limit);
        assert_eq!(
            refreshed_out, expected,
            "refreshed compact vs dirty live mismatch q={q:?} sf={sf} desc={desc} limit={limit}"
        );
    }

    live.close();
}

/// Real-world benchmark against `%LOCALAPPDATA%\FastFiles\fastfiles.db` (run explicitly with
/// `cargo test --profile release-test -p ff-engine --test compact_search_integration -- --ignored --nocapture`).
#[test]
#[ignore]
fn bench_real_local_fastfiles_db() {
    let local = std::env::var("LOCALAPPDATA").expect("LOCALAPPDATA");
    let db_path = std::path::PathBuf::from(&local)
        .join("FastFiles")
        .join("fastfiles.db");
    let cache_path = std::path::PathBuf::from(&local)
        .join("FastFiles")
        .join("fastfiles.ffidx");
    assert!(db_path.exists(), "missing {}", db_path.display());

    // Build CompactSearchIndex directly from Store and time every phase.
    let mut store = ff_indexstore::store::Store::new();
    let t_open = Instant::now();
    let open_res = store.open(&db_path.to_string_lossy());
    assert!(open_res.opened, "failed to open {}", db_path.display());
    println!(
        "[BENCH] Store::open total={:.1} ms (quick_check={:.1} ms)",
        t_open.elapsed().as_secs_f64() * 1000.0,
        open_res.timings.integrity_check_ms
    );

    let metas = store.get_all_volumes_without_entry_counts();
    let mut vol_tuples = Vec::new();
    for m in metas {
        if let Some(ch) = ff_engine::volume_identity::resolve_drive_letter_for_volume_key(&m.key) {
            let prefix = format!("{}:", char::from(ch as u8));
            vol_tuples.push((m.row_id, m.key, prefix, m.available));
        }
    }
    let db_size = std::fs::metadata(&db_path).map_or(0, |m| m.len());

    let t_build = Instant::now();
    let idx = CompactSearchIndex::build_from_store(&store, &vol_tuples, db_size, 1);
    println!(
        "[BENCH] CompactSearchIndex::build_from_store ({} records, {} trigrams, {} exts) = {:.1} ms",
        idx.record_count(),
        idx.trigrams.keys.len(),
        idx.extensions.ext_names.len(),
        t_build.elapsed().as_secs_f64() * 1000.0
    );

    let t_save = Instant::now();
    save_compact_cache(&cache_path, &idx).expect("save cache");
    let cache_size_mb =
        std::fs::metadata(&cache_path).map_or(0, |m| m.len()) as f64 / (1024.0 * 1024.0);
    println!(
        "[BENCH] save_compact_cache ({:.1} MiB) = {:.1} ms",
        cache_size_mb,
        t_save.elapsed().as_secs_f64() * 1000.0
    );

    let t_load = Instant::now();
    let loaded = load_compact_cache(&cache_path).expect("load cache");
    println!(
        "[BENCH] load_compact_cache ({} records) = {:.1} ms",
        loaded.record_count(),
        t_load.elapsed().as_secs_f64() * 1000.0
    );

    let queries = [
        ("FastFiles", 3u8, ""),
        ("Cargo.toml", 3u8, ""),
        ("main.rs", 3u8, ""),
        ("rs", 3u8, ""),
        ("a", 3u8, ""),
        ("*.pdf", 3u8, ""),
        ("kind:code", 3u8, ""),
        ("FastFiles kind:code", 3u8, ""),
        ("zzzznonexistent999", 3u8, ""),
        ("Cargo", 1u8, r"D:\Documents\tryPython\FastFiles-rs"),
    ];

    for (i, (q, scope, sp)) in queries.iter().enumerate() {
        let req = IndexedSearchRequest {
            request_id: (i + 1) as u64,
            scope: *scope,
            sort_field: 0,
            descending: false,
            max_results: 500,
            query: q.encode_utf16().collect(),
            scope_path: sp.encode_utf16().collect(),
        };
        let t_q = Instant::now();
        let resp = ff_engine::compact_search::search_compact_index(&loaded, &req, q, sp, &|| false);
        let ms = t_q.elapsed().as_secs_f64() * 1000.0;
        let count = resp.as_ref().map_or(0, |r| r.candidates.len());
        let trunc = resp.as_ref().is_some_and(|r| r.truncated);
        println!(
            "[BENCH] query={q:?} scope={scope} -> {count}{} hits in {ms:.2} ms",
            if trunc { "+" } else { "" }
        );
    }
}

/// J4 regression test: owned artifact exclusion distinguishes proven managed engine
/// directories from unrelated user locations across edits, renames, moves, and removals,
/// while repeated managed save/rotation cycles never trigger a rebuild feedback loop.
#[test]
fn j4_owned_artifact_exclusion_distinguishes_managed_vs_user_locations_and_moves() {
    const K_USN_REASON_FILE_DELETE: u32 = 0x0000_0200;

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("fastfiles.db");
    let cache_path = tmp.path().join("fastfiles.ffidx");
    let vol_c_key = VolumeKey::new([0xA1; 16], 0x1111_2222);
    let vol_d_key = VolumeKey::new([0xA2; 16], 0x3333_4444);

    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    let vol_c = pipe.resolve_volume(&vol_c_key);
    let vol_d = pipe.resolve_volume(&vol_d_key);
    assert!(pipe.set_volume_available(vol_c, true, 1));
    assert!(pipe.set_volume_available(vol_d, true, 1));
    pipe.set_volume_rules(
        vol_c,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    pipe.set_volume_rules(
        vol_d,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    // Seed C:\AppData\FastFiles (managed data), C:\AppData\FastFiles\logs (managed logs),
    // C:\Work (user dir), and D:\AppData\FastFiles (same relative path on a DIFFERENT volume!).
    assert!(pipe.apply_mft_batch_v2(
        vol_c,
        &[
            make_mft(5, 5, "C:", 0, true),
            make_mft(10, 5, "Work", 0, true),
            make_mft(20, 5, "AppData", 0, true),
            make_mft(21, 20, "FastFiles", 0, true),
            make_mft(22, 21, "logs", 0, true),
            make_mft(30, 10, "readme.txt", 64, false),
        ],
    ));
    assert!(pipe.apply_mft_batch_v2(
        vol_d,
        &[
            make_mft(5, 5, "D:", 0, true),
            make_mft(20, 5, "AppData", 0, true),
            make_mft(21, 20, "FastFiles", 0, true),
        ],
    ));

    pipe.set_managed_artifact_dirs(
        &[PathBuf::from(r"C:\AppData\FastFiles")],
        &[PathBuf::from(r"C:\AppData\FastFiles\logs")],
    );
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));

    let make_usn = |frn: u64, parent: u64, usn: u64, reason: u32, name: &str| UsnDeltaV2 {
        fixed: UsnDeltaFixedV2 {
            file_reference_number: frn,
            parent_file_reference_number: parent,
            usn,
            reason,
            field_mask: K_USN_FIELD_MASK_ALL,
            size_bytes: 512,
            file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
            file_name_length_chars: name.len() as u16,
            ..Default::default()
        },
        file_name: name.encode_utf16().collect(),
    };

    // 1. Multiple full managed save + WAL checkpoint + log rotation cycles (create tmp,
    //    delete old ffidx, rename tmp -> ffidx, update db-wal, rotate diagnostics.log -> .1,
    //    delete rotlock) must NOT trigger any compact refresh feedback loop.
    for cycle in 0..3u64 {
        let base_usn = 100 + cycle * 20;
        let managed_cycle = vec![
            make_usn(
                1000 + cycle,
                21,
                base_usn,
                K_USN_REASON_FILE_CREATE,
                "fastfiles.ffidx.tmp.99",
            ),
            make_usn(
                1000 + cycle,
                21,
                base_usn + 1,
                K_USN_REASON_RENAME_NEW_NAME,
                "fastfiles.ffidx",
            ),
            make_usn(
                1050,
                21,
                base_usn + 2,
                K_USN_REASON_FILE_CREATE,
                "fastfiles.db-wal",
            ),
            make_usn(
                1060,
                22,
                base_usn + 3,
                K_USN_REASON_FILE_CREATE,
                "diagnostics.log.rotlock",
            ),
            make_usn(
                1061,
                22,
                base_usn + 4,
                K_USN_REASON_FILE_CREATE,
                "diagnostics.log",
            ),
            make_usn(
                1060,
                22,
                base_usn + 5,
                K_USN_REASON_FILE_DELETE,
                "diagnostics.log.rotlock",
            ),
        ];
        assert!(pipe.apply_usn_batch_v2(vol_c, &managed_cycle));
        assert!(
            !pipe.compact_refresh_due(1),
            "managed save/log rotation cycle {cycle} must not trigger compact rebuild loop"
        );
    }

    // 2. User creates C:\Work\diagnostics.log (same basename, outside managed location):
    //    MUST invalidate compact index and become visible in indexed search!
    assert!(pipe.apply_usn_batch_v2(
        vol_c,
        &[make_usn(
            2001,
            10,
            300,
            K_USN_REASON_FILE_CREATE,
            "diagnostics.log"
        )]
    ));
    assert!(
        pipe.compact_refresh_due(1),
        "user diagnostics.log in C:\\Work must invalidate compact index"
    );
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    let hits = pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 1,
            sort_field: 0,
            descending: false,
            max_results: 32,
            query: "diagnostics.log".encode_utf16().collect(),
            scope_path: r"C:\Work".encode_utf16().collect(),
        },
        None,
        None,
    );
    assert_eq!(hits.candidates.len(), 1);
    assert!(!pipe.compact_refresh_due(1));

    // 3. Same relative path on DIFFERENT volume (D:\AppData\FastFiles\fastfiles.db) is NOT
    //    managed (volume mismatch!) -> MUST invalidate compact index.
    assert!(pipe.apply_usn_batch_v2(
        vol_d,
        &[make_usn(
            3001,
            21,
            310,
            K_USN_REASON_FILE_CREATE,
            "fastfiles.db"
        )]
    ));
    assert!(
        pipe.compact_refresh_due(1),
        "same relative path on unrelated volume D: must invalidate compact index"
    );
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));

    // 4. Moving a user file INTO a managed directory (C:\Work\diagnostics.log -> C:\AppData\FastFiles\logs\diagnostics.log)
    //    MUST invalidate so the stale C:\Work entry is evicted from compact search!
    assert!(pipe.apply_usn_batch_v2(
        vol_c,
        &[make_usn(
            2001,
            22,
            320,
            K_USN_REASON_RENAME_NEW_NAME,
            "diagnostics.log"
        )]
    ));
    assert!(
        pipe.compact_refresh_due(1),
        "moving user file into managed dir must invalidate compact index"
    );
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    let work_after_move = pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 2,
            scope: 1,
            sort_field: 0,
            descending: false,
            max_results: 32,
            query: "diagnostics.log".encode_utf16().collect(),
            scope_path: r"C:\Work".encode_utf16().collect(),
        },
        None,
        None,
    );
    assert!(work_after_move.candidates.is_empty());
    assert!(!pipe.compact_refresh_due(1));

    // 5. Moving a managed file OUT into a user directory (C:\AppData\FastFiles\fastfiles.ffidx -> C:\Work\fastfiles.ffidx)
    //    MUST invalidate!
    assert!(pipe.apply_usn_batch_v2(
        vol_c,
        &[make_usn(
            1002,
            10,
            330,
            K_USN_REASON_RENAME_NEW_NAME,
            "fastfiles.ffidx"
        )]
    ));
    assert!(
        pipe.compact_refresh_due(1),
        "moving managed artifact out to user dir must invalidate compact index"
    );
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));

    // 6. Removing user file C:\Work\fastfiles.ffidx MUST invalidate!
    assert!(pipe.apply_usn_batch_v2(
        vol_c,
        &[make_usn(
            1002,
            10,
            340,
            K_USN_REASON_FILE_DELETE,
            "fastfiles.ffidx"
        )]
    ));
    assert!(
        pipe.compact_refresh_due(1),
        "removing user artifact outside managed dir must invalidate compact index"
    );
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));

    // 7. Ambiguous parent FRN (unknown parent 99999) MUST invalidate conservatively!
    assert!(pipe.apply_usn_batch_v2(
        vol_c,
        &[make_usn(
            4001,
            99_999,
            350,
            K_USN_REASON_FILE_CREATE,
            "fastfiles.db"
        )]
    ));
    assert!(
        pipe.compact_refresh_due(1),
        "ambiguous parent ownership must invalidate conservatively"
    );

    pipe.close();
}

/// K1 regression test: partial store stream failures (after 1 row and in volume 2) and lowered
/// representation limits MUST reject partial output before publication, dirty acknowledgement,
/// or disk save, keep live search accurate, stop tight retries on permanent capacity limits,
/// reject uncertain shutdown caches, and converge cleanly on retry + restart.
#[test]
fn k1_partial_stream_capacity_limits_live_fallback_scheduler_and_shutdown_after_failure() {
    use ff_indexstore::compact_index::{CompactBuildError, CompactBuildLimits};

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("k1_pipe.db");
    let cache_path = tmp.path().join("k1_pipe.ffidx");
    let key_c = VolumeKey::new([0xE1; 16], 1111);
    let key_d = VolumeKey::new([0xE2; 16], 2222);

    // Seed two volumes and reopen cold so builds stream from SQLite `StoreReadSession`.
    let (vol_c, vol_d) = {
        let seed = IndexPipeline::new();
        assert!(seed.open(&db_path.to_string_lossy(), None));
        let vc = seed.resolve_volume(&key_c);
        let vd = seed.resolve_volume(&key_d);
        assert!(seed.set_volume_available(vc, true, 1));
        assert!(seed.set_volume_available(vd, true, 1));
        assert!(seed.apply_mft_batch_v2(
            vc,
            &[
                make_mft(5, 5, "C:", 0, true),
                make_mft(10, 5, "Proj", 0, true),
                make_mft(11, 10, "shared_report_a.rs", 200, false),
                make_mft(12, 10, "shared_report_b.rs", 300, false),
            ],
        ));
        assert!(seed.apply_mft_batch_v2(
            vd,
            &[
                make_mft(5, 5, "D:", 0, true),
                make_mft(20, 5, "Archive", 0, true),
                make_mft(21, 20, "shared_report_c.rs", 400, false),
            ],
        ));
        seed.close();
        (vc, vd)
    };

    let ordered_search_ids = |p: &IndexPipeline| -> Vec<(i64, u64, String)> {
        let resp = p.search_indexed(
            &IndexedSearchRequest {
                request_id: 1,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 64,
                query: "shared_report".encode_utf16().collect(),
                scope_path: Vec::new(),
            },
            None,
            None,
        );
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        resp.candidates
            .into_iter()
            .map(|c| (c.volume_id, c.id, String::from_utf16_lossy(&c.name)))
            .collect()
    };

    let expected_ordered = vec![
        (vol_c.0, 11, "shared_report_a.rs".to_owned()),
        (vol_c.0, 12, "shared_report_b.rs".to_owned()),
        (vol_d.0, 21, "shared_report_c.rs".to_owned()),
    ];

    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    assert_eq!(pipe.resolve_volume(&key_c), vol_c);
    assert_eq!(pipe.resolve_volume(&key_d), vol_d);
    pipe.set_volume_rules(
        vol_c,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    pipe.set_volume_rules(
        vol_d,
        VolumeSetting {
            key: r"D:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(pipe.is_volume_evicted(vol_c));
    assert!(pipe.is_volume_evicted(vol_d));

    // 1. Inject mid-stream failure after 1 row in volume C: partial prefix MUST NOT publish or save.
    pipe.set_compact_test_hooks(CompactTestHooks {
        stream_fault: Some(Arc::new(move |vid, yielded| vid == vol_c && yielded == 1)),
        ..Default::default()
    });
    let out1 = pipe.rebuild_compact_index_detailed(Some(&cache_path));
    assert!(!out1.built);
    assert!(!out1.published);
    assert_eq!(
        out1.error,
        Some(CompactBuildError::StoreReadFailed {
            volume_row_id: vol_c
        })
    );
    assert!(!out1.save.saved);
    assert!(!cache_path.exists());
    assert!(pipe.compact_index_snapshot().is_none());
    assert!(pipe.compact_refresh_due(1));
    assert_eq!(ordered_search_ids(&pipe), expected_ordered);

    // 2. Inject failure in volume D AFTER volume C completely succeeded -> still rejected!
    pipe.set_compact_test_hooks(CompactTestHooks {
        stream_fault: Some(Arc::new(move |vid, yielded| vid == vol_d && yielded == 0)),
        ..Default::default()
    });
    let out2 = pipe.rebuild_compact_index_detailed(Some(&cache_path));
    assert!(!out2.built);
    assert!(!out2.published);
    assert_eq!(
        out2.error,
        Some(CompactBuildError::StoreReadFailed {
            volume_row_id: vol_d
        })
    );
    assert!(!cache_path.exists());
    assert!(pipe.compact_index_snapshot().is_none());
    assert!(pipe.compact_refresh_due(1));
    assert_eq!(ordered_search_ids(&pipe), expected_ordered);

    // Shutdown preparation while build is failing MUST return Uncertain (never save partial index).
    assert!(matches!(
        pipe.prepare_settled_compact_snapshot_for_shutdown(),
        ShutdownCompactSnapshot::Uncertain
    ));

    // 3. Lowered capacity limit (max_volume_index = 0 with 2 online volumes) reports permanent
    //    capacity failure, preserves live search, and stops scheduler from spinning tight retries.
    pipe.set_compact_test_hooks(CompactTestHooks {
        build_limits: Some(CompactBuildLimits {
            max_volume_index: 0,
            ..CompactBuildLimits::default()
        }),
        ..Default::default()
    });
    let out_cap = pipe.rebuild_compact_index_detailed(Some(&cache_path));
    assert!(!out_cap.published);
    assert!(
        out_cap
            .error
            .is_some_and(CompactBuildError::is_capacity_limit)
    );
    assert_eq!(ordered_search_ids(&pipe), expected_ordered);

    let mut sched = CompactRefreshScheduler::new(Duration::ZERO, CompactRefreshConfig::default());
    let pending = 1u64;
    assert_eq!(
        sched.decide(Duration::from_secs(10), false, pending, 0, false),
        CompactRefreshAction::None
    );
    assert_eq!(
        sched.decide(Duration::from_secs(20), false, pending, 0, false),
        CompactRefreshAction::Rebuild { persist_disk: true }
    );
    sched.record_rebuild_outcome(Duration::from_secs(20), true, out_cap);
    // Even long after retry max delay, permanent capacity limit MUST NOT retry while source unchanged.
    assert_eq!(
        sched.decide(Duration::from_secs(500), false, pending, 0, false),
        CompactRefreshAction::None
    );
    // Once a new mutation changes source state, scheduler unblocks cleanly on the next tick.
    assert_eq!(
        sched.decide(Duration::from_secs(501), false, pending + 1, 0, false),
        CompactRefreshAction::Rebuild { persist_disk: true }
    );

    // 4. Clean retry following failures succeeds, persists, and matches exhaustive search across restart.
    pipe.set_compact_test_hooks(CompactTestHooks::default());
    let out_clean = pipe.rebuild_compact_index_detailed(Some(&cache_path));
    assert!(out_clean.built);
    assert!(out_clean.published);
    assert!(out_clean.error.is_none());
    assert!(out_clean.save.saved);
    assert!(!pipe.compact_refresh_due(1));
    assert_eq!(ordered_search_ids(&pipe), expected_ordered);

    let settled = match pipe.prepare_settled_compact_snapshot_for_shutdown() {
        ShutdownCompactSnapshot::Settled(s) => s,
        _ => panic!("expected settled snapshot after clean rebuild"),
    };
    pipe.close();
    assert!(IndexPipeline::persist_compact_cache_settled(
        &cache_path,
        &db_path,
        &settled
    ));

    let restarted = IndexPipeline::new();
    assert!(restarted.load_compact_cache_if_fresh(&cache_path, &db_path));
    assert!(restarted.open(&db_path.to_string_lossy(), None));
    assert!(restarted.verify_compact_cache_matches_open_store());
    assert_eq!(ordered_search_ids(&restarted), expected_ordered);
    restarted.close();
}

/// K2 regression test:
/// 1. Pausing a cold build AFTER it acquires its pinned WAL `StoreReadSession` snapshot allows
///    interactive searches AND concurrent commits to complete immediately before release, and
///    the older build cannot acknowledge or overwrite the newer commit.
/// 2. Mixed volume sizes (large unavailable volume + small online volume) keep compact
///    allocation tightly sized to online entries without over-allocating for offline rows.
#[test]
fn k2_paused_cold_build_allows_concurrent_reads_and_commits_and_mixed_volume_sizes() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("k2_concurrent.db");
    let cache_path = tmp.path().join("k2_concurrent.ffidx");
    let key_online = VolumeKey::new([0xF1; 16], 7001);
    let key_offline = VolumeKey::new([0xF2; 16], 7002);

    // Seed small online volume (22 rows) + large unavailable volume (4,000 rows).
    let (vol_online, vol_offline) = {
        let seed = IndexPipeline::new();
        assert!(seed.open(&db_path.to_string_lossy(), None));
        let von = seed.resolve_volume(&key_online);
        let voff = seed.resolve_volume(&key_offline);
        assert!(seed.set_volume_available(von, true, 1));
        assert!(seed.set_volume_available(voff, true, 1));

        let mut on_rows = vec![
            make_mft(5, 5, "C:", 0, true),
            make_mft(10, 5, "Active", 0, true),
        ];
        for i in 0..20u64 {
            on_rows.push(make_mft(
                100 + i,
                10,
                &format!("online_doc_{i:02}.rs"),
                256 + i,
                false,
            ));
        }
        assert!(seed.apply_mft_batch_v2(von, &on_rows));

        let mut off_rows = vec![
            make_mft(5, 5, "E:", 0, true),
            make_mft(10, 5, "ColdArchive", 0, true),
        ];
        for i in 0..4000u64 {
            off_rows.push(make_mft(
                1000 + i,
                10,
                &format!("offline_blob_{i:05}.bin"),
                4096,
                false,
            ));
        }
        assert!(seed.apply_mft_batch_v2(voff, &off_rows));
        assert!(seed.set_volume_available(voff, false, 2));
        seed.close();
        (von, voff)
    };

    let pipe = Arc::new(IndexPipeline::new());
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    assert_eq!(pipe.resolve_volume(&key_online), vol_online);
    assert_eq!(pipe.resolve_volume(&key_offline), vol_offline);
    pipe.set_volume_rules(
        vol_online,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    pipe.set_volume_rules(
        vol_offline,
        VolumeSetting {
            key: r"E:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    assert!(pipe.is_volume_evicted(vol_online));

    // Pause cold build right after it acquires its pinned WAL read snapshot.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let armed = Arc::new(AtomicBool::new(true));
    {
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        let armed = Arc::clone(&armed);
        pipe.set_compact_test_hooks(CompactTestHooks {
            on_after_snapshot_acquired: Some(Arc::new(move |_gen| {
                if armed.swap(false, Ordering::AcqRel) {
                    entered.wait();
                    release.wait();
                }
            })),
            ..Default::default()
        });
    }

    let pipe_bg = Arc::clone(&pipe);
    let cache_bg = cache_path.clone();
    let builder = thread::spawn(move || pipe_bg.rebuild_compact_index_detailed(Some(&cache_bg)));
    entered.wait();

    // WHILE the cold build is paused mid-materialization:
    // 1. Interactive search MUST complete immediately (zero lock wait on `self.state`).
    let t0 = Instant::now();
    let live_resp = pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 64,
            query: "online_doc_".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(live_resp.status, IndexedSearchStatus::Completed);
    assert_eq!(live_resp.candidates.len(), 20);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "interactive search must not block behind paused cold build"
    );

    // 2. Concurrent MFT commit MUST also complete immediately before the cold build resumes!
    let t_commit = Instant::now();
    assert!(pipe.apply_mft_batch_v2(
        vol_online,
        &[make_mft(
            500,
            10,
            "committed_during_cold_build.rs",
            512,
            false
        )],
    ));
    assert!(
        t_commit.elapsed() < Duration::from_secs(2),
        "concurrent commit must not block behind paused cold build"
    );

    // Release the older cold build -> it MUST NOT publish or clear pending mutations.
    release.wait();
    let old_out = builder.join().expect("join cold builder");
    assert!(!old_out.published);
    assert!(old_out.superseded);
    assert!(pipe.compact_refresh_due(1));

    // Clean rebuild after release captures all 23 online records (and 0 of the 4,002 offline records!)
    // without inflating `records.capacity()` for the large unavailable volume.
    pipe.set_compact_test_hooks(CompactTestHooks::default());
    let fresh_out = pipe.rebuild_compact_index_detailed(Some(&cache_path));
    assert!(fresh_out.published);
    assert!(fresh_out.save.saved);
    assert!(!pipe.compact_refresh_due(1));

    let snap = pipe
        .compact_index_snapshot()
        .expect("fresh compact snapshot");
    assert_eq!(snap.record_count(), 23);
    assert_eq!(
        snap.records.capacity(),
        23,
        "compact allocation must match online entries, not large offline volume"
    );

    let after_resp = pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 2,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 64,
            query: "committed_during_cold_build".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert_eq!(after_resp.candidates.len(), 1);
    let offline_resp = pipe.search_indexed(
        &IndexedSearchRequest {
            request_id: 3,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 64,
            query: "offline_blob".encode_utf16().collect(),
            scope_path: Vec::new(),
        },
        None,
        None,
    );
    assert!(offline_resp.candidates.is_empty());

    pipe.close();
}

#[test]
fn m1_m2_cold_batched_streaming_ancestor_cache_cycles_fallback_and_route_parity() {
    use ff_engine::index_pipeline::SearchTestHooks;
    use ff_indexstore::read_session::ReadSessionFaultPoint;
    use ff_protocol::ui_protocol::IndexedSearchResponse;

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("m1_m2_parity.db");
    let cache_path = tmp.path().join("m1_m2_parity.ffidx");

    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    let vol_id = pipe.resolve_volume(&VolumeKey::new([0xD3; 16], 0xD301));
    assert!(pipe.set_volume_available(vol_id, true, 1));
    pipe.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );

    // Build a 10-level deep directory chain (FRNs 10..20), plus a missing-parent orphan (900)
    // and a 2-node cyclic parent chain (50 <-> 51) with 40 cyclic siblings!
    let mut recs = Vec::with_capacity(2_600);
    recs.push(make_mft(5, 5, "C:", 0, true));
    let mut parent = 5u64;
    for depth in 0..10u64 {
        let dir_frn = 10 + depth;
        recs.push(make_mft(
            dir_frn,
            parent,
            &format!("Deep_{depth:02}"),
            0,
            true,
        ));
        parent = dir_frn;
    }
    let deep_leaf = parent;
    for i in 0..2_500u64 {
        let name = if i % 5 == 0 {
            format!("deep_sibling_{i:05}_alpha.txt")
        } else {
            format!("broad_entry_{i:05}.dat")
        };
        recs.push(make_mft(
            1_000 + i,
            deep_leaf,
            &name,
            100 + (i % 997),
            false,
        ));
    }
    // Missing-parent orphan + 2-node parent cycle (`CycleA <-> CycleB`).
    recs.push(make_mft(
        900,
        999_999, // missing parent!
        "orphan_alpha.txt",
        256,
        false,
    ));
    recs.push(make_mft(50, 51, "CycleA", 0, true));
    recs.push(make_mft(51, 50, "CycleB", 0, true));
    for i in 0..40u64 {
        recs.push(make_mft(
            5_000 + i,
            50,
            &format!("cyclic_alpha_{i:02}.txt"),
            300 + i,
            false,
        ));
    }

    assert!(pipe.apply_mft_batch_v2(vol_id, &recs));
    assert!(pipe.mark_scan_complete(vol_id));
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));

    type SearchParitySig = (IndexedSearchStatus, bool, Vec<(i64, u64, String, String)>);
    let extract_sig = |resp: &IndexedSearchResponse| -> SearchParitySig {
        (
            resp.status,
            resp.truncated,
            resp.candidates
                .iter()
                .map(|c| {
                    (
                        c.volume_id,
                        c.id,
                        String::from_utf16_lossy(&c.name),
                        String::from_utf16_lossy(&c.folder),
                    )
                })
                .collect(),
        )
    };

    // 1. Capture reference ordered IDs, paths & truncation from hot projection + compact index.
    let queries = [
        ("size:>0", 1u32, 0u8),
        ("size:>0", 10, 0),
        ("size:>0", 500, 0),
        ("deep_sibling_", 10, 0),
        ("deep_sibling_", 500, 0),
        ("deep_sibling_", 500, 3), // sort by Size
        ("a", 25, 1),              // 1-char no ASCII prefilter, sort by Name
    ];
    let mut reference_hot = Vec::new();
    let mut reference_compact = Vec::new();
    for &(q, limit, sort_field) in &queries {
        let req = IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field,
            descending: false,
            max_results: limit,
            query: q.encode_utf16().collect(),
            scope_path: Vec::new(),
        };
        let mut hot_t = SearchTimings {
            detailed_diagnostics: true,
            ..Default::default()
        };
        reference_hot.push(extract_sig(&pipe.search_indexed(
            &req,
            Some(&mut hot_t),
            None,
        )));
        reference_compact.push(extract_sig(&pipe.search_indexed(&req, None, None)));
    }

    // 2. Evict to cold and verify exact parity + bounded live records + ancestor cache reuse
    //    across BOTH normal cold route AND `force_canonical_cold_scan` AND `CandidateStreamError` fallback!
    pipe.unload_volume_from_projection(vol_id);
    assert!(pipe.is_volume_evicted(vol_id));

    for (idx, &(q, limit, sort_field)) in queries.iter().enumerate() {
        let req = IndexedSearchRequest {
            request_id: 100 + idx as u64,
            scope: 3,
            sort_field,
            descending: false,
            max_results: limit,
            query: q.encode_utf16().collect(),
            scope_path: Vec::new(),
        };
        let mut cold_t = SearchTimings {
            detailed_diagnostics: true,
            ..Default::default()
        };
        let cold_resp = pipe.search_indexed(&req, Some(&mut cold_t), None);
        assert!(cold_t.cold_search_used);
        assert!(
            cold_t.peak_cold_live_records <= 512,
            "cold peak live records {} exceeded 512 batch cap for q={q:?} lim={limit}",
            cold_t.peak_cold_live_records
        );
        // Deep 10-level sibling + cyclic + missing-parent hits must stay within tiny SQL probe count!
        assert!(
            cold_t.durable_ancestor_sql_probes <= 30,
            "ancestor SQL probes {} too high for q={q:?} lim={limit}",
            cold_t.durable_ancestor_sql_probes
        );
        assert_eq!(
            extract_sig(&cold_resp),
            reference_hot[idx],
            "cold batched search must match hot projection parity for q={q:?} lim={limit}"
        );
        // Verify cyclic and orphan rows NEVER fabricated paths.
        for c in &cold_resp.candidates {
            let name = String::from_utf16_lossy(&c.name);
            assert!(!name.starts_with("cyclic_alpha_"));
            assert_ne!(name, "orphan_alpha.txt");
        }
    }

    // Check compact index vs hot/cold parity on valid queries (`deep_sibling_` across limits & sorts).
    assert_eq!(reference_compact[3], reference_hot[3]);
    assert_eq!(reference_compact[4], reference_hot[4]);
    assert_eq!(reference_compact[5], reference_hot[5]);

    // 3. Staged FTS5 `CandidateStreamError` fallback: zero duplicates and exact parity with reference.
    pipe.set_read_session_fault_injector(Some(Arc::new(|p| {
        p == ReadSessionFaultPoint::CandidateStreamError
    })));
    let fts_req = IndexedSearchRequest {
        request_id: 300,
        scope: 3,
        sort_field: 0,
        descending: false,
        max_results: 500,
        query: "deep_sibling_".encode_utf16().collect(),
        scope_path: Vec::new(),
    };
    let mut fb_t = SearchTimings {
        detailed_diagnostics: true,
        ..Default::default()
    };
    let fb_resp = pipe.search_indexed(&fts_req, Some(&mut fb_t), None);
    assert_eq!(fb_resp.status, IndexedSearchStatus::Completed);
    assert_eq!(fb_resp.candidates.len(), 500);
    assert!(fb_t.peak_cold_live_records <= 512);
    assert!(fb_t.durable_ancestor_sql_probes <= 20);
    assert!(fb_t.durable_ancestor_cache_hits >= 490);
    assert_eq!(extract_sig(&fb_resp), reference_hot[4]);
    assert_eq!(extract_sig(&fb_resp), reference_compact[4]);
    // Verify zero duplicate IDs.
    let fb_ids: std::collections::HashSet<u64> = fb_resp.candidates.iter().map(|c| c.id).collect();
    assert_eq!(fb_ids.len(), fb_resp.candidates.len());

    // 4. Mid-batch fatal `Stream` error returns `Unavailable` (NEVER a falsely complete prefix!).
    let stream_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sc = Arc::clone(&stream_count);
    pipe.set_read_session_fault_injector(Some(Arc::new(move |p| {
        p == ReadSessionFaultPoint::Stream
            && sc.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 600
    })));
    pipe.set_search_test_hooks(SearchTestHooks {
        force_canonical_cold_scan: true,
        ..Default::default()
    });
    let mut err_t = SearchTimings {
        detailed_diagnostics: true,
        ..Default::default()
    };
    let err_resp = pipe.search_indexed(&fts_req, Some(&mut err_t), None);
    assert_eq!(
        err_resp.status,
        IndexedSearchStatus::Unavailable,
        "mid-batch stream failure must return Unavailable, not a falsely complete prefix"
    );
    assert!(err_resp.candidates.is_empty());

    // 5. `FindEntry` fault returns `Unavailable` cleanly (not silently dropped as invalid ancestry!).
    pipe.set_read_session_fault_injector(Some(Arc::new(|p| p == ReadSessionFaultPoint::FindEntry)));
    let find_err_resp = pipe.search_indexed(&fts_req, Some(&mut err_t), None);
    assert_eq!(find_err_resp.status, IndexedSearchStatus::Unavailable);

    pipe.set_read_session_fault_injector(None);
    pipe.set_search_test_hooks(SearchTestHooks::default());
    pipe.close();
}
