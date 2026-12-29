//! Persistent SQLite WAL + FTS5 index store and bounded in-memory projection.

pub mod compact_cache;
pub mod compact_index;
pub mod entry_record;
pub mod flat_children_map;
pub mod flat_hash_map;
mod fold_classification;
pub mod identity;
pub mod name_pool;
pub mod projection;
pub mod read_session;
pub mod reconciliation_seen;
pub mod store;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use rusqlite::Connection;

    use crate::entry_record::{EntryChange, EntryFieldMask, EntryRecord};
    use crate::flat_children_map::FlatChildrenMap;
    use crate::flat_hash_map::FlatHashMap;
    use crate::identity::{EntryKey, FileId, VolumeKey, VolumeRowId};
    use crate::name_pool::NamePool;
    use crate::projection::Projection;
    use crate::read_session::{ReadSessionFaultPoint, StoreReadSessionOptions};
    use crate::store::{
        IntegrityVerdict, K_CURRENT_SCHEMA_VERSION, Store, set_testing_candidate_cap_override,
    };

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

    #[test]
    fn sqlite_compile_options_include_enable_fts5() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        let mut stmt = conn
            .prepare("PRAGMA compile_options;")
            .expect("prepare compile_options");
        let options: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query compile_options")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect compile_options");
        assert!(
            options.iter().any(|opt| opt == "ENABLE_FTS5"),
            "SQLite must be compiled with ENABLE_FTS5, got: {options:?}"
        );
    }

    #[test]
    fn flat_hash_map_tombstones_rehash_and_iteration() {
        let mut map: FlatHashMap<u64, u32> = FlatHashMap::new();
        for i in 1u64..=200 {
            map.insert(i, (i * 10) as u32);
        }
        assert_eq!(map.len(), 200);

        for i in (1u64..=200).step_by(2) {
            assert!(map.remove(&i));
        }
        assert_eq!(map.len(), 100);
        for i in 1u64..=200 {
            let val = map.get(&i).copied();
            if i % 2 == 1 {
                assert_eq!(val, None);
            } else {
                assert_eq!(val, Some((i * 10) as u32));
            }
        }

        for round in 0u64..5 {
            for i in (1000 + round * 100)..(1000 + (round + 1) * 100) {
                map.insert(i, i as u32);
            }
            for i in (1000 + round * 100)..(1000 + (round + 1) * 100) {
                assert!(map.remove(&i));
            }
        }
        assert_eq!(map.len(), 100);

        let mut iterated = 0usize;
        for (&k, &v) in map.iter() {
            assert_eq!(v, (k * 10) as u32);
            iterated += 1;
        }
        assert_eq!(iterated, 100);
    }

    #[test]
    fn flat_children_map_relocation_compaction_and_removal() {
        let mut children = FlatChildrenMap::new();
        let parent_a = EntryKey::new(VolumeRowId(1), FileId::from_ntfs(10));
        let parent_b = EntryKey::new(VolumeRowId(1), FileId::from_ntfs(20));

        for i in 0u32..64 {
            children.insert(parent_a, i * 2);
            children.insert(parent_b, i * 2 + 1);
        }
        assert_eq!(children.get(&parent_a).len(), 64);
        assert_eq!(children.get(&parent_b).len(), 64);
        assert_eq!(children.live_child_link_count(), 128);

        for i in 0u32..64 {
            children.remove(&parent_a, i * 2);
        }
        assert!(children.get(&parent_a).is_empty());
        assert_eq!(children.live_child_link_count(), 64);

        children.shrink_to_fit();
        let slice_b = children.get(&parent_b);
        assert_eq!(slice_b.len(), 64);
        let seen: BTreeSet<u32> = slice_b.iter().copied().collect();
        assert_eq!(seen.len(), 64);
    }

    #[test]
    fn name_pool_deduplication_case_sensitivity_and_shrink_to_fit() {
        let mut pool = NamePool::new();
        let a = pool.intern(&utf16("README.md"));
        let b = pool.intern(&utf16("README.md"));
        let c = pool.intern(&utf16("readme.md"));
        let empty = pool.intern(&[]);
        let unicode = pool.intern(&utf16("café-\u{1F4C4}.txt"));

        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(pool.unique_name_count(), 4);
        assert_eq!(pool.get(a), utf16("README.md"));
        assert_eq!(pool.get(c), utf16("readme.md"));
        assert_eq!(pool.get(empty), &[] as &[u16]);
        assert_eq!(pool.get(unicode), utf16("café-\u{1F4C4}.txt"));

        for i in 0..300 {
            let s = format!(
                "file_{}{}",
                char::from(b'a' + (i % 26) as u8),
                char::from(b'0' + (i / 26) as u8)
            );
            pool.intern(&utf16(&s));
        }
        pool.shrink_to_fit();
        assert_eq!(pool.get(a), utf16("README.md"));
        assert_eq!(pool.get(unicode), utf16("café-\u{1F4C4}.txt"));
        assert_eq!(pool.intern(&utf16("README.md")), a);
    }

    #[test]
    fn projection_partial_upsert_preserves_allocated_state_and_reparents() {
        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        proj.upsert(vol, &make_entry(5, 5, "C:", 0, 0, true, 0x10));
        proj.upsert(vol, &make_entry(10, 5, "DirA", 0, 0, true, 0x10));
        proj.upsert(vol, &make_entry(11, 5, "DirB", 0, 0, true, 0x10));
        proj.upsert(vol, &make_entry(100, 10, "data.bin", 500, 4096, true, 0x20));

        let partial = make_entry(100, 11, "moved.bin", 600, 0, false, 0x20);
        proj.upsert_partial(
            vol,
            &partial,
            EntryFieldMask::PARENT_ID | EntryFieldMask::NAME | EntryFieldMask::SIZE_BYTES,
        );

        let entry = proj
            .find(vol, FileId::from_ntfs(100))
            .expect("entry exists");
        assert_eq!(entry.parent_frn, FileId::from_ntfs(11));
        assert_eq!(entry.size_bytes, 600);
        assert!(entry.allocated_size_known);
        assert_eq!(entry.allocated_size_bytes, 4096);
        assert_eq!(proj.names().get(entry.name_id), utf16("moved.bin"));
        assert!(proj.child_indices(vol, FileId::from_ntfs(10)).is_empty());
        assert_eq!(proj.child_indices(vol, FileId::from_ntfs(11)).len(), 1);

        let path = proj.reconstruct_path(vol, FileId::from_ntfs(100));
        assert!(path.reached_root);
        assert_eq!(path.path, utf16("C:\\DirB\\moved.bin"));
    }

    #[test]
    fn projection_cycle_detection_and_overflow_safe_folder_aggregate() {
        let mut proj = Projection::new();
        let vol = VolumeRowId(1);

        proj.upsert(vol, &make_entry(20, 21, "LoopA", 0, 0, true, 0x10));
        proj.upsert(vol, &make_entry(21, 20, "LoopB", 0, 0, true, 0x10));
        let cycle_path = proj.reconstruct_path(vol, FileId::from_ntfs(20));
        assert!(!cycle_path.reached_root);

        proj.upsert(vol, &make_entry(1, 1, "Root", 0, 0, true, 0x10));
        proj.upsert(vol, &make_entry(2, 1, "Sub", 0, 0, true, 0x10));
        proj.upsert(vol, &make_entry(3, 2, "known.bin", 100, 4096, true, 0x20));
        proj.upsert(vol, &make_entry(4, 2, "unknown.bin", 200, 0, false, 0x20));

        let agg = proj
            .get_folder_aggregate(vol, FileId::from_ntfs(1))
            .expect("root exists");
        assert_eq!(agg.item_count, 3);
        assert_eq!(agg.total_size_bytes, 300);
        assert_eq!(agg.total_allocated_size_bytes, 4096);
        assert_eq!(agg.allocated_bytes_known_count, 2);
        assert_eq!(agg.allocated_bytes_total_count, 3);
        assert!(!agg.complete);

        let near_max = u64::MAX - 10;
        proj.upsert(
            vol,
            &make_entry(50, 1, "huge1.bin", near_max, 4096, true, 0x20),
        );
        proj.upsert(vol, &make_entry(51, 1, "huge2.bin", 100, 4096, true, 0x20));
        let overflow = proj
            .get_folder_aggregate(vol, FileId::from_ntfs(1))
            .expect("root exists");
        assert_eq!(overflow.total_size_bytes, u64::MAX);
        assert!(overflow.truncated_or_overflowed);
        assert!(!overflow.complete);

        assert!(
            proj.get_folder_aggregate(vol, FileId::from_ntfs(9999))
                .is_none()
        );
    }

    #[test]
    fn projection_trigram_charmask_multi_trigram_and_memory_parity() {
        assert_eq!(Projection::compute_ascii_fold_char_mask(&[]), 0);
        assert_eq!(
            Projection::compute_ascii_fold_char_mask(&utf16("AbC09._- ")),
            Projection::compute_ascii_fold_char_mask(&utf16("abc09._- "))
        );
        assert_ne!(
            Projection::compute_ascii_fold_char_mask(&utf16("café")) & (1u64 << 63),
            0
        );

        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        proj.set_bulk_scan_active(true);
        proj.upsert(vol, &make_entry(1, 1, "C:", 0, 0, true, 0x10));
        for i in 0..20u64 {
            let suffix = format!("{i:02}.dat");
            proj.upsert(
                vol,
                &make_entry(
                    10 + i * 3,
                    1,
                    &format!("abc_only_{suffix}"),
                    10,
                    4096,
                    true,
                    0x20,
                ),
            );
            proj.upsert(
                vol,
                &make_entry(
                    11 + i * 3,
                    1,
                    &format!("bcd_only_{suffix}"),
                    10,
                    4096,
                    true,
                    0x20,
                ),
            );
            proj.upsert(
                vol,
                &make_entry(
                    12 + i * 3,
                    1,
                    &format!("xyz_only_{suffix}"),
                    10,
                    4096,
                    true,
                    0x20,
                ),
            );
        }
        proj.upsert(
            vol,
            &make_entry(500, 1, "abcd_hit_1.dat", 10, 4096, true, 0x20),
        );
        proj.upsert(
            vol,
            &make_entry(501, 1, "abcd_hit_2.dat", 10, 4096, true, 0x20),
        );
        proj.upsert(
            vol,
            &make_entry(502, 1, "QuickZip_9.zip", 10, 4096, true, 0x20),
        );
        proj.set_bulk_scan_active(false);

        let abcd_hits = proj
            .filename_candidate_indices(&utf16("abcd"), 5)
            .expect("intersection under cap");
        assert_eq!(abcd_hits.len(), 2);
        assert!(proj.filename_candidate_indices(&utf16("abc"), 5).is_none());

        let short_hits = proj
            .filename_candidate_indices(&utf16("qz"), 0)
            .expect("short 2-char mask query");
        assert!(
            short_hits
                .iter()
                .any(|&slot| proj.entry_at(slot).frn == FileId::from_ntfs(502))
        );

        let breakdown = proj.get_memory_breakdown();
        assert_eq!(
            breakdown.modeled_category_bytes,
            proj.estimated_memory_bytes()
        );
        assert_eq!(breakdown.entry_count, proj.entry_count());
    }

    #[test]
    fn projection_cursor_staleness_and_lru_eviction_reload() {
        let mut store = Store::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("proj.db");
        let open_res = store.open(db_path.to_str().unwrap());
        assert!(open_res.opened);

        let key = VolumeKey::new([7u8; 16], 0x1234_5678);
        let (vol, _) = store.get_or_create_volume(&key).unwrap();
        let mut batch = vec![EntryChange::upsert(make_entry(
            5, 5, "C:", 0, 0, true, 0x10,
        ))];
        for i in 10..210u64 {
            batch.push(EntryChange::upsert(make_entry(
                i,
                5,
                &format!("budget_file_{i:04}.txt"),
                128,
                4096,
                true,
                0x20,
            )));
        }
        assert!(store.apply_batch(vol, &batch));

        let mut proj = Projection::new();
        assert!(proj.rebuild_volume_from_store(&store, vol, batch.len() as u64));
        assert_eq!(proj.entry_count(), 201);

        let mut cursor = proj.begin_entry_cursor();
        assert!(!cursor.stale(&proj));
        assert!(cursor.next(&proj).is_some());
        // Removing an entry increments structural_mutation_counter and invalidates the cursor.
        proj.remove(vol, FileId::from_ntfs(209));
        assert!(cursor.stale(&proj));
        assert!(cursor.next(&proj).is_none());

        // Enforce a tight budget to force LRU eviction, then restore budget and reload.
        assert!(proj.set_maximum_memory_bytes(1024));
        assert!(proj.needs_reload(vol));
        let diag = proj.get_memory_diagnostics();
        assert!(diag.subtree_eviction_count >= 1);

        proj.set_maximum_memory_bytes(0);
        assert!(proj.reload_evicted_volume(&store, vol));
        assert!(!proj.needs_reload(vol));
        assert_eq!(proj.entry_count(), 201);
    }

    #[test]
    fn projection_fold_exceptional_unit_included_as_superset() {
        Projection::set_testing_fold_exceptional_unit(0x017F, true);
        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        proj.upsert(vol, &make_entry(1, 1, "C:", 0, 0, true, 0x10));
        proj.upsert(
            vol,
            &make_entry(2, 1, "\u{017F}tream.txt", 10, 4096, true, 0x20),
        );
        let candidates = proj
            .filename_candidate_indices(&utf16("str"), 0)
            .expect("candidate indices");
        assert!(
            candidates
                .iter()
                .any(|&slot| proj.entry_at(slot).frn == FileId::from_ntfs(2))
        );
        Projection::set_testing_fold_exceptional_unit(0x017F, false);
    }

    #[test]
    fn store_integrity_classification_is_fail_safe() {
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

        for code in [5, 6, 7, 10, 13, 14, 1] {
            assert_eq!(
                Store::classify_integrity_step(code),
                IntegrityVerdict::Inconclusive
            );
        }
    }

    #[test]
    fn store_crud_partial_mask_cycle_safe_aggregate_and_forget() {
        let mut store = Store::new();
        let res = store.open(":memory:");
        assert!(res.opened);
        assert!(!res.integrity_failed);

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

        let found_zero = store.find_entry(vol, FileId::from_ntfs(11)).unwrap();
        assert!(found_zero.allocated_size_known);
        assert_eq!(found_zero.allocated_size_bytes, 0);

        let found_unknown = store.find_entry(vol, FileId::from_ntfs(12)).unwrap();
        assert!(!found_unknown.allocated_size_known);

        let agg = store.get_folder_aggregate(vol, FileId::from_ntfs(10));
        assert_eq!(agg.item_count, 3);
        assert_eq!(agg.total_size_bytes, 4000);
        assert_eq!(agg.total_allocated_size_bytes, 4096);
        assert_eq!(agg.allocated_bytes_known_count, 2);
        assert_eq!(agg.allocated_bytes_total_count, 3);
        assert!(!agg.complete);

        // Cycle in store entries must terminate safely with truncated_or_overflowed = true.
        assert!(store.apply_batch(
            vol,
            &[
                EntryChange::upsert(make_entry(200, 201, "CycA", 0, 0, true, 0x10)),
                EntryChange::upsert(make_entry(201, 200, "CycB", 0, 0, true, 0x10)),
            ]
        ));
        let cyc_agg = store.get_folder_aggregate(vol, FileId::from_ntfs(200));
        assert!(cyc_agg.truncated_or_overflowed);
        assert!(!cyc_agg.complete);

        let mut visited = 0usize;
        assert!(store.for_each_entry_until(vol, |_| {
            visited += 1;
            visited < 2
        }));
        assert_eq!(visited, 2);

        assert!(!store.forget_volume(vol));
        assert_eq!(store.set_volume_available(vol, false, 999), Some(true));
        assert!(store.forget_volume(vol));
        assert_eq!(store.count_entries(vol), 0);
        assert!(store.get_volume_metadata(vol).is_none());
    }

    #[test]
    fn store_migrations_v1_and_v2_and_os_build_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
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
                 INSERT INTO volumes(id, volume_guid, serial_number, scan_cursor) VALUES(1, zeroblob(16), 42, x'0102'); \
                 INSERT INTO volumes(id, volume_guid, serial_number, scan_cursor) VALUES(2, zeroblob(16), 43, x'0102'); \
                 INSERT INTO volumes(id, volume_guid, serial_number, scan_complete) VALUES(3, zeroblob(16), 44, 1); \
                 INSERT INTO entries(volume_id, frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, attributes) \
                 VALUES(1, 5, 0, 5, 0, 'C:', 0, 16), (1, 10, 0, 5, 0, 'QuarterlyReport.pdf', 123, 32), (3, 5, 0, 5, 0, 'D:', 0, 16); \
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
            .unwrap();
        assert!(!rec.allocated_size_known);
        // An incomplete volume with rows may hold stale ones, so its old cursor is not trusted. An
        // empty volume keeps its first-scan checkpoint, and a finished volume stays finished.
        let recovery = |id| {
            let meta = store.get_volume_metadata(VolumeRowId(id)).unwrap();
            (meta.scan_complete, meta.recovery_pending, meta.scan_cursor)
        };
        assert_eq!(recovery(1), (false, true, vec![]));
        assert_eq!(recovery(2), (false, false, vec![1, 2]));
        assert_eq!(recovery(3), (true, false, vec![]));
        assert!(!store.mark_scan_complete(VolumeRowId(1)));
        assert!(store.set_scan_cursor(VolumeRowId(1), &[9]));
        assert!(
            store
                .get_volume_metadata(VolumeRowId(1))
                .unwrap()
                .scan_cursor
                .is_empty()
        );
        assert!(store.complete_reconciliation_metadata(VolumeRowId(1), 7, None));
        assert!(
            !store
                .get_volume_metadata(VolumeRowId(1))
                .unwrap()
                .recovery_pending
        );
        store.close(true);

        // Second open on same OS build hits the cached host_fold_signature path.
        let res2 = store.open(v1_path.to_str().unwrap());
        assert!(res2.opened);
        assert_eq!(res2.timings.prior_schema_version, K_CURRENT_SCHEMA_VERSION);
        assert!(!res2.timings.candidate_index_rebuilt);
        assert!(res2.timings.host_fold_signature_cached);
        store.close(true);

        // Future schema version fails closed untouched.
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
    fn read_session_snapshot_isolation_candidate_admission_and_staged_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("read_session.db");

        let mut store = Store::new();
        assert!(store.open(db_path.to_str().unwrap()).opened);
        let (vol1, _) = store
            .get_or_create_volume(&VolumeKey::new([1u8; 16], 1))
            .unwrap();
        let (vol2, _) = store
            .get_or_create_volume(&VolumeKey::new([2u8; 16], 2))
            .unwrap();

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
        ];
        assert!(store.apply_batch(vol2, &batch2));

        // 1. WAL snapshot isolation: commit after session open is invisible to that session.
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
        let path = pinned.reconstruct_path(vol2, FileId::from_ntfs(10));
        assert!(path.reached_root);
        assert_eq!(path.path, utf16("D:\\shared_prefix_unique.txt"));
        pinned.close();

        // 2. Stage-2 volume-scoped admission: vol1 has 30 "shared" rows (> cap=5),
        // while vol2 has only 1 "shared" row (<= cap=5), so vol2 still uses the candidate route!
        set_testing_candidate_cap_override(5);
        let route_used = Arc::new(AtomicBool::new(false));
        let route_flag = Arc::clone(&route_used);
        let mut session = store
            .open_read_session_with_options(StoreReadSessionOptions {
                fault_injector: None,
                candidate_planner_probe: Some(Box::new(move |used, _| {
                    route_flag.store(used, Ordering::Relaxed);
                })),
                ..Default::default()
            })
            .expect("open probed session");

        let mut names_vol2 = Vec::new();
        assert!(
            session.for_each_entry_with_ascii_name_until(vol2, "shared", |rec| {
                names_vol2.push(String::from_utf16_lossy(&rec.name));
                true
            })
        );
        assert!(route_used.load(Ordering::Relaxed));
        assert_eq!(names_vol2, vec!["shared_prefix_unique.txt".to_owned()]);

        // 3. Atomic staged delivery under CandidateStreamError: mid-stream error triggers
        // canonical fallback with ZERO duplicate deliveries.
        let delivered = Arc::new(AtomicUsize::new(0));
        let mut fault_session = store
            .open_read_session_with_options(StoreReadSessionOptions {
                fault_injector: Some(Box::new(|point| {
                    point == ReadSessionFaultPoint::CandidateStreamError
                })),
                candidate_planner_probe: None,
                ..Default::default()
            })
            .expect("open fault session");
        let mut fallback_hits = Vec::new();
        assert!(
            fault_session.for_each_entry_with_ascii_name_until(vol2, "shared", |rec| {
                delivered.fetch_add(1, Ordering::Relaxed);
                fallback_hits.push(rec.id);
                true
            })
        );
        assert_eq!(fallback_hits, vec![FileId::from_ntfs(10)]);
        assert_eq!(delivered.load(Ordering::Relaxed), 1);

        set_testing_candidate_cap_override(0);

        // Pinned read sessions block RESTART checkpoint with SQLITE_BUSY; once closed, it succeeds.
        assert!(!store.checkpoint_if_needed(0));
        assert!(store.checkpoint_diagnostics().busy_results >= 1);
        session.close();
        fault_session.close();
        assert!(store.checkpoint_if_needed(0));
    }

    #[test]
    fn list_entry_ids_page_into_matches_full_scan_and_uses_pk_order() {
        let mut store = Store::new();
        assert!(store.open(":memory:").opened);
        let (vol, _) = store
            .get_or_create_volume(&VolumeKey::new([0x55; 16], 0x1234))
            .expect("create volume");

        let mut raw_ids = vec![
            FileId::new(5, 0),
            FileId::new(u64::MAX, 0),      // signed -1
            FileId::new(u64::MAX - 10, 5), // signed -11, high 5
            FileId::new(u64::MAX - 10, 1), // signed -11, high 1
            FileId::new(0, 0),
            FileId::new(0, 1),
            FileId::new(0, u64::MAX), // signed 0, high -1
        ];
        for i in 10..260u64 {
            raw_ids.push(FileId::new(i * 3, i % 4));
        }
        let changes: Vec<EntryChange> = raw_ids
            .iter()
            .enumerate()
            .map(|(idx, &id)| {
                let mut rec = make_entry(id.low, 5, &format!("f_{idx}.txt"), 10, 4096, true, 0x20);
                rec.id = id;
                EntryChange::upsert(rec)
            })
            .collect();
        assert!(store.apply_batch(vol, &changes));

        let mut paged = Vec::new();
        let mut page_buf = Vec::new();
        let mut cursor = None;
        let mut pages = 0usize;
        loop {
            let (has_more, ok) = store.list_entry_ids_page_into(vol, cursor, 37, &mut page_buf);
            assert!(ok);
            assert!(page_buf.len() <= 37);
            pages += 1;
            paged.extend_from_slice(&page_buf);
            cursor = page_buf.last().copied();
            if !has_more {
                break;
            }
        }
        assert!(pages >= 7);
        assert_eq!(paged.len(), raw_ids.len());

        // Verify strictly ascending SQLite signed (frn_low, frn_high) order matching full scan.
        let mut expected = raw_ids;
        expected.sort_by_key(|&id| crate::reconciliation_seen::file_id_to_sqlite_key(id));
        assert_eq!(paged, expected);
    }

    #[test]
    fn m1_batch_cursor_snapshot_isolation_revision_check_and_atomic_fallback() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let db_utf8 = tmp
            .path()
            .join("m1_cursor.db")
            .to_string_lossy()
            .into_owned();
        let mut store = Store::new();
        assert!(store.open(&db_utf8).opened);
        let (vol, _) = store
            .get_or_create_volume(&VolumeKey::new([0xD1; 16], 0x9999))
            .expect("create volume");

        let mut changes = vec![EntryChange::upsert(make_entry(
            5, 5, "C:", 0, 0, true, 0x10,
        ))];
        for i in 0..120u64 {
            let name = if i % 3 == 0 {
                format!("alpha_hit_{i:03}.txt")
            } else {
                format!("other_file_{i:03}.bin")
            };
            changes.push(EntryChange::upsert(make_entry(
                100 + i,
                5,
                &name,
                64,
                4096,
                true,
                0x20,
            )));
        }
        assert!(store.apply_batch(vol, &changes));

        // 1. FullScan batched cursor preserves snapshot isolation across concurrent writes
        //    and returns exact ordered rows across bounded batches.
        let mut s1 = store.open_read_session().expect("s1");
        let mut s2 = store.open_read_session().expect("s2");
        assert_ne!(s1.read_revision(), s2.read_revision());
        let mut cursor = s1.open_entry_batch_cursor(vol, None).expect("full cursor");
        let mut batch = Vec::new();
        assert!(s1.next_entry_batch_into(&mut cursor, 17, &mut batch));
        assert_eq!(batch.len(), 17);
        let mut collected = batch.clone();

        // Concurrent write AFTER s1 opened must NOT leak into s1's remaining batches!
        assert!(store.apply_batch(
            vol,
            &[EntryChange::upsert(make_entry(
                9_999,
                5,
                "alpha_late_write.txt",
                64,
                4096,
                true,
                0x20,
            ))]
        ));

        // Snapshot revision mismatch: passing s1's cursor to s2 MUST fail cleanly.
        assert!(!s2.next_entry_batch_into(&mut cursor, 17, &mut batch));
        assert!(s2.failed());

        while !cursor.is_done() {
            assert!(s1.next_entry_batch_into(&mut cursor, 17, &mut batch));
            assert!(batch.len() <= 17);
            collected.extend_from_slice(&batch);
        }
        assert_eq!(collected.len(), 121);
        assert!(collected.iter().all(|r| r.id != FileId::from_ntfs(9_999)));

        // 2. StagedKeys cursor (FTS5 route) delivers exact alpha_hit rows in bounded batches
        //    with zero duplicates.
        let mut s3 = store.open_read_session().expect("s3");
        let mut key_cursor = s3
            .open_entry_batch_cursor(vol, Some("alpha_"))
            .expect("fts cursor");
        assert_eq!(key_cursor.staged_key_count(), 41); // 40 original + 1 late write
        let mut fts_ids = Vec::new();
        while !key_cursor.is_done() {
            assert!(s3.next_entry_batch_into(&mut key_cursor, 11, &mut batch));
            assert!(batch.len() <= 11);
            fts_ids.extend(batch.iter().map(|r| r.id));
        }
        assert_eq!(fts_ids.len(), 41);
        let unique: BTreeSet<FileId> = fts_ids.iter().copied().collect();
        assert_eq!(unique.len(), 41);

        // 3. CandidateStreamError triggers atomic fallback to AsciiLikeScan with ZERO duplicates.
        let mut s_fallback = store
            .open_read_session_with_options(StoreReadSessionOptions {
                fault_injector: Some(Box::new(|p| {
                    p == ReadSessionFaultPoint::CandidateStreamError
                })),
                ..Default::default()
            })
            .expect("fallback session");
        let mut fb_cursor = s_fallback
            .open_entry_batch_cursor(vol, Some("alpha_"))
            .expect("fallback cursor");
        assert_eq!(fb_cursor.staged_key_count(), 0);
        let mut fb_ids = Vec::new();
        while !fb_cursor.is_done() {
            assert!(s_fallback.next_entry_batch_into(&mut fb_cursor, 11, &mut batch));
            fb_ids.extend(batch.iter().map(|r| r.id));
        }
        assert_eq!(fb_ids, fts_ids);

        // 4. Mid-batch fatal Stream fault clears `out`, sets `failed()`, and returns `false`.
        let hits_seen = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits_seen);
        let mut s_stream_err = store
            .open_read_session_with_options(StoreReadSessionOptions {
                fault_injector: Some(Box::new(move |p| {
                    p == ReadSessionFaultPoint::Stream
                        && hits_clone.fetch_add(1, Ordering::Relaxed) >= 20
                })),
                ..Default::default()
            })
            .expect("stream err session");
        let mut err_cursor = s_stream_err
            .open_entry_batch_cursor(vol, None)
            .expect("err cursor");
        assert!(s_stream_err.next_entry_batch_into(&mut err_cursor, 15, &mut batch));
        assert_eq!(batch.len(), 15);
        assert!(!s_stream_err.next_entry_batch_into(&mut err_cursor, 15, &mut batch));
        assert!(batch.is_empty());
        assert!(s_stream_err.failed());

        s1.close();
        s2.close();
        s3.close();
        s_fallback.close();
        s_stream_err.close();
    }
}
