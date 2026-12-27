//! Integration tests and real-scale benchmark for the UFFS-inspired `CompactSearchIndex`
//! and `fastfiles.ffidx` binary cache wired through `IndexPipeline`.

use std::time::Instant;

use ff_engine::index_pipeline::{IndexPipeline, SearchTimings};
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

    // Build compact index and verify tight vector shrinkage + searchability.
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));
    let snap1 = pipe.compact_index_snapshot().expect("compact snapshot 1");
    assert_eq!(snap1.record_count(), 5003);
    assert_eq!(
        snap1.records.capacity(),
        snap1.records.len(),
        "CompactSearchIndex.records must shrink_to_fit after build"
    );

    // Self-induced USN events for engine DB/cache/log artifacts must NOT mark compact refresh due
    // and must NOT populate Projection.
    let self_usn = vec![
        UsnDeltaV2 {
            fixed: UsnDeltaFixedV2 {
                file_reference_number: 90_001,
                parent_file_reference_number: 10,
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
                parent_file_reference_number: 10,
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
                parent_file_reference_number: 10,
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
        "internal engine artifact USN churn must not trigger self-rebuild feedback loop"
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
