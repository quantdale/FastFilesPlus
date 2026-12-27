//! Black-box acceptance and regression tests for `ff-indexstore`.
//!
//! Covers schema v0..v3 migrations, WAL mode, `ENABLE_FTS5`, fail-safe integrity
//! classification, atomic batch CRUD, `for_each_entry_until`, cycle/depth-guarded
//! `get_folder_aggregate` with `u64::MAX` saturation, `StoreReadSession` snapshot
//! isolation + 2-stage FTS5 trigram admission + exception side-set, and `Projection`
//! containers, LRU eviction, volume eviction, and monotonic `MemoryDiagnostics`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ff_indexstore::entry_record::{EntryChange, EntryFieldMask, EntryRecord};
use ff_indexstore::flat_children_map::FlatChildrenMap;
use ff_indexstore::flat_hash_map::FlatHashMap;
use ff_indexstore::identity::{EntryKey, FileId, VolumeKey, VolumeRowId};
use ff_indexstore::name_pool::NamePool;
use ff_indexstore::projection::Projection;
use ff_indexstore::read_session::{ReadSessionFaultPoint, StoreReadSessionOptions};
use ff_indexstore::store::{
    IntegrityVerdict, K_CURRENT_SCHEMA_VERSION, Store, set_testing_candidate_cap_override,
    set_testing_candidate_global_admission, set_testing_candidate_staged_delivery,
};
use rusqlite::Connection;
use tempfile::tempdir;

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn make_entry(
    frn: u64,
    parent_frn: u64,
    name: &str,
    size_bytes: u64,
    alloc_bytes: u64,
    alloc_known: bool,
    attrs: u32,
) -> EntryRecord {
    EntryRecord {
        id: FileId::from_ntfs(frn),
        parent_id: FileId::from_ntfs(parent_frn),
        name: utf16(name),
        size_bytes,
        allocated_size_bytes: alloc_bytes,
        allocated_size_known: alloc_known,
        creation_time: 100,
        last_modified_time: 200,
        last_access_time: 300,
        attributes: attrs,
    }
}

// ---------------------------------------------------------------------------
// Compile options, WAL mode, schema v0..v3 migrations, integrity classification
// ---------------------------------------------------------------------------

#[test]
fn compile_options_enable_fts5_and_wal_mode_on_disk() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("wal_fts5.db");
    let db_str = db_path.to_str().expect("utf8 path");

    let mut store = Store::new();
    let res = store.open(db_str);
    assert!(res.opened);
    assert!(!res.integrity_failed);
    assert_eq!(res.timings.prior_schema_version, 0);
    assert!(res.timings.candidate_index_rebuilt);
    store.close(true);

    let conn = Connection::open(&db_path).expect("open sqlite");
    let options: Vec<String> = conn
        .prepare("PRAGMA compile_options;")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        options.iter().any(|o| o == "ENABLE_FTS5"),
        "SQLite must include ENABLE_FTS5: {options:?}"
    );

    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let user_ver: i32 = conn
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_ver, K_CURRENT_SCHEMA_VERSION);
}

#[test]
fn schema_migrations_v1_v2_to_v3_and_future_version_rejected() {
    let dir = tempdir().expect("tempdir");

    // V1 database -> migrates to V3, adding allocated_size_bytes (NULL) and FTS5 tables.
    let v1_path = dir.path().join("v1.db");
    {
        let conn = Connection::open(&v1_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE volumes (id INTEGER PRIMARY KEY AUTOINCREMENT, volume_guid BLOB NOT NULL, \
             serial_number INTEGER NOT NULL, available INTEGER NOT NULL DEFAULT 1, \
             last_seen_time INTEGER NOT NULL DEFAULT 0, journal_id INTEGER, \
             resume_usn INTEGER NOT NULL DEFAULT 0, scan_cursor BLOB, \
             scan_complete INTEGER NOT NULL DEFAULT 0, last_reconciliation_time INTEGER NOT NULL DEFAULT 0, \
             UNIQUE(volume_guid, serial_number)); \
             CREATE TABLE entries (volume_id INTEGER NOT NULL REFERENCES volumes(id), \
             frn_low INTEGER NOT NULL, frn_high INTEGER NOT NULL DEFAULT 0, \
             parent_frn_low INTEGER NOT NULL, parent_frn_high INTEGER NOT NULL DEFAULT 0, \
             name TEXT NOT NULL, size_bytes INTEGER NOT NULL DEFAULT 0, \
             creation_time INTEGER NOT NULL DEFAULT 0, last_modified_time INTEGER NOT NULL DEFAULT 0, \
             last_access_time INTEGER NOT NULL DEFAULT 0, attributes INTEGER NOT NULL DEFAULT 0, \
             PRIMARY KEY (volume_id, frn_low, frn_high)) WITHOUT ROWID; \
             INSERT INTO volumes(id, volume_guid, serial_number) VALUES(1, zeroblob(16), 42); \
             INSERT INTO entries(volume_id, frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, attributes) \
             VALUES(1, 5, 0, 5, 0, 'C:', 0, 16), (1, 10, 0, 5, 0, 'QuarterlyReport.pdf', 123, 32); \
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }

    let mut store = Store::new();
    let res1 = store.open(v1_path.to_str().unwrap());
    assert!(res1.opened);
    assert_eq!(res1.timings.prior_schema_version, 1);
    assert!(res1.timings.candidate_index_rebuilt);
    let rec = store
        .find_entry(VolumeRowId(1), FileId::from_ntfs(10))
        .expect("v1 entry migrated");
    assert!(!rec.allocated_size_known);
    assert_eq!(rec.size_bytes, 123);
    store.close(true);

    // Re-open on same OS build uses cached host_fold_signature without rebuild.
    let res1_reopen = store.open(v1_path.to_str().unwrap());
    assert!(res1_reopen.opened);
    assert_eq!(
        res1_reopen.timings.prior_schema_version,
        K_CURRENT_SCHEMA_VERSION
    );
    assert!(!res1_reopen.timings.candidate_index_rebuilt);
    assert!(res1_reopen.timings.host_fold_signature_cached);
    store.close(true);

    // V2 database -> migrates to V3 preserving allocated_size_bytes.
    let v2_path = dir.path().join("v2.db");
    {
        let conn = Connection::open(&v2_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE volumes (id INTEGER PRIMARY KEY AUTOINCREMENT, volume_guid BLOB NOT NULL, \
             serial_number INTEGER NOT NULL, available INTEGER NOT NULL DEFAULT 1, \
             last_seen_time INTEGER NOT NULL DEFAULT 0, journal_id INTEGER, \
             resume_usn INTEGER NOT NULL DEFAULT 0, scan_cursor BLOB, \
             scan_complete INTEGER NOT NULL DEFAULT 0, last_reconciliation_time INTEGER NOT NULL DEFAULT 0, \
             UNIQUE(volume_guid, serial_number)); \
             CREATE TABLE entries (volume_id INTEGER NOT NULL REFERENCES volumes(id), \
             frn_low INTEGER NOT NULL, frn_high INTEGER NOT NULL DEFAULT 0, \
             parent_frn_low INTEGER NOT NULL, parent_frn_high INTEGER NOT NULL DEFAULT 0, \
             name TEXT NOT NULL, size_bytes INTEGER NOT NULL DEFAULT 0, \
             allocated_size_bytes INTEGER, \
             creation_time INTEGER NOT NULL DEFAULT 0, last_modified_time INTEGER NOT NULL DEFAULT 0, \
             last_access_time INTEGER NOT NULL DEFAULT 0, attributes INTEGER NOT NULL DEFAULT 0, \
             PRIMARY KEY (volume_id, frn_low, frn_high)) WITHOUT ROWID; \
             INSERT INTO volumes(id, volume_guid, serial_number) VALUES(1, zeroblob(16), 99); \
             INSERT INTO entries(volume_id, frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, allocated_size_bytes, attributes) \
             VALUES(1, 5, 0, 5, 0, 'D:', 0, 0, 16), (1, 11, 0, 5, 0, 'V2Entry.bin', 500, 4096, 32); \
             PRAGMA user_version = 2;",
        )
        .unwrap();
    }
    let res2 = store.open(v2_path.to_str().unwrap());
    assert!(res2.opened);
    assert_eq!(res2.timings.prior_schema_version, 2);
    assert!(res2.timings.candidate_index_rebuilt);
    let rec2 = store
        .find_entry(VolumeRowId(1), FileId::from_ntfs(11))
        .expect("v2 entry migrated");
    assert!(rec2.allocated_size_known);
    assert_eq!(rec2.allocated_size_bytes, 4096);
    store.close(true);

    // Future schema version (> 3) fails closed without wiping or modifying.
    let future_path = dir.path().join("future.db");
    {
        let conn = Connection::open(&future_path).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    let res_future = store.open(future_path.to_str().unwrap());
    assert!(!res_future.opened);
    assert!(!res_future.integrity_failed);
}

#[test]
fn integrity_classification_corrupt_notadb_vs_transient_errors() {
    // SQLITE_CORRUPT (11) including extended codes and SQLITE_NOTADB (26) -> Corrupt.
    assert_eq!(
        Store::classify_integrity_step(11),
        IntegrityVerdict::Corrupt
    );
    assert_eq!(
        Store::classify_integrity_step(11 | (1 << 8)),
        IntegrityVerdict::Corrupt
    );
    assert_eq!(
        Store::classify_integrity_step(26),
        IntegrityVerdict::Corrupt
    );
    assert_eq!(
        Store::classify_integrity_step(26 | (2 << 8)),
        IntegrityVerdict::Corrupt
    );

    // SQLITE_BUSY (5), SQLITE_LOCKED (6), SQLITE_NOMEM (7), SQLITE_IOERR (10) -> Inconclusive.
    for code in [1, 5, 5 | (1 << 8), 6, 7, 10, 10 | (4 << 8), 13, 14] {
        assert_eq!(
            Store::classify_integrity_step(code),
            IntegrityVerdict::Inconclusive,
            "code {code} must not classify as Corrupt"
        );
    }

    // Corrupt non-SQLite file opened via Store::open sets integrity_failed = true.
    let dir = tempdir().expect("tempdir");
    let bad_path = dir.path().join("garbage.db");
    std::fs::write(&bad_path, b"not a sqlite database header at all!").unwrap();
    let mut store = Store::new();
    let res = store.open(bad_path.to_str().unwrap());
    assert!(!res.opened);
    assert!(res.integrity_failed);
}

// ---------------------------------------------------------------------------
// Atomic batch CRUD, for_each_entry_until, deep/cyclic/saturating aggregates
// ---------------------------------------------------------------------------

#[test]
fn atomic_batch_crud_partial_masks_and_for_each_entry_until() {
    let mut store = Store::new();
    assert!(store.open(":memory:").opened);

    let key = VolumeKey::new(
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        0xAABB_CCDD,
    );
    let (vol, created) = store.get_or_create_volume(&key).unwrap();
    assert!(created);
    let (vol_again, created_again) = store.get_or_create_volume(&key).unwrap();
    assert_eq!(vol_again, vol);
    assert!(!created_again);

    let initial = vec![
        EntryChange::upsert(make_entry(5, 5, "C:", 0, 0, true, 0x10)),
        EntryChange::upsert(make_entry(10, 5, "Docs", 0, 0, true, 0x10)),
        EntryChange::upsert(make_entry(11, 10, "zero_known.txt", 0, 0, true, 0x20)),
        EntryChange::upsert(make_entry(12, 10, "alloc_unknown.txt", 500, 0, false, 0x20)),
        EntryChange::upsert(make_entry(13, 10, "big.bin", 3000, 4096, true, 0x20)),
    ];
    assert!(store.apply_batch(vol, &initial));
    assert_eq!(store.count_entries(vol), 5);

    // Partial update omits ALLOCATED_SIZE_BYTES -> preserves 4096 & known=true.
    let size_update = make_entry(13, 10, "big.bin", 3500, 0, false, 0x20);
    assert!(store.apply_batch(
        vol,
        &[EntryChange::upsert_partial(
            size_update,
            EntryFieldMask::SIZE_BYTES
        )]
    ));
    let found_big = store.find_entry(vol, FileId::from_ntfs(13)).unwrap();
    assert_eq!(found_big.size_bytes, 3500);
    assert!(found_big.allocated_size_known);
    assert_eq!(found_big.allocated_size_bytes, 4096);

    // NULL vs 0 distinction.
    let found_zero = store.find_entry(vol, FileId::from_ntfs(11)).unwrap();
    assert!(found_zero.allocated_size_known);
    assert_eq!(found_zero.allocated_size_bytes, 0);
    assert!(
        !store
            .find_entry(vol, FileId::from_ntfs(12))
            .unwrap()
            .allocated_size_known
    );

    // Atomic batch delete + upsert in same batch.
    assert!(store.apply_batch(
        vol,
        &[
            EntryChange::remove(FileId::from_ntfs(11)),
            EntryChange::upsert(make_entry(14, 10, "added.txt", 42, 4096, true, 0x20)),
        ]
    ));
    assert!(store.find_entry(vol, FileId::from_ntfs(11)).is_none());
    assert!(store.find_entry(vol, FileId::from_ntfs(14)).is_some());
    assert_eq!(store.count_entries(vol), 5);

    // for_each_entry_until stops cleanly when predicate returns false and returns true.
    let mut visited = 0usize;
    assert!(store.for_each_entry_until(vol, |_| {
        visited += 1;
        visited < 2
    }));
    assert_eq!(visited, 2);

    // ForgetVolume refuses available volume, succeeds once unavailable.
    assert!(!store.forget_volume(vol));
    assert_eq!(store.set_volume_available(vol, false, 999), Some(true));
    assert!(store.forget_volume(vol));
    assert_eq!(store.count_entries(vol), 0);
    assert!(store.get_volume_metadata(vol).is_none());
}

#[test]
fn folder_aggregate_deep_depth_guard_cyclic_graphs_and_saturating_sums() {
    let mut store = Store::new();
    assert!(store.open(":memory:").opened);
    let (vol, _) = store
        .get_or_create_volume(&VolumeKey::new([9u8; 16], 77))
        .unwrap();

    // 1. Cycle: 200 -> 201 -> 200 must terminate without infinite loop and flag truncated_or_overflowed.
    assert!(store.apply_batch(
        vol,
        &[
            EntryChange::upsert(make_entry(200, 201, "CycA", 10, 4096, true, 0x10)),
            EntryChange::upsert(make_entry(201, 200, "CycB", 20, 4096, true, 0x10)),
        ]
    ));
    let cyc = store.get_folder_aggregate(vol, FileId::from_ntfs(200));
    assert!(cyc.truncated_or_overflowed);
    assert!(!cyc.complete);
    assert_eq!(cyc.item_count, 1);

    // 2. Deep parent chain (> 4096) hits depth <= 4096 guard cleanly.
    let mut deep_batch = Vec::with_capacity(4105);
    deep_batch.push(EntryChange::upsert(make_entry(
        1000, 1000, "DeepRoot", 0, 0, true, 0x10,
    )));
    for d in 1u64..=4102 {
        deep_batch.push(EntryChange::upsert(make_entry(
            1000 + d,
            1000 + d - 1,
            "d",
            1,
            1,
            true,
            0x10,
        )));
    }
    assert!(store.apply_batch(vol, &deep_batch));
    let deep_agg = store.get_folder_aggregate(vol, FileId::from_ntfs(1000));
    assert!(deep_agg.truncated_or_overflowed);
    assert!(!deep_agg.complete);
    assert!(deep_agg.item_count <= 4096);

    // 3. Overflowing sizes saturate to u64::MAX in both Store and Projection.
    let near_max = u64::MAX - 10;
    assert!(store.apply_batch(
        vol,
        &[
            EntryChange::upsert(make_entry(5000, 5000, "BigRoot", 0, 0, true, 0x10)),
            EntryChange::upsert(make_entry(
                5001,
                5000,
                "huge1.bin",
                near_max,
                near_max,
                true,
                0x20
            )),
            EntryChange::upsert(make_entry(5002, 5000, "huge2.bin", 100, 100, true, 0x20)),
        ]
    ));
    let store_ov = store.get_folder_aggregate(vol, FileId::from_ntfs(5000));
    assert_eq!(store_ov.total_size_bytes, u64::MAX);
    assert_eq!(store_ov.total_allocated_size_bytes, u64::MAX);
    assert!(store_ov.truncated_or_overflowed);
    assert!(!store_ov.complete);

    let mut proj = Projection::new();
    proj.upsert(vol, &make_entry(5000, 5000, "BigRoot", 0, 0, true, 0x10));
    proj.upsert(
        vol,
        &make_entry(5001, 5000, "huge1.bin", near_max, near_max, true, 0x20),
    );
    proj.upsert(
        vol,
        &make_entry(5002, 5000, "huge2.bin", 100, 100, true, 0x20),
    );
    let proj_ov = proj
        .get_folder_aggregate(vol, FileId::from_ntfs(5000))
        .unwrap();
    assert_eq!(proj_ov.total_size_bytes, u64::MAX);
    assert_eq!(proj_ov.total_allocated_size_bytes, u64::MAX);
    assert!(proj_ov.truncated_or_overflowed);
    assert!(!proj_ov.complete);
}

// ---------------------------------------------------------------------------
// StoreReadSession snapshot isolation, 2-stage FTS5 admission & exception side-set
// ---------------------------------------------------------------------------

#[test]
fn read_session_snapshot_isolation_two_stage_admission_and_exception_sideset() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("read_session_accept.db");

    let mut store = Store::new();
    assert!(store.open(db_path.to_str().unwrap()).opened);
    let (vol1, _) = store
        .get_or_create_volume(&VolumeKey::new([1u8; 16], 1))
        .unwrap();
    let (vol2, _) = store
        .get_or_create_volume(&VolumeKey::new([2u8; 16], 2))
        .unwrap();

    // Populate vol1 with 30 "shared" entries, vol2 with 1 "shared" entry + 1 non-ASCII exception entry.
    let mut batch1 = vec![EntryChange::upsert(make_entry(
        5, 5, "C:", 0, 0, true, 0x10,
    ))];
    for i in 10..40u64 {
        batch1.push(EntryChange::upsert(make_entry(
            i,
            5,
            &format!("shared_prefix_{i:02}.log"),
            100,
            4096,
            true,
            0x20,
        )));
    }
    assert!(store.apply_batch(vol1, &batch1));

    let batch2 = vec![
        EntryChange::upsert(make_entry(5, 5, "D:", 0, 0, true, 0x10)),
        EntryChange::upsert(make_entry(
            10,
            5,
            "shared_prefix_unique.txt",
            42,
            4096,
            true,
            0x20,
        )),
        // Surrogate-pair filename unconditionally enters `entry_name_exceptions` side-set.
        EntryChange::upsert(make_entry(
            11,
            5,
            "\u{1F4C4}_notes.txt",
            77,
            4096,
            true,
            0x20,
        )),
    ];
    assert!(store.apply_batch(vol2, &batch2));

    // Also verify `set_testing_fold_exceptional_unit` routes `\u{017F}` into the Projection side-set.
    Projection::set_testing_fold_exceptional_unit(0x017F, true);
    let mut exc_proj = Projection::new();
    exc_proj.upsert(vol2, &make_entry(5, 5, "D:", 0, 0, true, 0x10));
    exc_proj.upsert(
        vol2,
        &make_entry(12, 5, "\u{017F}tream.txt", 10, 4096, true, 0x20),
    );
    let exc_hits = exc_proj
        .filename_candidate_indices(&utf16("str"), 0)
        .expect("exception side-set candidates");
    assert!(
        exc_hits
            .iter()
            .any(|&slot| exc_proj.entry_at(slot).frn == FileId::from_ntfs(12))
    );
    Projection::set_testing_fold_exceptional_unit(0x017F, false);

    // 1. WAL snapshot isolation: writes committed after open_read_session are invisible.
    let mut pinned = store.open_read_session().expect("open read session");
    assert!(store.apply_batch(
        vol2,
        &[EntryChange::upsert(make_entry(
            99,
            5,
            "after_snapshot.txt",
            1,
            4096,
            true,
            0x20
        ))]
    ));
    assert!(pinned.find_entry(vol2, FileId::from_ntfs(99)).is_none());
    let reconstructed = pinned.reconstruct_path(vol2, FileId::from_ntfs(10));
    assert!(reconstructed.reached_root);
    assert_eq!(reconstructed.path, utf16("D:\\shared_prefix_unique.txt"));
    pinned.close();

    // 2. Global admission alone vs 2-stage volume-scoped admission (cap = 5).
    set_testing_candidate_cap_override(5);
    set_testing_candidate_staged_delivery(true);

    // With global-only admission, vol1's 30 rows exceed cap=5 and force fallback.
    set_testing_candidate_global_admission(true);
    let global_used = Arc::new(AtomicBool::new(true));
    let global_flag = Arc::clone(&global_used);
    let mut s_global = store
        .open_read_session_with_options(StoreReadSessionOptions {
            fault_injector: None,
            candidate_planner_probe: Some(Box::new(move |used, _| {
                global_flag.store(used, Ordering::Relaxed);
            })),
            ..Default::default()
        })
        .unwrap();
    let mut hits = Vec::new();
    assert!(
        s_global.for_each_entry_with_ascii_name_until(vol2, "shared", |rec| {
            hits.push(rec.id);
            true
        })
    );
    assert!(!global_used.load(Ordering::Relaxed));
    assert!(hits.contains(&FileId::from_ntfs(10)));
    s_global.close();

    // With 2-stage volume-scoped CROSS JOIN admission, vol2 has only 2 candidate rows
    // (1 trigram + 1 exception <= cap=5), so Stage 2 admits the candidate route!
    set_testing_candidate_global_admission(false);
    let stage2_used = Arc::new(AtomicBool::new(false));
    let stage2_flag = Arc::clone(&stage2_used);
    let mut s_stage2 = store
        .open_read_session_with_options(StoreReadSessionOptions {
            fault_injector: None,
            candidate_planner_probe: Some(Box::new(move |used, _| {
                stage2_flag.store(used, Ordering::Relaxed);
            })),
            ..Default::default()
        })
        .unwrap();
    let mut stage2_ids = BTreeSet::new();
    assert!(
        s_stage2.for_each_entry_with_ascii_name_until(vol2, "shared", |rec| {
            stage2_ids.insert(rec.id);
            true
        })
    );
    assert!(stage2_used.load(Ordering::Relaxed));
    assert!(stage2_ids.contains(&FileId::from_ntfs(10)));
    // Exception side-set entry ("\u{1F4C4}_notes.txt") is also emitted as conservative superset.
    assert!(stage2_ids.contains(&FileId::from_ntfs(11)));
    s_stage2.close();

    // 3. Staged delivery fallback under CandidateStreamError: zero duplicates.
    let delivered = Arc::new(AtomicUsize::new(0));
    let mut fault_session = store
        .open_read_session_with_options(StoreReadSessionOptions {
            fault_injector: Some(Box::new(|point| {
                point == ReadSessionFaultPoint::CandidateStreamError
            })),
            candidate_planner_probe: None,
            ..Default::default()
        })
        .unwrap();
    let mut fallback_ids = Vec::new();
    assert!(
        fault_session.for_each_entry_with_ascii_name_until(vol2, "shared", |rec| {
            delivered.fetch_add(1, Ordering::Relaxed);
            fallback_ids.push(rec.id);
            true
        })
    );
    assert!(fallback_ids.contains(&FileId::from_ntfs(10)));
    assert_eq!(
        delivered.load(Ordering::Relaxed),
        fallback_ids.len(),
        "fallback must not duplicate staged deliveries"
    );
    fault_session.close();

    set_testing_candidate_cap_override(0);
}

// ---------------------------------------------------------------------------
// Projection containers, NamePool, LRU/volume eviction & MemoryDiagnostics
// ---------------------------------------------------------------------------

#[test]
fn projection_containers_eviction_and_monotonic_memory_diagnostics() {
    // FlatHashMap tombstones + compaction rehash
    let mut map: FlatHashMap<u64, u32> = FlatHashMap::new();
    for i in 1u64..=200 {
        map.insert(i, (i * 10) as u32);
    }
    for i in (1u64..=200).step_by(2) {
        assert!(map.remove(&i));
    }
    assert_eq!(map.len(), 100);
    for round in 0u64..4 {
        for i in (1000 + round * 100)..(1000 + (round + 1) * 100) {
            map.insert(i, i as u32);
        }
        for i in (1000 + round * 100)..(1000 + (round + 1) * 100) {
            assert!(map.remove(&i));
        }
    }
    assert_eq!(map.len(), 100);
    for (&k, &v) in map.iter() {
        assert_eq!(v, (k * 10) as u32);
    }

    // FlatChildrenMap relocation & ShrinkToFit
    let mut children = FlatChildrenMap::new();
    let pa = EntryKey::new(VolumeRowId(1), FileId::from_ntfs(10));
    let pb = EntryKey::new(VolumeRowId(1), FileId::from_ntfs(20));
    for i in 0u32..64 {
        children.insert(pa, i * 2);
        children.insert(pb, i * 2 + 1);
    }
    for i in 0u32..64 {
        children.remove(&pa, i * 2);
    }
    assert!(children.get(&pa).is_empty());
    children.shrink_to_fit();
    assert_eq!(children.get(&pb).len(), 64);

    // NamePool interning & ShrinkToFit
    let mut pool = NamePool::new();
    let a = pool.intern(&utf16("README.md"));
    let b = pool.intern(&utf16("README.md"));
    let c = pool.intern(&utf16("readme.md"));
    assert_eq!(a, b);
    assert_ne!(a, c);
    for i in 0..256u32 {
        pool.intern(&utf16(&format!("n_{i:03}.txt")));
    }
    pool.shrink_to_fit();
    assert_eq!(pool.get(a), utf16("README.md"));
    assert_eq!(pool.intern(&utf16("README.md")), a);

    // Projection LRU eviction + evict_volume + monotonic MemoryDiagnostics
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("proj_evict.db");
    let mut store = Store::new();
    assert!(store.open(db_path.to_str().unwrap()).opened);
    let (v1, _) = store
        .get_or_create_volume(&VolumeKey::new([3u8; 16], 3))
        .unwrap();
    let (v2, _) = store
        .get_or_create_volume(&VolumeKey::new([4u8; 16], 4))
        .unwrap();

    let mut b1 = vec![EntryChange::upsert(make_entry(
        5, 5, "C:", 0, 0, true, 0x10,
    ))];
    for i in 10..210u64 {
        b1.push(EntryChange::upsert(make_entry(
            i,
            5,
            &format!("v1_file_{i:04}.txt"),
            100,
            4096,
            true,
            0x20,
        )));
    }
    assert!(store.apply_batch(v1, &b1));
    assert!(store.apply_batch(
        v2,
        &[
            EntryChange::upsert(make_entry(5, 5, "D:", 0, 0, true, 0x10)),
            EntryChange::upsert(make_entry(10, 5, "v2_keep.txt", 10, 4096, true, 0x20)),
        ]
    ));

    let mut proj = Projection::new();
    assert!(proj.rebuild_volume_from_store(&store, v1, b1.len() as u64));
    assert!(proj.rebuild_volume_from_store(&store, v2, 2));

    let d0 = proj.get_memory_diagnostics();
    assert_eq!(d0.subtree_eviction_count, 0);
    assert_eq!(d0.cold_reload_count, 0);

    // Explicit volume eviction marks v1 cold while keeping v2 resident.
    proj.evict_volume(v1);
    assert!(proj.needs_reload(v1));
    assert!(!proj.needs_reload(v2));
    let d1 = proj.get_memory_diagnostics();
    assert!(d1.subtree_eviction_count > d0.subtree_eviction_count);

    // Reload v1 and then trigger LRU eviction via memory budget.
    assert!(proj.reload_evicted_volume(&store, v1));
    assert!(!proj.needs_reload(v1));
    let d2 = proj.get_memory_diagnostics();
    assert!(d2.cold_reload_count > d1.cold_reload_count);

    assert!(proj.set_maximum_memory_bytes(1024));
    let d3 = proj.get_memory_diagnostics();
    assert!(d3.subtree_eviction_count > d2.subtree_eviction_count);
    assert_eq!(
        proj.get_memory_breakdown().modeled_category_bytes,
        proj.estimated_memory_bytes()
    );
}
