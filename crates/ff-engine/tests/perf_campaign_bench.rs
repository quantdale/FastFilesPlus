//! Repeatable Phase-1 performance campaign benchmarks for Track A (Search, Index, Cold Start)
//! and Track B (Ingestion, Snapshot Export/Publish, Degraded Enumeration).
//!
//! Run with:
//! `cargo test --profile release-test --features ff-setup/release-test,ff-ipc/ipc-testing -p ff-engine --test perf_campaign_bench -- --ignored --nocapture --test-threads=1`

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use ff_engine::compact_search::search_compact_index;
use ff_engine::degraded_enumerator::enumerate_directory_degraded;
use ff_engine::index_pipeline::IndexPipeline;
use ff_engine::snapshot_publisher::{PublishTimings, SnapshotPublisher};
use ff_indexstore::compact_cache::{load_compact_cache, save_compact_cache};
use ff_indexstore::compact_index::CompactSearchIndex;
use ff_indexstore::entry_record::{EntryChange, EntryRecord};
use ff_indexstore::identity::{FileId, VolumeKey, VolumeRowId};
use ff_indexstore::projection::Projection;
use ff_indexstore::store::Store;
use ff_protocol::records::{MftRecordFixedV2, MftRecordV2};
use ff_protocol::settings::{DirectoryRule, VolumeSetting};
use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, PooledSnapshotDirectory, PooledSnapshotEntry,
    serialize_pooled_snapshot_to, serialized_pooled_snapshot_size,
};
use ff_protocol::ui_protocol::{IndexedSearchRequest, IndexedSearchStatus};
use ff_search::query::{Candidate, CandidateView, FilterRegistry, parse_query};
use ff_search::search::{SearchAccumulator, SearchRequest, SearchScope, SortField};
use tempfile::TempDir;

const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    let n = samples.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        samples[n / 2]
    } else {
        (samples[n / 2 - 1] + samples[n / 2]) * 0.5
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn make_entry(
    frn: u64,
    parent: u64,
    name: &str,
    size: u64,
    is_dir: bool,
    mtime: u64,
) -> EntryRecord {
    EntryRecord {
        id: FileId::from_ntfs(frn),
        parent_id: FileId::from_ntfs(parent),
        name: name.encode_utf16().collect(),
        creation_time: mtime.saturating_sub(86_400 * 10_000_000),
        last_modified_time: mtime,
        last_access_time: mtime,
        size_bytes: size,
        allocated_size_bytes: (size + 4095) & !4095,
        allocated_size_known: true,
        attributes: if is_dir {
            K_FILE_ATTRIBUTE_DIRECTORY
        } else {
            K_FILE_ATTRIBUTE_ARCHIVE
        },
    }
}

fn build_synthetic_projection(total_entries: usize) -> (Projection, VolumeRowId, VolumeKey) {
    let mut proj = Projection::new();
    let vol_id = VolumeRowId(1);
    let vol_key = VolumeKey::new([0x5A; 16], 0x1234_5678);
    let exts = [
        "rs", "toml", "dll", "exe", "png", "jpg", "mp4", "pdf", "json", "log", "txt", "zip", "cpp",
        "h", "py", "ts", "md", "yaml", "xml", "dat", "bin", "sys", "pdb", "lib",
    ];
    let prefixes = [
        "main",
        "config",
        "shader",
        "report",
        "backup",
        "module",
        "render",
        "index",
        "cache",
        "driver",
        "engine",
        "layout",
        "dialog",
        "widget",
        "parser",
        "server",
        "client",
        "worker",
        "project",
        "cargo",
        "fastfiles",
        "document",
        "snapshot",
        "archive",
    ];

    let mut next_frn = 10u64;
    let base_mtime = 134_100_000_000_000_000u64;
    proj.upsert(vol_id, &make_entry(5, 5, "C:", 0, true, base_mtime));

    let top_dirs = [
        "Windows",
        "Program Files",
        "Users",
        "Projects",
        "Data",
        "Media",
        "Games",
        "Archives",
    ];
    let mut dir_frns: Vec<u64> = Vec::with_capacity(12_000);
    let mut projects_frn = 0u64;

    for &td in &top_dirs {
        let f = next_frn;
        next_frn += 1;
        if td == "Projects" {
            projects_frn = f;
        }
        proj.upsert(vol_id, &make_entry(f, 5, td, 0, true, base_mtime));
        dir_frns.push(f);
    }

    let target_dirs = (total_entries / 60).clamp(200, 10_000);
    let mut cursor = 0usize;
    while dir_frns.len() < target_dirs {
        let parent = dir_frns[cursor % dir_frns.len()];
        cursor += 1;
        for sub in 0..8 {
            if dir_frns.len() >= target_dirs {
                break;
            }
            let f = next_frn;
            next_frn += 1;
            let dname = if parent == projects_frn && sub == 0 {
                "FastFiles-rs".to_owned()
            } else {
                format!("dir_{f:05}_{sub}")
            };
            proj.upsert(vol_id, &make_entry(f, parent, &dname, 0, true, base_mtime));
            dir_frns.push(f);
        }
    }

    let ff_dir = dir_frns
        .iter()
        .copied()
        .find(|&f| f > projects_frn)
        .unwrap_or(projects_frn);
    for (name, sz) in [
        ("Cargo.toml", 4096u64),
        ("main.rs", 32_768),
        ("FastFiles_project_main.rs", 65_536),
        ("screenshot_4k.png", 12_500_000),
        ("backup_release.zip", 85_000_000),
    ] {
        let f = next_frn;
        next_frn += 1;
        proj.upsert(vol_id, &make_entry(f, ff_dir, name, sz, false, base_mtime));
    }

    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let remaining = total_entries.saturating_sub(proj.entry_count());
    for i in 0..remaining {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let parent = dir_frns[(state as usize) % dir_frns.len()];
        let pref = prefixes[((state >> 16) as usize) % prefixes.len()];
        let ext = exts[((state >> 24) as usize) % exts.len()];
        let f = next_frn;
        next_frn += 1;
        let name = if i % 500 == 0 {
            format!("{pref}_caf\u{00E9}_{i}.{ext}")
        } else if i % 97 == 0 {
            format!("file_{i}.rs")
        } else {
            format!("{pref}_{}_{i}.{ext}", (state >> 32) & 0x3FF)
        };
        let size = if i % 40 == 0 {
            15_000_000 + ((state >> 40) & 0x0FFF_FFFF)
        } else {
            256 + ((state >> 40) & 0xFFFF)
        };
        let mtime = base_mtime.saturating_sub(((state >> 48) % 365) * 86_400 * 10_000_000);
        proj.upsert(vol_id, &make_entry(f, parent, &name, size, false, mtime));
    }

    (proj, vol_id, vol_key)
}

fn make_mft_v2(frn: u64, parent: u64, name: &str, size: u64, is_dir: bool) -> MftRecordV2 {
    let u16_name: Vec<u16> = name.encode_utf16().collect();
    MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: frn,
            parent_file_reference_number: parent,
            creation_time: 134_000_000_000_000_000,
            last_modified_time: 134_100_000_000_000_000,
            last_access_time: 134_100_000_000_000_000,
            size_bytes: size,
            allocated_size_bytes: (size + 4095) & !4095,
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

fn estimate_compact_bytes(idx: &CompactSearchIndex) -> usize {
    idx.records.len() * std::mem::size_of_val(idx.records.first().unwrap())
        + idx.names_utf8.len()
        + idx.names_folded.len()
        + idx.child_offsets.len() * 4
        + idx.child_values.len() * 4
        + idx.extensions.offsets.len() * 4
        + idx.extensions.values.len() * 4
        + idx.trigrams.keys.len() * 8
        + idx.trigrams.offsets.len() * 4
        + idx.trigrams.values.len() * 4
}

#[test]
#[ignore]
fn bench_track_a_search_and_cold_start() {
    const N_ENTRIES: usize = 500_000;
    let t_setup = Instant::now();
    let (proj, vol_id, vol_key) = build_synthetic_projection(N_ENTRIES);
    let vols = vec![(vol_id, vol_key, "C:".to_owned(), true)];
    println!(
        "[SETUP] synthetic projection {} entries built in {:.1} ms (proj_est={:.1} MiB)",
        proj.entry_count(),
        t_setup.elapsed().as_secs_f64() * 1000.0,
        proj.estimated_memory_bytes() as f64 / (1024.0 * 1024.0)
    );

    // 1. CompactSearchIndex::build_from_projection (5 runs)
    let mut build_ms = Vec::with_capacity(5);
    let mut last_idx = None;
    for _ in 0..5 {
        let t = Instant::now();
        let idx = CompactSearchIndex::build_from_projection(&proj, &vols, 128 * 1024 * 1024, 1);
        build_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        last_idx = Some(idx);
    }
    let idx = last_idx.expect("idx");
    let compact_mb = estimate_compact_bytes(&idx) as f64 / (1024.0 * 1024.0);
    println!(
        "BENCH_METRIC track=A name=compact_build_from_projection_500k median_ms={:.2} mem_mib={:.2} records={}",
        median(&mut build_ms),
        compact_mb,
        idx.record_count()
    );

    // 2. save_compact_cache & load_compact_cache (5 runs)
    let tmp = TempDir::new().expect("tempdir");
    let cache_path = tmp.path().join("bench_500k.ffidx");
    let mut save_ms = Vec::with_capacity(5);
    let mut load_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        save_compact_cache(&cache_path, &idx).expect("save");
        save_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let cache_mb = std::fs::metadata(&cache_path).map_or(0, |m| m.len()) as f64 / (1024.0 * 1024.0);
    let mut loaded_idx = None;
    for _ in 0..5 {
        let t = Instant::now();
        let l = load_compact_cache(&cache_path).expect("load");
        load_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        loaded_idx = Some(l);
    }
    let loaded = loaded_idx.expect("loaded");
    println!(
        "BENCH_METRIC track=A name=ffidx_save_500k median_ms={:.2} file_mib={:.2}",
        median(&mut save_ms),
        cache_mb
    );
    println!(
        "BENCH_METRIC track=A name=ffidx_load_500k median_ms={:.2} records={}",
        median(&mut load_ms),
        loaded.record_count()
    );

    // 3. Query latency suite across 11 runs each (p50, p95, p99)
    let queries: &[(&str, &str, u8, &str)] = &[
        ("short_2char", "rs", 3, ""),
        ("short_3char", "car", 3, ""),
        ("literal_exact", "Cargo.toml", 3, ""),
        ("high_match_1char", "a", 3, ""),
        ("multi_token", "project main", 3, ""),
        ("ext_filter", "ext:rs", 3, ""),
        ("kind_code", "kind:code", 3, ""),
        ("size_filter", "size:>10mb", 3, ""),
        ("modified_filter", "dm:last7days", 3, ""),
        ("is_folder", "is:folder", 3, ""),
        ("regex_query", "regex:^file_[0-9]+\\.rs$", 3, ""),
        ("fuzzy", "fuzzy:ffpmain", 3, ""),
        ("folder_scoped", "main", 1, r"C:\Projects"),
        ("miss_query", "zzzznonexistent999", 3, ""),
    ];
    for &(label, q, scope, sp) in queries {
        let req = IndexedSearchRequest {
            request_id: 1,
            scope,
            sort_field: 0,
            descending: false,
            max_results: 500,
            query: q.encode_utf16().collect(),
            scope_path: sp.encode_utf16().collect(),
        };
        let _ = search_compact_index(&loaded, &req, q, sp, &|| false);
        let mut samples = Vec::with_capacity(11);
        let mut last_hits = 0usize;
        for _ in 0..11 {
            let t = Instant::now();
            let resp = search_compact_index(&loaded, &req, q, sp, &|| false);
            samples.push(t.elapsed().as_secs_f64() * 1000.0);
            last_hits = resp.as_ref().map_or(0, |r| r.candidates.len());
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "BENCH_METRIC track=A name=query_{label} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} hits={last_hits}",
            percentile(&samples, 0.50),
            percentile(&samples, 0.95),
            percentile(&samples, 0.99),
        );
    }

    // 4. SQLite Store::open (first cold open includes host_fold_signature) + apply_batch + build_from_store
    const SQLITE_N: usize = 50_000;
    let mut batch_changes: Vec<EntryChange> = Vec::with_capacity(SQLITE_N);
    batch_changes.push(EntryChange::upsert(make_entry(5, 5, "C:", 0, true, 200)));
    for i in 1..SQLITE_N {
        let name = format!("module_item_{i}.rs");
        batch_changes.push(EntryChange::upsert(make_entry(
            10 + i as u64,
            5,
            &name,
            4096,
            false,
            200,
        )));
    }

    let mut sqlite_open_cold_ms = 0.0f64;
    let mut sqlite_write_ms = Vec::with_capacity(5);
    let mut build_store_ms = Vec::with_capacity(5);
    for run in 0..5 {
        let db_path = tmp.path().join(format!("store_bench_{run}.db"));
        let mut store = Store::new();
        let t_o = Instant::now();
        assert!(store.open(&db_path.to_string_lossy()).opened);
        if run == 0 {
            sqlite_open_cold_ms = t_o.elapsed().as_secs_f64() * 1000.0;
        }
        let (sv, _) = store.get_or_create_volume(&vol_key).expect("vol");
        let t_w = Instant::now();
        for chunk in batch_changes.chunks(1024) {
            assert!(store.apply_batch(sv, chunk));
        }
        sqlite_write_ms.push(t_w.elapsed().as_secs_f64() * 1000.0);

        let db_size = std::fs::metadata(&db_path).map_or(0, |m| m.len());
        let svols = vec![(sv, vol_key, "C:".to_owned(), true)];
        let t_b = Instant::now();
        let sidx = CompactSearchIndex::build_from_store(&store, &svols, db_size, 1);
        build_store_ms.push(t_b.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(sidx.record_count(), SQLITE_N);
        store.close(false);
    }
    let write_med = median(&mut sqlite_write_ms);
    println!("BENCH_METRIC track=A name=sqlite_first_open_cold cold_ms={sqlite_open_cold_ms:.2}");
    println!(
        "BENCH_METRIC track=A name=sqlite_apply_batch_50k median_ms={write_med:.2} entries_per_sec={:.0}",
        SQLITE_N as f64 / (write_med / 1000.0)
    );
    println!(
        "BENCH_METRIC track=A name=compact_build_from_store_50k median_ms={:.2}",
        median(&mut build_store_ms)
    );

    // 5. ff-search SearchAccumulator::admit_view + sort fallback on 50k candidates (5 runs)
    let parsed = parse_query("module", FilterRegistry::with_defaults());
    let sreq = SearchRequest {
        query: parsed,
        scope: SearchScope::AllIndexedLocations,
        scope_path: String::new(),
        sort_field: SortField::Relevance,
        descending: false,
        chunk_size: 1024,
        max_results: 500,
        persistent_only: false,
        candidate_filter: None,
        candidate_filter_requires_folder: false,
    };
    let names_u16: Vec<Vec<u16>> = (0..50_000)
        .map(|i| {
            format!("src_module_item_{i:05}.rs")
                .encode_utf16()
                .collect()
        })
        .collect();
    let mut admit_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        let mut acc = SearchAccumulator::new(&sreq, None, None);
        for (i, name_u16) in names_u16.iter().enumerate() {
            let view = CandidateView {
                name: name_u16,
                folder: r"C:\Projects",
                size_bytes: 4096,
                modified_time: 200,
                is_directory: false,
                created_time: 100,
                volume_id: 1,
                id: i as u64,
                parent_id: 5,
                persistent_indexed: true,
                name_ascii_lower: true,
                allocated_size_bytes: 4096,
                allocated_size_known: true,
                name_is_ascii: true,
                is_hidden: false,
            };
            if acc.admit_view(&view) {
                let cand = Candidate {
                    name: String::from_utf16_lossy(name_u16),
                    folder: r"C:\Projects".to_owned(),
                    size_bytes: 4096,
                    modified_time: 200,
                    is_directory: false,
                    created_time: 100,
                    volume_id: 1,
                    id: i as u64,
                    parent_id: 5,
                    persistent_indexed: true,
                    allocated_size_bytes: 4096,
                    allocated_size_known: true,
                    is_hidden: false,
                };
                acc.add_view_matched(cand, None);
            }
        }
        let res = acc.finish();
        assert_eq!(res.results.len(), 500);
        admit_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=A name=ff_search_admit_view_50k median_ms={:.2}",
        median(&mut admit_ms)
    );
}

fn create_synthetic_dir_tree(
    root: &Path,
    dirs: usize,
    files_per_dir: usize,
) -> Vec<std::path::PathBuf> {
    let mut all_dirs = Vec::with_capacity(dirs);
    for d in 0..dirs {
        let dir = root
            .join(format!("group_{:02}", d % 10))
            .join(format!("dir_{d:04}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..files_per_dir {
            let p = dir.join(format!("file_{d:04}_{f:03}.txt"));
            std::fs::write(&p, b"x").expect("write");
        }
        all_dirs.push(dir);
    }
    all_dirs
}

#[test]
#[ignore]
fn bench_track_b_engine_and_snapshot() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. IndexPipeline::apply_mft_batch_v2 with default exclude rules (100k records, 5 runs)
    const MFT_N: usize = 100_000;
    let mut mft_records: Vec<MftRecordV2> = Vec::with_capacity(MFT_N);
    mft_records.push(make_mft_v2(5, 5, "C:", 0, true));
    for d in 0..500u64 {
        mft_records.push(make_mft_v2(10 + d, 5, &format!("Folder_{d:03}"), 0, true));
    }
    for i in 0..(MFT_N - 501) {
        let parent = 10 + (i as u64 % 500);
        mft_records.push(make_mft_v2(
            1000 + i as u64,
            parent,
            &format!("document_{i:06}.rs"),
            4096 + (i as u64 % 65536),
            false,
        ));
    }
    let default_rules = VolumeSetting {
        key: r"C:\".to_owned(),
        enabled: true,
        rules: vec![
            DirectoryRule {
                path: r"C:\$Recycle.Bin".to_owned(),
                include: false,
            },
            DirectoryRule {
                path: r"C:\System Volume Information".to_owned(),
                include: false,
            },
        ],
    };

    let mut mft_ingest_ms = Vec::with_capacity(5);
    let mut last_pipeline = None;
    let mut last_vol = VolumeRowId(0);
    for run in 0..5 {
        let db_path = tmp.path().join(format!("pipeline_mft_{run}.db"));
        let pipeline = IndexPipeline::new();
        assert!(pipeline.open(&db_path.to_string_lossy(), None));
        let vol_id = pipeline.resolve_volume(&VolumeKey::new([0x77; 16], 1));
        assert!(pipeline.set_volume_available(vol_id, true, 1));
        pipeline.set_volume_rules(vol_id, default_rules.clone());

        let t = Instant::now();
        for chunk in mft_records.chunks(4096) {
            assert!(pipeline.apply_mft_batch_v2(vol_id, chunk));
        }
        mft_ingest_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        if run == 4 {
            last_vol = vol_id;
            last_pipeline = Some(pipeline);
        } else {
            pipeline.close();
        }
    }
    let mft_med = median(&mut mft_ingest_ms);
    println!(
        "BENCH_METRIC track=B name=pipeline_mft_ingest_100k_with_rules median_ms={mft_med:.2} entries_per_sec={:.0}",
        MFT_N as f64 / (mft_med / 1000.0)
    );

    // 2. IndexPipeline::export_directory_snapshot_bounded_pooled on 100k-entry hot projection (5 runs)
    let pipeline = last_pipeline.expect("pipeline");
    let root_prefix: Vec<u16> = r"C:\".encode_utf16().collect();
    let mut export_ms = Vec::with_capacity(5);
    let mut exported_dirs = 0usize;
    for _ in 0..5 {
        let t = Instant::now();
        let snap = pipeline.export_directory_snapshot_bounded_pooled(last_vol, &root_prefix, 4096);
        export_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        exported_dirs = snap.len();
    }
    pipeline.close();
    println!(
        "BENCH_METRIC track=B name=export_dir_snapshot_bounded_100k median_ms={:.2} dirs={exported_dirs}",
        median(&mut export_ms)
    );

    // 3. Snapshot serialization + SnapshotPublisher::publish_pooled_slice on 4,096 dirs / ~102k entries (5 runs)
    let mut pooled_snap: BTreeMap<Vec<u16>, PooledSnapshotDirectory> = BTreeMap::new();
    for d in 0..4096u32 {
        let dir_path: Vec<u16> = format!(r"C:\DirGroup_{:02}\Dir_{d:04}", d % 32)
            .encode_utf16()
            .collect();
        let mut name_chars = Vec::with_capacity(25 * 18);
        let mut entries = Vec::with_capacity(25);
        for f in 0..25u32 {
            let name = format!("entry_{d:04}_{f:02}.rs");
            let off = name_chars.len() as u32;
            name_chars.extend(name.encode_utf16());
            let len = name_chars.len() as u32 - off;
            entries.push(PooledSnapshotEntry {
                name_offset: off,
                name_len: len,
                size_bytes: 4096,
                allocated_size_bytes: 4096,
                allocated_size_known: true,
                creation_time: 100,
                last_modified_time: 200,
                attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                is_directory: false,
                volume_row_id: 1,
                file_id_low: u64::from(d) * 32 + u64::from(f),
                parent_id_low: u64::from(d),
                ..PooledSnapshotEntry::default()
            });
        }
        pooled_snap.insert(
            dir_path,
            PooledSnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                entries,
                name_chars,
                ..PooledSnapshotDirectory::default()
            },
        );
    }
    let snap_bytes = serialized_pooled_snapshot_size(&pooled_snap);
    let mut buf = vec![0u8; snap_bytes];
    let mut ser_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        let sz = serialized_pooled_snapshot_size(&pooled_snap);
        assert!(serialize_pooled_snapshot_to(&pooled_snap, &mut buf[..sz]));
        ser_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let ser_med = median(&mut ser_ms);
    println!(
        "BENCH_METRIC track=B name=snapshot_serialize_4096d_102k median_ms={ser_med:.2} bytes={snap_bytes} mb_per_sec={:.1}",
        (snap_bytes as f64 / (1024.0 * 1024.0)) / (ser_med / 1000.0)
    );

    let slice_refs: Vec<(&[u16], &PooledSnapshotDirectory)> =
        pooled_snap.iter().map(|(k, v)| (k.as_slice(), v)).collect();
    let publisher = SnapshotPublisher::new();
    let prefix = format!("FastFilesPerfBench_{}", std::process::id());
    assert!(publisher.start(1, Some(&prefix)));
    let mut pub_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        let mut timings = PublishTimings::default();
        let generation = publisher.publish_pooled_slice(&slice_refs, Some(&mut timings));
        assert!(generation > 0);
        pub_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    publisher.stop();
    println!(
        "BENCH_METRIC track=B name=snapshot_publish_4096d_102k median_ms={:.2} bytes={snap_bytes}",
        median(&mut pub_ms)
    );

    // 4. Degraded directory enumeration on 150 dirs x 25 files = 3,750 files (5 runs)
    let tree_root = tmp.path().join("enum_tree");
    let dirs = create_synthetic_dir_tree(&tree_root, 150, 25);
    let dir_wides: Vec<Vec<u16>> = dirs
        .iter()
        .map(|d| d.to_string_lossy().encode_utf16().collect())
        .collect();
    let mut enum_ms = Vec::with_capacity(5);
    let mut total_seen = 0usize;
    for _ in 0..5 {
        let t = Instant::now();
        let mut count = 0usize;
        for dw in &dir_wides {
            let res = enumerate_directory_degraded(dw);
            count += res.entries.len();
        }
        enum_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        total_seen = count;
    }
    let enum_med = median(&mut enum_ms);
    println!(
        "BENCH_METRIC track=B name=degraded_enumerate_150d_3750f median_ms={enum_med:.2} entries={total_seen} entries_per_sec={:.0}",
        total_seen as f64 / (enum_med / 1000.0)
    );

    assert_eq!(
        IndexedSearchStatus::Completed,
        IndexedSearchStatus::Completed
    );
}

#[test]
#[ignore]
fn bench_b2_replay_delta_matrix_0_1_100_percent() {
    const N: usize = 10_000;
    const TRIALS: usize = 5;

    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("b2_delta.db");
    let cache_path = tmp.path().join("b2_delta.ffidx");
    let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
    let key = VolumeKey::new([0xB2; 16], 0x2026_00B2);

    let make_corpus = |epoch_mod: u64, pct_changed: usize| -> Vec<MftRecordV2> {
        let mut out = Vec::with_capacity(N);
        out.push(make_mft_v2(5, 5, "C:", 0, true));
        for d in 0..50u64 {
            out.push(make_mft_v2(10 + d, 5, &format!("Dir_{d:02}"), 0, true));
        }
        let change_count = (N - 51) * pct_changed / 100;
        for i in 0..(N - 51) {
            let parent = 10 + (i as u64 % 50);
            let changed = i < change_count;
            let name = if changed && pct_changed > 0 {
                format!("doc_{i:05}_e{epoch_mod}.rs")
            } else {
                format!("doc_{i:05}.rs")
            };
            let size = 1024 + (i as u64 % 8192) + if changed { epoch_mod * 16 } else { 0 };
            out.push(make_mft_v2(1000 + i as u64, parent, &name, size, false));
        }
        out
    };

    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    let vol_id = pipe.resolve_volume(&key);
    assert!(pipe.set_volume_available(vol_id, true, 1));
    pipe.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    let base = make_corpus(0, 0);
    assert!(pipe.apply_mft_batch_v2(vol_id, &base));
    assert!(pipe.rebuild_compact_index(Some(&cache_path)));
    assert!(!pipe.compact_refresh_due(1));

    for pct in [0usize, 1, 100] {
        let mut times_ms = Vec::with_capacity(TRIALS);
        let mut last_wal_growth = 0u64;
        let mut compact_invalidations = 0usize;
        for trial in 1..=TRIALS as u64 {
            let batch = make_corpus(trial, pct);
            if pct == 0 {
                // Ensure clean compact baseline before identical repeat.
                assert!(!pipe.compact_refresh_due(1));
            }
            let wal_before = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
            let t0 = Instant::now();
            assert!(pipe.apply_mft_batch_v2(vol_id, &batch));
            times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            let wal_after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
            last_wal_growth = wal_after.saturating_sub(wal_before);
            if pipe.compact_refresh_due(1) {
                compact_invalidations += 1;
                assert!(pipe.rebuild_compact_index(Some(&cache_path)));
            }
        }
        let med = median(&mut times_ms);
        let p95 = percentile(&times_ms, 0.95);
        println!(
            "BENCH_METRIC track=B2 name=replay_{pct}pct_changed_10k median_ms={med:.2} p95_ms={p95:.2} wal_growth_bytes={last_wal_growth} compact_invalidations={compact_invalidations}"
        );
        if pct == 0 {
            assert_eq!(
                compact_invalidations, 0,
                "0% changed replay must cause 0 compact invalidations"
            );
        }
    }

    pipe.close();
}

#[test]
#[ignore]
fn bench_b3_b4_reconciliation_profile() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use ff_engine::index_pipeline::ReconciliationPassOutcome;
    use ff_protocol::records::{K_USN_FIELD_MASK_ALL, UsnDeltaFixedV2, UsnDeltaV2};

    const PER_VOL: usize = 20_000;

    let build_vol_records = |drive: &str, count: usize| -> Vec<MftRecordV2> {
        let mut out = Vec::with_capacity(count);
        out.push(make_mft_v2(5, 5, drive, 0, true));
        for d in 0..40u64 {
            out.push(make_mft_v2(10 + d, 5, &format!("Dir_{d:02}"), 0, true));
        }
        for i in 0..(count - 41) {
            let parent = 10 + (i as u64 % 40);
            let name = format!("recon_item_{i:06}.dat");
            out.push(make_mft_v2(
                1000 + i as u64,
                parent,
                &name,
                4096 + (i as u64 % 2048),
                false,
            ));
        }
        out
    };

    for num_vols in [1usize, 2usize] {
        for delete_pct in [0usize, 1usize, 80usize] {
            let tmp = TempDir::new().expect("tempdir");
            let db_path = tmp.path().join(format!("b3_v{num_vols}_d{delete_pct}.db"));
            let cache_path = tmp
                .path()
                .join(format!("b3_v{num_vols}_d{delete_pct}.ffidx"));
            let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));

            let pipe = Arc::new(IndexPipeline::new());
            assert!(pipe.open(&db_path.to_string_lossy(), None));
            // Tight 64 KiB resident seen-set budget to verify bounded resident memory + spilling.
            pipe.set_reconciliation_seen_budget_bytes(64 * 1024);

            let mut vols = Vec::new();
            for v in 0..num_vols {
                let drive = if v == 0 { "C:" } else { "D:" };
                let key = VolumeKey::new([0xB3 + v as u8; 16], 0x3000 + v as u32);
                let vol_id = pipe.resolve_volume(&key);
                assert!(pipe.set_volume_available(vol_id, true, 1));
                pipe.set_volume_rules(
                    vol_id,
                    VolumeSetting {
                        key: format!("{drive}\\"),
                        enabled: true,
                        rules: Vec::new(),
                    },
                );
                let recs = build_vol_records(drive, PER_VOL);
                assert!(pipe.apply_mft_batch_v2(vol_id, &recs));
                assert!(pipe.mark_scan_complete(vol_id));
                vols.push((vol_id, recs));
            }
            assert!(pipe.rebuild_compact_index(Some(&cache_path)));

            // Begin reconciliation pass on all configured volumes (exercises 1-vol and 2-vol concurrent tracking).
            for (vol_id, recs) in &vols {
                pipe.begin_reconciliation_pass(*vol_id);
                let keep_files = (PER_VOL - 41) * (100 - delete_pct) / 100;
                let keep_end = 41 + keep_files;
                for chunk in recs[..keep_end].chunks(4096) {
                    assert!(pipe.apply_mft_batch_v2(*vol_id, chunk));
                }
            }

            let wal_before = std::fs::metadata(&wal_path).map_or(0, |m| m.len());

            // Spawn competing query + competing writer during finish_reconciliation_pass on vol 0.
            let done = Arc::new(AtomicBool::new(false));
            let q_pipe = Arc::clone(&pipe);
            let q_done = Arc::clone(&done);
            let q_handle = thread::spawn(move || {
                let mut lat_ms = Vec::new();
                let req = IndexedSearchRequest {
                    request_id: 1,
                    scope: 3,
                    sort_field: 0,
                    descending: false,
                    max_results: 20,
                    query: "recon_item_00000".encode_utf16().collect(),
                    scope_path: Vec::new(),
                };
                while !q_done.load(Ordering::Acquire) {
                    let t0 = Instant::now();
                    let _ = q_pipe.search_indexed(&req, None, None);
                    lat_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                    thread::sleep(Duration::from_micros(200));
                }
                lat_ms
            });

            let w_pipe = Arc::clone(&pipe);
            let w_done = Arc::clone(&done);
            let writer_vol = vols[vols.len() - 1].0;
            let w_handle = thread::spawn(move || {
                let mut wait_ms = Vec::new();
                let mut seq = 900_000u64;
                while !w_done.load(Ordering::Acquire) {
                    seq += 1;
                    let name: Vec<u16> = format!("live_writer_{seq}.txt").encode_utf16().collect();
                    let delta = UsnDeltaV2 {
                        fixed: UsnDeltaFixedV2 {
                            usn: seq,
                            file_reference_number: seq,
                            parent_file_reference_number: 10,
                            reason: 0x100,
                            field_mask: K_USN_FIELD_MASK_ALL,
                            size_bytes: 128,
                            file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                            file_name_length_chars: name.len() as u16,
                            ..Default::default()
                        },
                        file_name: name,
                    };
                    let t0 = Instant::now();
                    let _ = w_pipe.apply_usn_batch_v2(writer_vol, &[delta]);
                    wait_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                    thread::sleep(Duration::from_millis(1));
                }
                wait_ms
            });

            let t_finish = Instant::now();
            for (vol_id, _) in &vols {
                assert_eq!(
                    pipe.finish_reconciliation_pass(*vol_id),
                    ReconciliationPassOutcome::Completed
                );
            }
            let finish_ms = t_finish.elapsed().as_secs_f64() * 1000.0;
            done.store(true, Ordering::Release);

            let mut q_lat = q_handle.join().expect("query thread");
            let mut w_lat = w_handle.join().expect("writer thread");
            q_lat.sort_by(f64::total_cmp);
            w_lat.sort_by(f64::total_cmp);
            let q_p95 = percentile(&q_lat, 0.95);
            let w_p95 = percentile(&w_lat, 0.95);
            let wal_after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
            let wal_growth = wal_after.saturating_sub(wal_before);
            let mut max_seen_peak_bytes = 0usize;
            let mut sum_seen_spills = 0u64;
            let mut max_seen_spill_bytes = 0u64;
            let mut max_enum_page_ids = 0usize;
            let mut max_rm_peak_ids = 0usize;
            let mut max_rm_spill_bytes = 0u64;
            let mut max_committed_chunk_ids = 0usize;
            let mut total_lock_ms = 0.0f64;
            let mut max_single_lock_ms = 0.0f64;
            let mut total_removed = 0usize;
            let mut total_seen = 0u64;
            for (vol_id, _) in &vols {
                let d = pipe
                    .last_reconciliation_diagnostics(*vol_id)
                    .expect("reconciliation diagnostics");
                max_seen_peak_bytes = max_seen_peak_bytes.max(d.seen_peak_resident_bytes);
                sum_seen_spills += d.seen_spill_count;
                max_seen_spill_bytes = max_seen_spill_bytes.max(d.seen_peak_spill_bytes);
                max_enum_page_ids = max_enum_page_ids.max(d.enum_peak_page_ids);
                max_rm_peak_ids = max_rm_peak_ids.max(d.removal_peak_resident_ids);
                max_rm_spill_bytes = max_rm_spill_bytes.max(d.removal_peak_spill_bytes);
                max_committed_chunk_ids = max_committed_chunk_ids.max(d.committed_peak_chunk_ids);
                total_lock_ms += d.total_lock_hold_ms;
                max_single_lock_ms = max_single_lock_ms.max(d.max_lock_hold_ms);
                total_removed += d.committed_total_ids;
                total_seen += d.seen_total_inserted;
            }
            let leftover_tmp = std::fs::read_dir(tmp.path())
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| {
                            e.file_name()
                                .to_string_lossy()
                                .starts_with("fastfiles.recon.")
                        })
                        .count()
                })
                .unwrap_or(0);
            assert_eq!(leftover_tmp, 0, "all spill temp files must be cleaned up");
            assert!(max_seen_peak_bytes <= 64 * 1024);
            assert!(max_enum_page_ids <= 4_096);
            assert!(max_rm_peak_ids <= 5_000);
            assert!(max_committed_chunk_ids <= 5_000);

            println!(
                "BENCH_METRIC track=B3 name=recon_v{num_vols}_del{delete_pct}pct finish_ms={finish_ms:.2} total_lock_ms={total_lock_ms:.2} max_lock_ms={max_single_lock_ms:.2} wal_growth_bytes={wal_growth} query_p95_ms={q_p95:.2} writer_p95_ms={w_p95:.2} seen_peak_bytes={max_seen_peak_bytes} seen_spills={sum_seen_spills} seen_spill_bytes={max_seen_spill_bytes} enum_peak_ids={max_enum_page_ids} rm_peak_ids={max_rm_peak_ids} rm_spill_bytes={max_rm_spill_bytes} committed_peak_chunk_ids={max_committed_chunk_ids} total_seen={total_seen} total_removed={total_removed} leftover_tmp={leftover_tmp}"
            );
            pipe.close();
        }
    }

    // B4 visibility & lock-release probe: pause between chunk 0 and chunk 1 (12,000 removals -> 3 chunks).
    {
        let tmp = TempDir::new().expect("tempdir");
        let db_path = tmp.path().join("b4_pause_probe.db");
        let cache_path = tmp.path().join("b4_pause_probe.ffidx");
        let pipe = Arc::new(IndexPipeline::new());
        assert!(pipe.open(&db_path.to_string_lossy(), None));
        let vol_id = pipe.resolve_volume(&VolumeKey::new([0xB4; 16], 0x4000));
        assert!(pipe.set_volume_available(vol_id, true, 1));
        pipe.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        let recs = build_vol_records("C:", 12_050);
        assert!(pipe.apply_mft_batch_v2(vol_id, &recs));
        assert!(pipe.mark_scan_complete(vol_id));
        assert!(pipe.rebuild_compact_index(Some(&cache_path)));

        pipe.begin_reconciliation_pass(vol_id);
        // Keep only root + dirs (41 entries) -> 12,009 removals across 3 chunks (5000, 5000, 2009).
        assert!(pipe.apply_mft_batch_v2(vol_id, &recs[..41]));

        let paused_after_chunk0 = Arc::new(AtomicBool::new(false));
        let release_chunk1 = Arc::new(AtomicBool::new(false));
        let p_flag = Arc::clone(&paused_after_chunk0);
        let r_flag = Arc::clone(&release_chunk1);
        pipe.set_reconciliation_chunk_committed_hook(Some(Arc::new(move |_, chunk_idx, _| {
            if chunk_idx == 0 {
                p_flag.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_millis(250);
                while !r_flag.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        })));

        let finish_pipe = Arc::clone(&pipe);
        let finish_handle = thread::spawn(move || finish_pipe.finish_reconciliation_pass(vol_id));

        let wait_start = Instant::now();
        while !paused_after_chunk0.load(Ordering::Acquire)
            && wait_start.elapsed() < Duration::from_secs(5)
        {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(paused_after_chunk0.load(Ordering::Acquire));

        // Probe compact/live query for an item removed in chunk 0 (`recon_item_000000.dat`, FRN 1000).
        let compact_probe_pipe = Arc::clone(&pipe);
        let compact_probe = thread::spawn(move || {
            let t0 = Instant::now();
            let resp = compact_probe_pipe.search_indexed(
                &IndexedSearchRequest {
                    request_id: 77,
                    scope: 3,
                    sort_field: 0,
                    descending: false,
                    max_results: 10,
                    query: "recon_item_000000.dat".encode_utf16().collect(),
                    scope_path: Vec::new(),
                },
                None,
                None,
            );
            (resp.candidates.len(), t0.elapsed().as_secs_f64() * 1000.0)
        });

        // Probe unrelated foreground writer progress while chunk 1 is paused.
        let writer_probe_pipe = Arc::clone(&pipe);
        let writer_probe = thread::spawn(move || {
            let name: Vec<u16> = "foreground_during_pause.txt".encode_utf16().collect();
            let delta = UsnDeltaV2 {
                fixed: UsnDeltaFixedV2 {
                    usn: 1,
                    file_reference_number: 999_999,
                    parent_file_reference_number: 10,
                    reason: 0x100,
                    field_mask: K_USN_FIELD_MASK_ALL,
                    size_bytes: 64,
                    file_attributes: K_FILE_ATTRIBUTE_ARCHIVE,
                    file_name_length_chars: name.len() as u16,
                    ..Default::default()
                },
                file_name: name,
            };
            let t0 = Instant::now();
            let ok = writer_probe_pipe.apply_usn_batch_v2(vol_id, &[delta]);
            (ok, t0.elapsed().as_secs_f64() * 1000.0)
        });

        // Both probes must complete BEFORE we release chunk 1!
        let (stale_hits_during_pause, query_ms_during_pause) =
            compact_probe.join().expect("compact probe");
        let (writer_ok, writer_ms_during_pause) = writer_probe.join().expect("writer probe");
        release_chunk1.store(true, Ordering::Release);

        let outcome = finish_handle.join().expect("finish handle");
        assert_eq!(outcome, ReconciliationPassOutcome::Completed);
        assert!(writer_ok);
        assert_eq!(stale_hits_during_pause, 0);

        // Concurrent entry inserted during pause MUST survive the sweep.
        let fg_resp = pipe.search_indexed(
            &IndexedSearchRequest {
                request_id: 78,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: 10,
                query: "foreground_during_pause.txt".encode_utf16().collect(),
                scope_path: Vec::new(),
            },
            None,
            None,
        );
        assert_eq!(fg_resp.candidates.len(), 1);

        println!(
            "BENCH_METRIC track=B4 name=paused_chunk_visibility stale_chunk0_hits={stale_hits_during_pause} query_ms={query_ms_during_pause:.2} writer_wait_ms={writer_ms_during_pause:.2}"
        );
        pipe.close();
    }
}

#[test]
#[ignore]
fn bench_m1_m3_cold_search_and_cancel_profile() {
    use ff_engine::index_pipeline::SearchTimings;

    // 1. M1: Cold search with no ASCII prefilter (`*` / `size:>0`) across increasing row counts
    //    and fixed limits 1, 10, 500 on a deep 10-level sibling hierarchy.
    for total_rows in [2_000usize, 10_000, 40_000] {
        let tmp = TempDir::new().expect("tempdir");
        let db_path = tmp.path().join(format!("m1_cold_{total_rows}.db"));
        let pipe = IndexPipeline::new();
        assert!(pipe.open(&db_path.to_string_lossy(), None));
        let vol_id = pipe.resolve_volume(&VolumeKey::new([0xD1; 16], total_rows as u32));
        assert!(pipe.set_volume_available(vol_id, true, 1));
        pipe.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );

        let mut recs = Vec::with_capacity(total_rows + 20);
        recs.push(make_mft_v2(5, 5, "C:", 0, true));
        // Build a 10-level deep directory chain: FRNs 10..20.
        let mut parent = 5u64;
        for depth in 0..10u64 {
            let dir_frn = 10 + depth;
            recs.push(make_mft_v2(
                dir_frn,
                parent,
                &format!("Level_{depth:02}"),
                0,
                true,
            ));
            parent = dir_frn;
        }
        let deep_leaf_dir = parent;
        // All file rows are siblings inside the 10-level deep folder!
        for i in 0..total_rows {
            recs.push(make_mft_v2(
                1_000 + i as u64,
                deep_leaf_dir,
                &format!("sibling_payload_{i:06}_report.txt"),
                1024 + (i as u64 % 4096),
                false,
            ));
        }
        assert!(pipe.apply_mft_batch_v2(vol_id, &recs));
        assert!(pipe.mark_scan_complete(vol_id));
        // Evict to cold so search executes Path 3 (cold durable streaming).
        pipe.unload_volume_from_projection(vol_id);
        assert!(pipe.is_volume_evicted(vol_id));

        for limit in [1u32, 10, 500] {
            let req = IndexedSearchRequest {
                request_id: limit as u64,
                scope: 3,
                sort_field: 0,
                descending: false,
                max_results: limit,
                query: "size:>0".encode_utf16().collect(), // no ASCII prefilter
                scope_path: Vec::new(),
            };
            let mut timings = SearchTimings {
                detailed_diagnostics: true,
                ..Default::default()
            };
            let t0 = Instant::now();
            let resp = pipe.search_indexed(&req, Some(&mut timings), None);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(resp.status, IndexedSearchStatus::Completed);
            assert_eq!(resp.candidates.len(), limit as usize);
            assert!(timings.cold_search_used);
            assert!(timings.peak_cold_live_records <= 512);
            assert!(timings.durable_ancestor_sql_probes <= 20);
            println!(
                "BENCH_METRIC track=M1 name=cold_broad_n{total_rows}_lim{limit} total_ms={elapsed_ms:.2} stream_ms={:.2} cold_rows={} peak_live_recs={} peak_name_bytes={} sql_probes={} cache_hits={} cache_misses={} mat_objs={} name_copies={}",
                timings.store_stream_ms,
                timings.cold_rows_examined,
                timings.peak_cold_live_records,
                timings.peak_cold_live_name_bytes,
                timings.durable_ancestor_sql_probes,
                timings.durable_ancestor_cache_hits,
                timings.durable_ancestor_cache_misses,
                timings.candidate_objects_materialized,
                timings.candidate_name_copies
            );
        }
        pipe.close();
    }

    // 2. M2: Cyclic-parent ancestry stress (20 sibling files under a 2-node parent cycle).
    {
        let tmp = TempDir::new().expect("tempdir");
        let db_path = tmp.path().join("m2_cycle.db");
        let pipe = IndexPipeline::new();
        assert!(pipe.open(&db_path.to_string_lossy(), None));
        let vol_id = pipe.resolve_volume(&VolumeKey::new([0xD2; 16], 0xC1C1));
        assert!(pipe.set_volume_available(vol_id, true, 1));
        pipe.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );
        let mut recs = vec![
            make_mft_v2(5, 5, "C:", 0, true),
            make_mft_v2(10, 5, "ValidDir", 0, true),
            make_mft_v2(11, 10, "valid_file.txt", 100, false),
            // 2-node cycle: 50 <-> 51
            make_mft_v2(50, 51, "CycleA", 0, true),
            make_mft_v2(51, 50, "CycleB", 0, true),
        ];
        for i in 0..20u64 {
            recs.push(make_mft_v2(
                200 + i,
                50,
                &format!("cyclic_child_{i:02}.txt"),
                50,
                false,
            ));
        }
        assert!(pipe.apply_mft_batch_v2(vol_id, &recs));
        pipe.unload_volume_from_projection(vol_id);

        let req = IndexedSearchRequest {
            request_id: 99,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: ".txt".encode_utf16().collect(),
            scope_path: Vec::new(),
        };
        let mut timings = SearchTimings {
            detailed_diagnostics: true,
            ..Default::default()
        };
        let t0 = Instant::now();
        let resp = pipe.search_indexed(&req, Some(&mut timings), None);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        assert_eq!(resp.candidates.len(), 1); // only valid_file.txt resolves; cyclic rows never fabricate paths
        assert!(timings.durable_ancestor_sql_probes <= 6);
        println!(
            "BENCH_METRIC track=M2 name=cold_cyclic_20_hits total_ms={elapsed_ms:.2} cold_rows={} sql_probes={} cache_hits={} valid_hits={}",
            timings.cold_rows_examined,
            timings.durable_ancestor_sql_probes,
            timings.durable_ancestor_cache_hits,
            resp.candidates.len()
        );
        pipe.close();
    }
}

/// Search latency in the window between a committed file change and the next compact rebuild, for a
/// volume whose projection is cold (the normal state after the engine restarts), plus the cost of
/// committing one-file changes.
#[test]
#[ignore]
fn bench_search_after_a_file_change() {
    const N: usize = 200_000;
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("after_change.db");
    let pipe = IndexPipeline::new();
    assert!(pipe.open(&db_path.to_string_lossy(), None));
    let vol_id = pipe.resolve_volume(&VolumeKey::new([0xE1; 16], 0xE1));
    assert!(pipe.set_volume_available(vol_id, true, 1));
    pipe.set_volume_rules(
        vol_id,
        VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: Vec::new(),
        },
    );
    let exts = ["rs", "txt", "dll", "png", "json", "log", "cpp", "md"];
    let mut recs = Vec::with_capacity(N);
    recs.push(make_mft_v2(5, 5, "C:", 0, true));
    for d in 0..4_000u64 {
        let parent = if d < 40 { 5 } else { 10 + d / 8 };
        recs.push(make_mft_v2(
            10 + d,
            parent,
            &format!("Folder_{d:04}"),
            0,
            true,
        ));
    }
    for i in 0..(N as u64 - 4_001) {
        recs.push(make_mft_v2(
            10_000 + i,
            10 + (i * 7919) % 4_000,
            &format!("item_{}_{i:06}.{}", i % 977, exts[i as usize % exts.len()]),
            1024 + (i * 31) % 50_000_000,
            false,
        ));
    }
    let t = Instant::now();
    for chunk in recs.chunks(4096) {
        assert!(pipe.apply_mft_batch_v2(vol_id, chunk));
    }
    println!(
        "BENCH_METRIC track=L name=ingest_200k total_ms={:.0}",
        t.elapsed().as_secs_f64() * 1000.0
    );
    assert!(pipe.mark_scan_complete(vol_id));
    pipe.unload_volume_from_projection(vol_id);
    assert!(pipe.rebuild_compact_index(None));

    let run = |label: &str| {
        for (name, query, scope, scope_path) in [
            ("short_2char", "rs", 3u8, ""),
            ("broad_4char", "item", 3, ""),
            ("literal", "item_12_000989", 3, ""),
            ("ext", "ext:rs", 3, ""),
            ("size", "size:>49mb", 3, ""),
            ("regex", "regex:^item_9[0-9]+_0001", 3, ""),
            ("scoped", "item", 1, r"C:\Folder_0001"),
        ] {
            let req = IndexedSearchRequest {
                request_id: 1,
                scope,
                sort_field: 0,
                descending: false,
                max_results: 500,
                query: query.encode_utf16().collect(),
                scope_path: scope_path.encode_utf16().collect(),
            };
            let mut samples = Vec::new();
            let mut hits = 0;
            for _ in 0..5 {
                let t = Instant::now();
                let resp = pipe.search_indexed(&req, None, None);
                samples.push(t.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(resp.status, IndexedSearchStatus::Completed);
                hits = resp.candidates.len();
            }
            println!(
                "BENCH_METRIC track=L name={label}_{name} median_ms={:.2} hits={hits}",
                median(&mut samples)
            );
        }
    };
    run("fresh");

    // One file at a time, as the folder watcher and an idle journal deliver them.
    let mut commit_ms = Vec::new();
    for i in 0..200u64 {
        let name = format!("item_new_{i:03}.rs");
        let rec = make_mft_v2(900_000 + i, 10 + i % 40, &name, 4096, false);
        let t = Instant::now();
        assert!(pipe.apply_mft_batch_v2(vol_id, &[rec]));
        commit_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=L name=commit_one_file median_ms={:.3}",
        median(&mut commit_ms)
    );
    run("changed");

    // Each commit followed by one search, as when a folder is searched while files are written.
    let mut first_ms = Vec::new();
    for i in 0..9u64 {
        let name = format!("item_late_{i:03}.rs");
        assert!(pipe.apply_mft_batch_v2(vol_id, &[make_mft_v2(950_000 + i, 20, &name, 1, false)]));
        let req = IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 500,
            query: "rs".encode_utf16().collect(),
            scope_path: Vec::new(),
        };
        let t = Instant::now();
        let resp = pipe.search_indexed(&req, None, None);
        first_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
    }
    println!(
        "BENCH_METRIC track=L name=first_search_after_commit median_ms={:.2}",
        median(&mut first_ms)
    );

    // A volume that went away and came back is searched from the store until the next rebuild.
    assert!(pipe.set_volume_available(vol_id, false, 2));
    assert!(pipe.set_volume_available(vol_id, true, 3));
    run("unindexed");
    pipe.close();
}
