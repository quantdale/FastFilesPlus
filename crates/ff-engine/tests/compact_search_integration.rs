//! Integration tests and real-scale benchmark for the UFFS-inspired `CompactSearchIndex`
//! and `fastfiles.ffidx` binary cache wired through `IndexPipeline`.

use std::time::Instant;

use ff_engine::index_pipeline::{IndexPipeline, SearchTimings};
use ff_indexstore::compact_cache::{load_compact_cache, save_compact_cache};
use ff_indexstore::compact_index::CompactSearchIndex;
use ff_indexstore::identity::VolumeKey;
use ff_protocol::records::{MftRecordFixedV2, MftRecordV2};
use ff_protocol::settings::VolumeSetting;
use ff_protocol::ui_protocol::{IndexedSearchRequest, IndexedSearchStatus};
use tempfile::TempDir;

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
