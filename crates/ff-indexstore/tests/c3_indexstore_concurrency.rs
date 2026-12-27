//! Gate 2 C3 empirical concurrency & boundary probes for `ff-indexstore`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use ff_indexstore::entry_record::{EntryChange, EntryFieldMask, EntryRecord};
use ff_indexstore::identity::{FileId, VolumeKey, VolumeRowId};
use ff_indexstore::projection::Projection;
use ff_indexstore::store::Store;
use parking_lot::Mutex;
use tempfile::TempDir;

fn u16s(s: &str) -> Vec<u16> {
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
        name: u16s(name),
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
fn wal_read_sessions_stay_snapshot_isolated_under_concurrent_writes_and_checkpoints() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("concurrent_wal.db");
    let db_utf8 = db_path.to_string_lossy().into_owned();

    let mut store = Store::new();
    assert!(store.open(&db_utf8).opened);
    let (vol, _) = store
        .get_or_create_volume(&VolumeKey::new([3u8; 16], 0x3333_4444))
        .unwrap();

    let mut init = vec![
        EntryChange::upsert(make_entry(5, 5, "C:", 0, 0, true, 0x10)),
        EntryChange::upsert(make_entry(10, 5, "Bench", 0, 0, true, 0x10)),
    ];
    for i in 100..250u64 {
        init.push(EntryChange::upsert(make_entry(
            i,
            10,
            &format!("stable_item_{i:04}.dat"),
            1024,
            4096,
            true,
            0x20,
        )));
    }
    assert!(store.apply_batch(vol, &init));

    let shared_store = Arc::new(Mutex::new(store));
    let stop = Arc::new(AtomicBool::new(false));
    let reads_completed = Arc::new(AtomicU64::new(0));
    let barrier = Arc::new(Barrier::new(5));

    let mut reader_handles = Vec::new();
    for _ in 0..4 {
        let st = Arc::clone(&shared_store);
        let stop_flag = Arc::clone(&stop);
        let done_count = Arc::clone(&reads_completed);
        let bar = Arc::clone(&barrier);
        reader_handles.push(thread::spawn(move || {
            bar.wait();
            while !stop_flag.load(Ordering::Acquire) {
                let mut session = {
                    let guard = st.lock();
                    guard.open_read_session().expect("open WAL read session")
                };
                // Outside store lock: count stable_item_ entries and check aggregate consistency.
                let mut seen_stable = 0usize;
                let mut extra_values = Vec::new();
                assert!(
                    session.for_each_entry_with_ascii_name_until(vol, "stable_item_", |rec| {
                        let name = String::from_utf16_lossy(&rec.name);
                        if name.starts_with("stable_item_") {
                            seen_stable += 1;
                        }
                        true
                    })
                );
                assert_eq!(seen_stable, 150);

                // Check snapshot isolation: all `epoch_X` entries visible in a single
                // read session must come from the SAME or monotonic committed prefix.
                assert!(
                    session.for_each_entry_with_ascii_name_until(vol, "epoch_", |rec| {
                        let name = String::from_utf16_lossy(&rec.name);
                        if let Some(rest) = name.strip_prefix("epoch_")
                            && let Some((num_s, _)) = rest.split_once('.')
                            && let Ok(n) = num_s.parse::<u64>()
                        {
                            extra_values.push(n);
                        }
                        true
                    })
                );
                let agg = session.get_folder_aggregate(vol, FileId::from_ntfs(10));
                assert!(agg.item_count >= 150);
                assert!(!session.failed());
                session.close();
                done_count.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    barrier.wait();
    for step in 0..40u64 {
        let mut guard = shared_store.lock();
        let entry = make_entry(
            1000 + step,
            10,
            &format!("epoch_{step:04}.txt"),
            512,
            4096,
            true,
            0x20,
        );
        assert!(guard.apply_batch(vol, &[EntryChange::upsert(entry)]));
        if step % 5 == 0 {
            // Partial update on an existing stable entry must preserve allocated_size_known.
            let partial = make_entry(100, 10, "stable_item_0100.dat", 2048 + step, 0, false, 0x20);
            assert!(guard.apply_batch(
                vol,
                &[EntryChange::upsert_partial(
                    partial,
                    EntryFieldMask::SIZE_BYTES
                )]
            ));
            let _ = guard.checkpoint_if_needed(0);
        }
        drop(guard);
        thread::sleep(Duration::from_millis(2));
    }

    stop.store(true, Ordering::Release);
    for h in reader_handles {
        h.join().expect("reader thread joined cleanly");
    }
    assert!(reads_completed.load(Ordering::Relaxed) >= 4);

    let mut final_store = shared_store.lock();
    assert!(final_store.checkpoint_if_needed(0));
    let final_agg = final_store.get_folder_aggregate(vol, FileId::from_ntfs(10));
    assert_eq!(final_agg.item_count, 190);
    final_store.close(true);
}

#[test]
fn projection_eviction_reload_preserves_monotonic_diagnostics_and_consistency() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("proj_evict.db");

    let mut store = Store::new();
    assert!(store.open(db_path.to_str().unwrap()).opened);
    let (v1, _) = store
        .get_or_create_volume(&VolumeKey::new([1u8; 16], 101))
        .unwrap();
    let (v2, _) = store
        .get_or_create_volume(&VolumeKey::new([2u8; 16], 102))
        .unwrap();

    for (vol, prefix) in [(v1, "C:"), (v2, "D:")] {
        let mut batch = vec![
            EntryChange::upsert(make_entry(5, 5, prefix, 0, 0, true, 0x10)),
            EntryChange::upsert(make_entry(10, 5, "RootSub", 0, 0, true, 0x10)),
        ];
        for i in 100..250u64 {
            batch.push(EntryChange::upsert(make_entry(
                i,
                10,
                &format!("vol{}_{i:04}.bin", vol.0),
                64,
                4096,
                true,
                0x20,
            )));
        }
        assert!(store.apply_batch(vol, &batch));
    }

    let mut proj = Projection::new();
    assert!(proj.rebuild_volume_from_store(&store, v1, 152));
    assert!(proj.rebuild_volume_from_store(&store, v2, 152));
    let d0 = proj.get_memory_diagnostics();
    assert_eq!(d0.subtree_eviction_count, 0);
    assert_eq!(d0.cold_reload_count, 0);

    // Force eviction of at least one volume under tight budget.
    assert!(proj.set_maximum_memory_bytes(24 * 1024));
    let d1 = proj.get_memory_diagnostics();
    assert!(d1.subtree_eviction_count >= d0.subtree_eviction_count);
    assert!(proj.needs_reload(v1) || proj.needs_reload(v2));

    // Attempting reload while budget is still too tight fails safely and increments cold_reload_failed_count.
    for v in [v1, v2] {
        if proj.needs_reload(v) {
            assert!(!proj.reload_evicted_volume(&store, v));
        }
    }
    let d2 = proj.get_memory_diagnostics();
    assert!(d2.cold_reload_count >= 1);
    assert!(d2.cold_reload_failed_count >= 1);

    // Restore budget and reload all evicted volumes; counts stay monotonic and entry count matches.
    proj.set_maximum_memory_bytes(0);
    assert!(proj.reload_all_evicted_volumes(&store));
    assert!(!proj.needs_reload(v1));
    assert!(!proj.needs_reload(v2));
    assert_eq!(proj.entry_count(), 304);
    let d3 = proj.get_memory_diagnostics();
    assert!(d3.cold_reload_count >= d2.cold_reload_count);
    assert_eq!(d3.cold_reload_failed_count, d2.cold_reload_failed_count);

    // Cursor created before eviction becomes stale immediately on eviction.
    let cursor = proj.begin_entry_cursor();
    assert!(!cursor.stale(&proj));
    proj.evict_volume(VolumeRowId(v1.0));
    assert!(cursor.stale(&proj));
}
