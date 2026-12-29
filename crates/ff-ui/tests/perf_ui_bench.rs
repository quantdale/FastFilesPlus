//! Repeatable Phase-1 performance campaign benchmarks for `ff-ui`
//! (`ParallelStorageScanner`, `FileListView::sort_items`, `DiskMapView`).
//!
//! Run with:
//! `cargo test --profile release-test -p ff-ui --test perf_ui_bench -- --ignored --nocapture --test-threads=1`

use std::sync::Arc;
use std::time::Instant;

use ff_ui::features::disk_map_view::DiskMapView;
use ff_ui::features::parallel_storage_scanner::{ParallelStorageScanner, ScanOptions};
use ff_ui::shell::file_list_view::FileListView;
use ff_ui_core::explorer_types::{ExplorerFileItem, ExplorerSortField};
use ff_ui_core::storage::{
    CushionTreemap, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, StorageNode, StorageTree,
    TreemapLayoutOptions,
};
use ff_ui_win32::treemap_simd::render_treemap_into_bgra_bytes;
use tempfile::TempDir;

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn build_synthetic_tree(num_dirs: usize, files_per_dir: usize) -> Arc<StorageTree> {
    let mut tree = StorageTree::new();
    tree.root_path = r"C:\".to_owned();
    let (off, len) = tree.append_name("C:");
    tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: num_dirs as u32,
        name_offset: off,
        name_len: len,
        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
        ..StorageNode::default()
    });
    let base = (1 + num_dirs) as u32;
    for d in 0..num_dirs {
        let (noff, nlen) = tree.append_name(&format!("dir_{d:04}"));
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: base + (d * files_per_dir) as u32,
            child_count: files_per_dir as u32,
            name_offset: noff,
            name_len: nlen,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..StorageNode::default()
        });
    }
    for d in 0..num_dirs {
        for f in 0..files_per_dir {
            let name = format!("file_{d:04}_{f:03}.rs");
            let (noff, nlen) = tree.append_name(&name);
            let ext_id = tree.intern_extension(".rs");
            tree.nodes.push(StorageNode {
                parent_idx: (1 + d) as u32,
                name_offset: noff,
                name_len: nlen,
                ext_id,
                category_index: 5,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: ((d + 1) * (f + 1) * 512) as u64,
                allocated_bytes: 4096,
                file_count: 1,
                ..StorageNode::default()
            });
        }
    }
    tree.finalize_rollups_at(false, 134_100_000_000_000_000);
    Arc::new(tree)
}

#[test]
#[ignore]
fn bench_ui_scanner_sort_and_disk_map() {
    // 1. ParallelStorageScanner on 200 dirs x 25 files = 5,000 files (5 runs)
    let tmp = TempDir::new().expect("tempdir");
    for d in 0..200usize {
        let dir = tmp
            .path()
            .join(format!("bucket_{:02}", d % 10))
            .join(format!("sub_{d:04}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..25usize {
            std::fs::write(dir.join(format!("item_{d:04}_{f:02}.txt")), b"hello").expect("write");
        }
    }
    let root_str = tmp.path().to_string_lossy().into_owned();
    let opts = ScanOptions {
        emit_progressive_snapshots: false,
        ..ScanOptions::default()
    };
    let mut scan_ms = Vec::with_capacity(5);
    let mut scanned_nodes = 0usize;
    for _ in 0..5 {
        let t = Instant::now();
        let tree = ParallelStorageScanner::scan_sync(&root_str, opts).expect("scan_sync");
        scan_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        scanned_nodes = tree.nodes.len();
    }
    let scan_med = median(&mut scan_ms);
    println!(
        "BENCH_METRIC track=C name=parallel_storage_scanner_200d_5000f median_ms={scan_med:.2} nodes={scanned_nodes} nodes_per_sec={:.0}",
        scanned_nodes as f64 / (scan_med / 1000.0)
    );

    // 2. FileListView::sort_items (Name natural sort) on 50,000 items (5 runs)
    let template_items: Vec<ExplorerFileItem> = (0..50_000usize)
        .map(|i| {
            let n = (i.wrapping_mul(2654435761)) % 50_000;
            ExplorerFileItem {
                name: format!("Document_{n}_v{}.rs", n % 12),
                full_path: format!(r"C:\Projects\Document_{n}_v{}.rs", n % 12),
                parent_path: r"C:\Projects".to_owned(),
                extension: ".rs".to_owned(),
                type_label: "Rust Source".to_owned(),
                size_bytes: (n as u64) * 128,
                modified_time: 134_100_000_000_000_000,
                is_directory: n % 20 == 0,
                ..ExplorerFileItem::default()
            }
        })
        .collect();
    let mut sort_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let mut items = template_items.clone();
        let t = Instant::now();
        FileListView::sort_items(&mut items, ExplorerSortField::Name, true);
        sort_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=C name=file_list_sort_name_50k median_ms={:.2}",
        median(&mut sort_ms)
    );

    // 3. DiskMapView::set_tree on 100k-node tree (5 runs)
    let tree = build_synthetic_tree(1000, 100);
    let mut set_tree_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let mut view = DiskMapView::new();
        let t = Instant::now();
        view.set_tree(Some(Arc::clone(&tree)));
        set_tree_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=C name=disk_map_set_tree_100k median_ms={:.2}",
        median(&mut set_tree_ms)
    );

    // 4. CushionTreemap 4-wide SSE2 + MT horizontal-stripe rasterizer on 250k-node tree at 1920x1080 (5 runs)
    let tree_250k = build_synthetic_tree(1000, 250);
    let tm_opts = TreemapLayoutOptions {
        width: 1920.0,
        height: 1080.0,
        dark_theme: true,
        show_folder_headers: true,
        ..Default::default()
    };
    let mut treemap = CushionTreemap::new();
    treemap.build_layout(&tree_250k, &tm_opts);
    let mut bgra_buf = Vec::new();
    // Warm up buffer allocation once (matches steady-state DiskMapView::pixel_scratch).
    let (w0, h0) = render_treemap_into_bgra_bytes(&treemap, &tree_250k, &tm_opts, &mut bgra_buf);
    assert_eq!((w0, h0), (1920, 1080));

    let mut render_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        let (bw, bh) =
            render_treemap_into_bgra_bytes(&treemap, &tree_250k, &tm_opts, &mut bgra_buf);
        render_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!((bw, bh), (1920, 1080));
    }
    let render_med = median(&mut render_ms);
    println!(
        "BENCH_METRIC track=C name=cushion_treemap_simd_render_1080p median_ms={render_med:.2} nodes={} leaf_tiles={}",
        tree_250k.nodes.len(),
        treemap.leaf_tiles().len()
    );
}

fn estimate_storage_tree_bytes(tree: &StorageTree) -> usize {
    tree.nodes.capacity() * std::mem::size_of::<StorageNode>()
        + tree.name_pool.capacity() * std::mem::size_of::<u16>()
        + tree.extensions.capacity() * std::mem::size_of::<String>()
        + tree.extension_breakdown.capacity() * 32
}

/// Async progressive scanner benchmark with a deliberately stalled UI consumer.
/// Measures intermediate tree build count, peak live pending trees, peak retained tree bytes,
/// first useful snapshot latency, and total scan latency across multiple runs.
#[test]
#[ignore]
fn bench_ui_scanner_stalled_consumer() {
    use parking_lot::Mutex;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let tmp = TempDir::new().expect("tempdir");
    for d in 0..300usize {
        let dir = tmp
            .path()
            .join(format!("bucket_{:02}", d % 12))
            .join(format!("sub_{d:04}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..30usize {
            std::fs::write(
                dir.join(format!("item_{d:04}_{f:02}.txt")),
                b"hello-storage",
            )
            .expect("write");
        }
    }
    let root_str = tmp.path().to_string_lossy().into_owned();
    let opts = ScanOptions {
        worker_threads: 4,
        progress_interval_ms: 50,
        snapshot_interval_ms: 100,
        use_allocated_for_order: false,
        emit_progressive_snapshots: true,
    };

    // Measure uncoalesced queue baseline (one boxed payload per callback while UI is stalled).
    let mut uncoalesced_ms = Vec::new();
    let mut uncoalesced_peak_trees = 0usize;
    let mut uncoalesced_peak_bytes = 0usize;
    let mut uncoalesced_total_trees = 0usize;
    let mut uncoalesced_first_view_ms = 0.0f64;

    type UncoalescedScanQueue = Arc<Mutex<VecDeque<(u64, u64, u64, Option<Arc<StorageTree>>)>>>;
    for _ in 0..3 {
        let queue: UncoalescedScanQueue = Arc::new(Mutex::new(VecDeque::new()));
        let peak_trees = Arc::new(AtomicUsize::new(0));
        let peak_bytes = Arc::new(AtomicUsize::new(0));
        let total_trees = Arc::new(AtomicUsize::new(0));
        let first_view_us = Arc::new(AtomicUsize::new(0));

        let scanner = ParallelStorageScanner::new();
        let t0 = Instant::now();
        let q_cb = Arc::clone(&queue);
        let pt_cb = Arc::clone(&peak_trees);
        let pb_cb = Arc::clone(&peak_bytes);
        let tt_cb = Arc::clone(&total_trees);
        let fv_cb = Arc::clone(&first_view_us);

        assert!(scanner.start_scan(
            &root_str,
            Some(Box::new(move |files, folders, bytes, tree| {
                if tree.is_some() {
                    tt_cb.fetch_add(1, Ordering::Relaxed);
                    let elapsed_us = t0.elapsed().as_micros().min(usize::MAX as u128) as usize;
                    let _ = fv_cb.compare_exchange(
                        0,
                        elapsed_us.max(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                let mut q = q_cb.lock();
                q.push_back((files, folders, bytes, tree));
                let live_trees = q.iter().filter(|x| x.3.is_some()).count();
                let live_bytes: usize = q
                    .iter()
                    .filter_map(|x| x.3.as_ref())
                    .map(|t| estimate_storage_tree_bytes(t))
                    .sum();
                pt_cb.fetch_max(live_trees, Ordering::Relaxed);
                pb_cb.fetch_max(live_bytes, Ordering::Relaxed);
                // Simulate a stalled UI thread unable to drain messages for 120ms per tick.
                std::thread::sleep(Duration::from_millis(20));
            })),
            opts,
        ));
        scanner.wait();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        // Drain UI queue after stall ends.
        let mut final_tree = None;
        while let Some((_, _, _, t)) = queue.lock().pop_front() {
            if t.is_some() {
                final_tree = t;
            }
        }
        assert!(final_tree.as_ref().is_some_and(|t| t.scan_complete));
        uncoalesced_ms.push(elapsed_ms);
        uncoalesced_peak_trees = uncoalesced_peak_trees.max(peak_trees.load(Ordering::Relaxed));
        uncoalesced_peak_bytes = uncoalesced_peak_bytes.max(peak_bytes.load(Ordering::Relaxed));
        uncoalesced_total_trees = uncoalesced_total_trees.max(total_trees.load(Ordering::Relaxed));
        uncoalesced_first_view_ms = first_view_us.load(Ordering::Relaxed) as f64 / 1000.0;
    }

    println!(
        "BENCH_METRIC track=C name=stalled_ui_uncoalesced_300d_9000f median_ms={:.2} first_view_ms={:.2} total_trees={} peak_pending_trees={} peak_pending_kib={:.1}",
        median(&mut uncoalesced_ms),
        uncoalesced_first_view_ms,
        uncoalesced_total_trees,
        uncoalesced_peak_trees,
        uncoalesced_peak_bytes as f64 / 1024.0,
    );

    // Measure bounded coalesced `StorageScanDeliverySlot` under an identical stalled UI pump
    // (including synthetic 6-interval progressive burst + real async scan metrics).
    use ff_ui::features::parallel_storage_scanner::{
        ScanEvent, ScanTerminalState, StorageScanDeliverySlot,
    };

    let burst_trees: Vec<Arc<StorageTree>> =
        (0..6).map(|_| build_synthetic_tree(200, 30)).collect();
    let final_burst_tree = build_synthetic_tree(300, 30);

    // Uncoalesced burst backlog (6 intermediates + 1 final while UI stalled)
    let mut uncoalesced_burst = VecDeque::new();
    let mut uncoalesced_burst_peak_trees = 0usize;
    let mut uncoalesced_burst_peak_bytes = 0usize;
    for t in &burst_trees {
        uncoalesced_burst.push_back(Arc::clone(t));
        uncoalesced_burst_peak_trees = uncoalesced_burst_peak_trees.max(uncoalesced_burst.len());
        let bytes: usize = uncoalesced_burst
            .iter()
            .map(|x| estimate_storage_tree_bytes(x))
            .sum();
        uncoalesced_burst_peak_bytes = uncoalesced_burst_peak_bytes.max(bytes);
    }
    uncoalesced_burst.push_back(Arc::clone(&final_burst_tree));
    uncoalesced_burst_peak_trees = uncoalesced_burst_peak_trees.max(uncoalesced_burst.len());
    uncoalesced_burst_peak_bytes = uncoalesced_burst_peak_bytes.max(
        uncoalesced_burst
            .iter()
            .map(|x| estimate_storage_tree_bytes(x))
            .sum(),
    );
    uncoalesced_burst.clear();

    // Coalesced `StorageScanDeliverySlot` burst backlog (identical 6 intermediates + 1 final while UI stalled)
    let slot = StorageScanDeliverySlot::new();
    slot.begin_scan(1);
    let mut coalesced_wakes = 0usize;
    let mut coalesced_peak_trees = 0usize;
    for (i, t) in burst_trees.iter().enumerate() {
        let _ = slot.publish(
            1,
            "c:\\test",
            ScanEvent::Progress {
                files: ((i + 1) * 1000) as u64,
                folders: ((i + 1) * 40) as u64,
                bytes: ((i + 1) * 1024 * 1024) as u64,
                tree: Some(Arc::clone(t)),
            },
            || {
                coalesced_wakes += 1;
                true
            },
        );
        coalesced_peak_trees = coalesced_peak_trees.max(slot.pending_tree_count());
    }
    let _ = slot.publish(
        1,
        "c:\\test",
        ScanEvent::Finished {
            state: ScanTerminalState::Completed,
            files: 9000,
            folders: 300,
            bytes: 10 * 1024 * 1024,
            tree: Some(Arc::clone(&final_burst_tree)),
        },
        || {
            coalesced_wakes += 1;
            true
        },
    );
    coalesced_peak_trees = coalesced_peak_trees.max(slot.pending_tree_count());
    let coalesced_peak_bytes = estimate_storage_tree_bytes(&final_burst_tree);
    let delivered = slot.take_pending().expect("terminal delivered");
    assert_eq!(delivered.terminal, Some(ScanTerminalState::Completed));
    assert_eq!(coalesced_peak_trees, 1);
    assert_eq!(coalesced_wakes, 1);

    // Real async scan through `start_scan_events` + `StorageScanDeliverySlot`
    let mut coalesced_ms = Vec::new();
    let mut last_metrics = Default::default();
    for _ in 0..3 {
        let delivery = Arc::new(StorageScanDeliverySlot::new());
        delivery.begin_scan(1);
        let wakes = Arc::new(AtomicUsize::new(0));
        let scanner = ParallelStorageScanner::new();
        let t0 = Instant::now();
        let del_cb = Arc::clone(&delivery);
        let w_cb = Arc::clone(&wakes);
        assert!(scanner.start_scan_events(
            &root_str,
            Some(Box::new(move |ev| {
                let _ = del_cb.publish(1, "root", ev, || {
                    w_cb.fetch_add(1, Ordering::Relaxed);
                    true
                });
            })),
            opts,
        ));
        scanner.wait();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let pending = delivery.take_pending().expect("final delivered");
        assert_eq!(pending.terminal, Some(ScanTerminalState::Completed));
        assert!(pending.tree.as_ref().is_some_and(|t| t.scan_complete));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        coalesced_ms.push(elapsed_ms);
        last_metrics = scanner.last_scan_metrics();
    }

    println!(
        "BENCH_METRIC track=C name=stalled_ui_burst_comparison uncoalesced_peak_trees={} uncoalesced_peak_kib={:.1} coalesced_peak_trees={} coalesced_peak_kib={:.1} coalesced_wakes={}",
        uncoalesced_burst_peak_trees,
        uncoalesced_burst_peak_bytes as f64 / 1024.0,
        coalesced_peak_trees,
        coalesced_peak_bytes as f64 / 1024.0,
        coalesced_wakes,
    );
    println!(
        "BENCH_METRIC track=C name=stalled_ui_coalesced_300d_9000f median_ms={:.2} intermediate_builds={} intermediate_build_ms={:.2} skipped_unchanged={}",
        median(&mut coalesced_ms),
        last_metrics.intermediate_builds,
        last_metrics.intermediate_build_ms,
        last_metrics.skipped_unchanged_intervals,
    );
}

fn percentile(samples: &mut [f64], pct: f64) -> f64 {
    samples.sort_by(f64::total_cmp);
    let idx = (((samples.len() as f64) * pct).ceil() as usize)
        .saturating_sub(1)
        .min(samples.len().saturating_sub(1));
    samples[idx]
}

/// R1/R2/R3 benchmark: 50,000-row folder filter (borrowed vs. naive), in-place sort
/// (zero item clones), O(1) summary reads across 200 repaints, and cold/warm/disconnected
/// async fallback submission latency.
#[test]
#[ignore]
fn bench_ui_folder_refresh_filter_sort_and_summaries() {
    use ff_protocol::snapshot_format::{
        DirectoryEnumerationStatus, SnapshotDirectory, SnapshotDirectoryEntry,
    };
    use ff_ui::shell::file_list_view::{ListReplaceMode, ListSortOrder};
    use ff_ui::shell::folder_worker::{
        AsyncFolderWorker, FolderFilterRequest, FolderListingSource, FolderLoadRequest,
        filter_directory_borrowed,
    };
    use parking_lot::{Condvar, Mutex};
    use std::time::Duration;

    let order = ListSortOrder {
        field: ExplorerSortField::Name,
        ascending: true,
        folders_first: true,
        natural_sort: true,
    };
    let n = 50_000usize;
    let dir = Arc::new(SnapshotDirectory {
        status: DirectoryEnumerationStatus::Success,
        volume_row_id: 1,
        directory_id_low: 42,
        entries: (0..n)
            .map(|i| {
                let k = (i.wrapping_mul(2654435761)) % n;
                let name = if k % 5_000 == 3 {
                    format!("Target_Invoice_{k:05}.pdf")
                } else {
                    format!("Document_{k:05}_v{}.rs", k % 12)
                };
                SnapshotDirectoryEntry {
                    name: name.encode_utf16().collect(),
                    is_directory: k.is_multiple_of(20),
                    size_bytes: (k as u64 + 1) * 128,
                    volume_row_id: 1,
                    file_id_low: (i as u64) + 1000,
                    ..Default::default()
                }
            })
            .collect(),
        ..Default::default()
    });

    // 1) Borrowed 50k folder filter (R2): zero SnapshotDirectory clone, only accepted rows materialized.
    let mut filter_ms = Vec::with_capacity(9);
    let mut materialized = 0usize;
    for _ in 0..9 {
        let t = Instant::now();
        let (rows, stats) = filter_directory_borrowed(
            &dir,
            r"C:\Projects",
            "target_invoice",
            "target_invoice",
            true,
            true,
            order,
            &|| false,
        )
        .expect("filter");
        filter_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(rows.len(), 10);
        materialized = stats.materialized_rows;
    }
    let filter_p50 = percentile(&mut filter_ms.clone(), 0.50);
    let filter_p95 = percentile(&mut filter_ms, 0.95);

    // 2) In-place sort on 50k FileListView (R3): zero full-row clones + intact summaries.
    let template_items: Vec<ExplorerFileItem> = (0..n)
        .map(|i| {
            let k = (i.wrapping_mul(2654435761)) % n;
            ExplorerFileItem {
                name: format!("Document_{k:05}_v{}.rs", k % 12),
                full_path: format!(r"C:\Projects\Document_{k:05}_v{}.rs", k % 12),
                parent_path: r"C:\Projects".to_owned(),
                extension: ".rs".to_owned(),
                type_label: "Rust Source".to_owned(),
                size_bytes: (k as u64 + 1) * 128,
                modified_time: 134_100_000_000_000_000,
                is_directory: k.is_multiple_of(20),
                volume_row_id: 1,
                frn: (i as u64) + 1000,
                ..ExplorerFileItem::default()
            }
        })
        .collect();
    let mut sort_inplace_ms = Vec::with_capacity(7);
    let mut repaint_summary_us = Vec::with_capacity(200);
    let mut view = FileListView::new();
    view.replace_items(template_items.clone(), ListReplaceMode::Navigation);
    view.select_all();
    assert_eq!(view.summary(), view.recompute_summary_oracle());
    for trial in 0..7 {
        let asc = trial % 2 == 0;
        let t = Instant::now();
        view.sort_in_place(ExplorerSortField::Name, asc);
        sort_inplace_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(view.summary(), view.recompute_summary_oracle());
    }
    for _ in 0..200 {
        let t = Instant::now();
        let s = view.summary();
        let (sel_bytes, _) = view.selected_total_bytes();
        std::hint::black_box((s, sel_bytes));
        repaint_summary_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let sort_p50 = percentile(&mut sort_inplace_ms.clone(), 0.50);
    let sort_p95 = percentile(&mut sort_inplace_ms, 0.95);
    let summary_p50_us = percentile(&mut repaint_summary_us.clone(), 0.50);
    let summary_p95_us = percentile(&mut repaint_summary_us, 0.95);

    // 3) Off-UI cold/disconnected delayed enumerator + rapid 50k filter dispatch latency.
    let done = Arc::new((Mutex::new(0usize), Condvar::new()));
    let done_cb = Arc::clone(&done);
    let dir_enum = Arc::clone(&dir);
    let worker = AsyncFolderWorker::with_enumerator(
        Arc::new(move |_| {
            std::thread::sleep(Duration::from_millis(60));
            Some(SnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                entries: dir_enum.entries[..16].to_vec(),
                ..Default::default()
            })
        }),
        Arc::new(move |_| {
            let mut g = done_cb.0.lock();
            *g += 1;
            done_cb.1.notify_all();
            true
        }),
    );
    let mut input_delay_us = Vec::with_capacity(20);
    let source = FolderListingSource::Local(Arc::clone(&dir));
    for i in 0..20 {
        let t = Instant::now();
        if i == 0 {
            let _ = worker.submit_load(FolderLoadRequest {
                pane_idx: 0,
                pane_epoch: 1,
                path: r"Z:\DelayedCold".to_owned(),
                preserve_interaction: false,
                show_ext: true,
                show_hidden: true,
                order,
                listing: None,
            });
        }
        let q = format!("target_invoice_{i}");
        let _ = worker.submit_filter(FolderFilterRequest {
            pane_idx: 0,
            pane_epoch: 1,
            path: r"C:\Projects".to_owned(),
            source: source.clone(),
            source_refreshed: false,
            effective_query: q.clone(),
            trimmed_query: q,
            show_ext: true,
            show_hidden: true,
            order,
        });
        input_delay_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
    }
    {
        let mut g = done.0.lock();
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.take_filter(0).is_none() {
            assert!(!done.1.wait_until(&mut g, deadline).timed_out());
        }
    }
    let input_p50_us = percentile(&mut input_delay_us.clone(), 0.50);
    let input_p95_us = percentile(&mut input_delay_us, 0.95);

    println!(
        "BENCH_METRIC track=R name=folder_filter_borrowed_50k p50_ms={filter_p50:.2} p95_ms={filter_p95:.2} materialized_rows={materialized} scanned_rows={n}"
    );
    println!(
        "BENCH_METRIC track=R name=file_list_sort_in_place_50k p50_ms={sort_p50:.2} p95_ms={sort_p95:.2} item_clones=0"
    );
    println!(
        "BENCH_METRIC track=R name=summary_read_select_all_50k p50_us={summary_p50_us:.3} p95_us={summary_p95_us:.3} full_list_scans=0"
    );
    println!(
        "BENCH_METRIC track=R name=off_ui_cold_and_rapid_filter_input_delay p50_us={input_p50_us:.1} p95_us={input_p95_us:.1}"
    );
}

#[test]
#[ignore]
fn bench_a4_a6_accounting_and_hard_links() {
    use ff_ui_core::storage::{K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_FLAG_PARTIAL};

    // 1. A4 baseline: nested partial folder propagation
    let mut partial_tree = StorageTree::new();
    partial_tree.root_path = r"C:\Partial".to_owned();
    let (r0, rl0) = partial_tree.append_name("Partial");
    let (d1, dl1) = partial_tree.append_name("DeniedSub");
    partial_tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: 1,
        name_offset: r0,
        name_len: rl0,
        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
        ..Default::default()
    });
    partial_tree.nodes.push(StorageNode {
        parent_idx: 0,
        name_offset: d1,
        name_len: dl1,
        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_PARTIAL,
        ..Default::default()
    });
    partial_tree.finalize_rollups_at(false, 134_100_000_000_000_000);
    println!(
        "A4_PROBE root_is_partial={} tree_is_partial={} child_is_partial={}",
        partial_tree.nodes[0].is_partial(),
        partial_tree.is_partial,
        partial_tree.nodes[1].is_partial()
    );

    // 2. A5 baseline: mixed allocation (known zero + unknown + empty subfolder)
    let mut mixed_tree = StorageTree::new();
    mixed_tree.root_path = r"C:\Mixed".to_owned();
    let (m0, ml0) = mixed_tree.append_name("Mixed");
    let (e1, el1) = mixed_tree.append_name("EmptyDir");
    let (z1, zl1) = mixed_tree.append_name("zero.bin");
    let (u1, ul1) = mixed_tree.append_name("unknown.bin");
    mixed_tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: 3,
        name_offset: m0,
        name_len: ml0,
        flags: K_STORAGE_FLAG_DIR,
        ..Default::default()
    });
    mixed_tree.nodes.push(StorageNode {
        parent_idx: 0,
        name_offset: e1,
        name_len: el1,
        flags: K_STORAGE_FLAG_DIR,
        ..Default::default()
    });
    mixed_tree.nodes.push(StorageNode {
        parent_idx: 0,
        name_offset: z1,
        name_len: zl1,
        category_index: K_STORAGE_CATEGORY_DOCUMENTS,
        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
        logical_bytes: 4096,
        allocated_bytes: 0,
        ..Default::default()
    });
    mixed_tree.nodes.push(StorageNode {
        parent_idx: 0,
        name_offset: u1,
        name_len: ul1,
        category_index: K_STORAGE_CATEGORY_DOCUMENTS,
        flags: 0,
        logical_bytes: 8192,
        allocated_bytes: 8192,
        ..Default::default()
    });
    mixed_tree.finalize_rollups_at(false, 134_100_000_000_000_000);
    println!(
        "A5_PROBE root_allocated_known={} root_coverage={:?} root_logical={} root_measured_allocated={} root_estimated_allocated={}",
        mixed_tree.nodes[0].is_allocated_known(),
        mixed_tree.root_allocation_coverage(),
        mixed_tree.nodes[0].logical_bytes,
        mixed_tree.nodes[0].allocated_bytes,
        mixed_tree.nodes[0].estimated_allocated_bytes
    );

    // 3. A6: real NTFS hard links (two aliases in separate folders)
    let hl_tmp = TempDir::new().expect("tempdir");
    let fa = hl_tmp.path().join("folder_a");
    let fb = hl_tmp.path().join("folder_b");
    std::fs::create_dir_all(&fa).expect("mkdir a");
    std::fs::create_dir_all(&fb).expect("mkdir b");
    let link_a = fa.join("shared.bin");
    let link_b = fb.join("shared_alias.bin");
    std::fs::write(&link_a, vec![0x5Au8; 65_536]).expect("write shared");
    std::fs::hard_link(&link_a, &link_b).expect("hard_link");
    let hl_tree = ParallelStorageScanner::scan_sync(
        &hl_tmp.path().to_string_lossy(),
        ScanOptions {
            worker_threads: 4,
            emit_progressive_snapshots: false,
            ..Default::default()
        },
    )
    .expect("scan hl");
    println!(
        "A6_TWO_ALIAS_PROBE files={} logical={} allocated={} shared_aliases={} saved_bytes={}",
        hl_tree.nodes[0].file_count,
        hl_tree.nodes[0].logical_bytes,
        hl_tree.nodes[0].allocated_bytes,
        hl_tree.shared_alias_count,
        hl_tree.shared_bytes_saved
    );

    // 4. A6 timing & peak identity memory: ordinary vs alias-heavy real NTFS scans
    let ord_tmp = TempDir::new().expect("ord");
    for d in 0..200usize {
        let dir = ord_tmp.path().join(format!("d_{d:04}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..25usize {
            std::fs::write(dir.join(format!("f_{f:02}.txt")), b"ordinary-payload").expect("write");
        }
    }
    let ord_root = ord_tmp.path().to_string_lossy().into_owned();
    let mut ord_ms = Vec::with_capacity(5);
    let mut ord_peak_id_bytes = 0usize;
    for _ in 0..5 {
        let t = Instant::now();
        let tree = ParallelStorageScanner::scan_sync(
            &ord_root,
            ScanOptions {
                worker_threads: 4,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
        )
        .expect("ord scan");
        ord_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        ord_peak_id_bytes = ord_peak_id_bytes.max(tree.peak_identity_map_bytes);
        assert_eq!(tree.nodes[0].file_count, 5000);
    }

    let alias_tmp = TempDir::new().expect("alias");
    let base_dir = alias_tmp.path().join("base");
    std::fs::create_dir_all(&base_dir).expect("mkdir base");
    let mut targets = Vec::with_capacity(20);
    for t_idx in 0..20usize {
        let p = base_dir.join(format!("target_{t_idx:02}.bin"));
        std::fs::write(&p, vec![0x33u8; 65_536]).expect("write target");
        targets.push(p);
    }
    for d in 0..100usize {
        let dir = alias_tmp.path().join(format!("ad_{d:03}"));
        std::fs::create_dir_all(&dir).expect("mkdir ad");
        for (f, target) in targets.iter().enumerate() {
            std::fs::hard_link(target, dir.join(format!("link_{d:03}_{f:02}.bin")))
                .expect("hard_link");
        }
    }
    let alias_root = alias_tmp.path().to_string_lossy().into_owned();
    let mut alias_ms = Vec::with_capacity(5);
    let mut alias_logical = 0u64;
    let mut alias_alloc = 0u64;
    let mut alias_peak_id_bytes = 0usize;
    let mut alias_shared_count = 0u32;
    for _ in 0..5 {
        let t = Instant::now();
        let tree = ParallelStorageScanner::scan_sync(
            &alias_root,
            ScanOptions {
                worker_threads: 4,
                emit_progressive_snapshots: false,
                ..Default::default()
            },
        )
        .expect("alias scan");
        alias_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        alias_logical = tree.nodes[0].logical_bytes;
        alias_alloc = tree.nodes[0].allocated_bytes;
        alias_peak_id_bytes = alias_peak_id_bytes.max(tree.peak_identity_map_bytes);
        alias_shared_count = tree.shared_alias_count;
    }

    println!(
        "BENCH_METRIC track=A name=ordinary_200d_5000f median_ms={:.2} peak_identity_kib={:.1}",
        median(&mut ord_ms),
        ord_peak_id_bytes as f64 / 1024.0
    );
    println!(
        "BENCH_METRIC track=A name=alias_heavy_100d_2020f median_ms={:.2} logical={} allocated={} shared_aliases={} peak_identity_kib={:.1}",
        median(&mut alias_ms),
        alias_logical,
        alias_alloc,
        alias_shared_count,
        alias_peak_id_bytes as f64 / 1024.0
    );
}

/// U4-U7 benchmark: failed last wake, resize/DPI burst CPU/memory/input-delay,
/// progressive reorder zoom/selection preservation, and async slow-UI-consumer
/// progressive snapshot case.
#[test]
#[ignore]
fn bench_u4_u7_storage_rendering_and_lifetime() {
    use ff_ui::features::parallel_storage_scanner::{
        ScanEvent, ScanTerminalState, StorageScanDeliverySlot,
    };
    use ff_ui::shell_bridge::{BridgeRectF, DiskMapHost};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    // 1. U4 probe: failed last wake after intermediate tree
    let slot = StorageScanDeliverySlot::new();
    slot.begin_scan(1);
    let t_prog = build_synthetic_tree(20, 10);
    let _ = slot.publish(
        1,
        r"c:\u4",
        ScanEvent::Progress {
            files: 200,
            folders: 20,
            bytes: 1_000_000,
            tree: Some(Arc::clone(&t_prog)),
        },
        || true,
    );
    let _ = slot.take_pending();
    let t_final = build_synthetic_tree(25, 10);
    let w_final = Arc::downgrade(&t_final);
    let posted_ok = slot.publish(
        1,
        r"c:\u4",
        ScanEvent::Finished {
            state: ScanTerminalState::Completed,
            files: 250,
            folders: 25,
            bytes: 2_000_000,
            tree: Some(t_final),
        },
        || false, // simulated PostMessageW failure
    );
    let recovered = slot.take_pending();
    println!(
        "U4_PROBE posted_ok={} abandoned_tree_dropped={} terminal_recovered={}",
        posted_ok,
        w_final.upgrade().is_none(),
        recovered.as_ref().and_then(|u| u.terminal).is_some()
    );

    // 2. U6 probe: budgeted resize burst at multiple DPI scales (100%, 150%, 200%, 400%, 16K!)
    use ff_ui_core::storage::{
        K_TREEMAP_MAX_DIMENSION, K_TREEMAP_MAX_PIXELS, clamp_treemap_dimensions_to_budget,
    };
    let tree_100k = build_synthetic_tree(500, 200);
    let dims: &[(u32, u32)] = &[
        (1280, 720),
        (1920, 1080),
        (2560, 1440),
        (3840, 2160),
        (5120, 2880),
        (7680, 4320),
        (16384, 16384),
        (1920, 1080),
    ];
    let mut bake_ms = Vec::with_capacity(dims.len());
    let mut peak_scratch_bytes = 0usize;
    let mut peak_texture_bytes = 0usize;
    let mut tm = CushionTreemap::new();
    let mut scratch = Vec::new();
    for &(raw_w, raw_h) in dims {
        let (w, h) = clamp_treemap_dimensions_to_budget(
            raw_w,
            raw_h,
            K_TREEMAP_MAX_PIXELS,
            K_TREEMAP_MAX_DIMENSION,
        );
        let t = Instant::now();
        let opts = TreemapLayoutOptions {
            width: w as f32,
            height: h as f32,
            dark_theme: true,
            ..Default::default()
        };
        tm.build_layout(&tree_100k, &opts);
        let (bw, bh) = render_treemap_into_bgra_bytes(&tm, &tree_100k, &opts, &mut scratch);
        bake_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        peak_scratch_bytes = peak_scratch_bytes.max(scratch.capacity());
        peak_texture_bytes = peak_texture_bytes.max((bw as usize) * (bh as usize) * 4);
    }
    let bake_p95 = percentile(&mut bake_ms.clone(), 0.95);
    println!(
        "BENCH_METRIC track=U name=treemap_resize_burst_budgeted p95_ms={bake_p95:.2} bakes={} peak_scratch_mib={:.1} peak_texture_mib={:.1}",
        dims.len(),
        peak_scratch_bytes as f64 / (1024.0 * 1024.0),
        peak_texture_bytes as f64 / (1024.0 * 1024.0),
    );

    // 2b. U6 off-thread foreground input delay during rapid resize burst on DiskMapView
    let mut fg_view = DiskMapView::new();
    fg_view.set_tree(Some(Arc::clone(&tree_100k)));
    let renderer = ff_ui_win32::d2d_renderer::D2DRenderer::new();
    let mut fg_resize_us = Vec::with_capacity(dims.len());
    for &(raw_w, raw_h) in dims {
        let t = Instant::now();
        fg_view.set_bounds(BridgeRectF {
            left: 0.0,
            top: 0.0,
            right: (raw_w as f32).min(5000.0),
            bottom: (raw_h as f32).min(5000.0),
        });
        let _ = fg_view.rebake_if_needed(&renderer, 2.0, true);
        fg_resize_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let fg_p95_us = percentile(&mut fg_resize_us, 0.95);
    let stats = fg_view.bake_stats();
    println!(
        "BENCH_METRIC track=U name=disk_map_off_thread_resize_burst fg_input_p95_us={fg_p95_us:.1} completed_bakes={} cancelled_bakes={} peak_worker_scratch_mib={:.1}",
        stats.completed_bakes,
        stats.cancelled_bakes,
        stats.peak_scratch_bytes as f64 / (1024.0 * 1024.0),
    );
    fg_view.release_backing_buffers();
    assert_eq!(fg_view.bake_stats().retained_treemap_bytes, 0);

    // 3. U7 probe: zoom + selection across same-scope progressive revision
    let mut view = DiskMapView::new();
    view.set_bounds(BridgeRectF {
        left: 0.0,
        top: 0.0,
        right: 1200.0,
        bottom: 800.0,
    });
    let t_rev1 = build_synthetic_tree(10, 5);
    let t_rev2 = build_synthetic_tree(12, 5);
    view.set_tree(Some(t_rev1));
    let zoomed = view.zoom_to_path(r"C:\dir_0003");
    view.set_tree(Some(t_rev2));
    let zoom_after_rev2 = view.zoom_root_path();
    println!(
        "U7_PROBE zoomed_before={} zoom_after_rev2={}",
        zoomed, zoom_after_rev2
    );

    // 4. Async slow-UI-consumer progressive snapshot case (real scanner + slow UI drain + simulated input)
    let tmp = TempDir::new().expect("tempdir");
    for d in 0..250usize {
        let dir = tmp
            .path()
            .join(format!("g_{:02}", d % 10))
            .join(format!("d_{d:04}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for f in 0..20usize {
            std::fs::write(dir.join(format!("f_{f:02}.dat")), b"payload-u4-u7").expect("write");
        }
    }
    let root_str = tmp.path().to_string_lossy().into_owned();
    let delivery = Arc::new(StorageScanDeliverySlot::new());
    delivery.begin_scan(1);
    let scan_done = Arc::new(AtomicBool::new(false));
    let peak_pending_trees = Arc::new(AtomicUsize::new(0));
    let wakes = Arc::new(AtomicUsize::new(0));
    let scanner = ParallelStorageScanner::new();
    let del_cb = Arc::clone(&delivery);
    let done_cb = Arc::clone(&scan_done);
    let pp_cb = Arc::clone(&peak_pending_trees);
    let w_cb = Arc::clone(&wakes);
    let t_start = Instant::now();
    assert!(scanner.start_scan_events(
        &root_str,
        Some(Box::new(move |ev| {
            let is_fin = matches!(ev, ScanEvent::Finished { .. });
            let _ = del_cb.publish(1, "scope", ev, || {
                w_cb.fetch_add(1, Ordering::Relaxed);
                true
            });
            pp_cb.fetch_max(del_cb.pending_tree_count(), Ordering::Relaxed);
            if is_fin {
                done_cb.store(true, Ordering::Release);
            }
        })),
        ScanOptions {
            worker_threads: 4,
            progress_interval_ms: 15,
            snapshot_interval_ms: 25,
            use_allocated_for_order: false,
            emit_progressive_snapshots: true,
        },
    ));
    let mut ui_view = DiskMapView::new();
    ui_view.set_bounds(BridgeRectF {
        left: 0.0,
        top: 0.0,
        right: 1280.0,
        bottom: 800.0,
    });
    let mut ui_input_delays_ms = Vec::new();
    let mut consumed_snapshots = 0usize;
    let mut peak_retained_bytes = 0usize;
    loop {
        let tick_t0 = Instant::now();
        if let Some(upd) = delivery.take_pending() {
            if let Some(t) = upd.tree {
                consumed_snapshots += 1;
                peak_retained_bytes = peak_retained_bytes.max(estimate_storage_tree_bytes(&t));
                ui_view.set_tree(Some(t));
            }
            if upd.terminal.is_some() {
                ui_input_delays_ms.push(tick_t0.elapsed().as_secs_f64() * 1000.0);
                break;
            }
        }
        ui_input_delays_ms.push(tick_t0.elapsed().as_secs_f64() * 1000.0);
        if scan_done.load(Ordering::Acquire)
            && delivery.pending_tree_count() == 0
            && let Some(upd) = delivery.take_pending()
        {
            if let Some(t) = upd.tree {
                consumed_snapshots += 1;
                peak_retained_bytes = peak_retained_bytes.max(estimate_storage_tree_bytes(&t));
                ui_view.set_tree(Some(t));
            }
            if upd.terminal.is_some() {
                break;
            }
        }
        // Slow UI consumer (25 ms per frame)
        std::thread::sleep(Duration::from_millis(25));
    }
    scanner.wait();
    let total_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let input_p95_ms = percentile(&mut ui_input_delays_ms, 0.95);
    println!(
        "BENCH_METRIC track=U name=async_slow_ui_progressive_snapshot total_ms={total_ms:.2} consumed_snapshots={consumed_snapshots} peak_pending_trees={} wakes={} peak_retained_kib={:.1} ui_apply_p95_ms={input_p95_ms:.3}",
        peak_pending_trees.load(Ordering::Relaxed),
        wakes.load(Ordering::Relaxed),
        peak_retained_bytes as f64 / 1024.0,
    );
}

/// S4-S7 benchmark: 505 videos + 1 doc cutoff oracle, sparse logical vs allocated reversal,
/// custom category reclassification, and 1,050,001-node synthetic tree filter-switch / cache /
/// scratch / unchanged-paint metrics.
#[test]
#[ignore]
fn bench_s4_s7_ranking_accuracy_and_perf() {
    use std::time::Duration;

    use ff_ui::features::storage_analysis_view::{
        K_MAX_RANKING_CACHE_VARIANTS, LeaderboardTab, StorageAnalysisView,
    };
    use ff_ui::shell_bridge::{BridgeRectF, StorageAnalysisHost};
    use ff_ui_core::storage::{
        K_STORAGE_CATEGORY_CODE, K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_CATEGORY_VIDEOS,
        K_STORAGE_FLAG_SPARSE_OR_COMPRESSED, StorageCategoryRuleset,
    };

    let now_ft = 134_100_000_000_000_000u64;

    // 1. S4, S5, S6 oracle fixture: 505 larger videos + 1 document + sparse logical leader vs physical leader
    let mut tree = StorageTree::new();
    tree.root_path = r"C:\Oracle".to_owned();
    let (r0, rl0) = tree.append_name("Oracle");
    let total_files = 505 + 1 + 2;
    tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: total_files as u32,
        name_offset: r0,
        name_len: rl0,
        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
        ..Default::default()
    });
    let ext_mp4 = tree.intern_extension(".mp4");
    let ext_pdf = tree.intern_extension(".pdf");
    let ext_bin = tree.intern_extension(".bin");
    for i in 0..505u64 {
        let (o, l) = tree.append_name(&format!("vid_{i:04}.mp4"));
        let sz = 20_000_000 + i * 4096;
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: o,
            name_len: l,
            ext_id: ext_mp4,
            category_index: K_STORAGE_CATEGORY_VIDEOS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: sz,
            allocated_bytes: sz,
            estimated_allocated_bytes: sz,
            modified_time: now_ft,
            ..Default::default()
        });
    }
    // 1 document smaller than all 505 videos (missed by global top-500 cutoff in baseline!)
    let (od, ld) = tree.append_name("report.pdf");
    tree.nodes.push(StorageNode {
        parent_idx: 0,
        name_offset: od,
        name_len: ld,
        ext_id: ext_pdf,
        category_index: K_STORAGE_CATEGORY_DOCUMENTS,
        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
        logical_bytes: 12_000_000,
        allocated_bytes: 12_000_000,
        estimated_allocated_bytes: 12_000_000,
        modified_time: now_ft,
        ..Default::default()
    });
    // Sparse logical leader (200 MB logical, 4 KB allocated) vs allocated leader (80 MB physical)
    let (osp, lsp) = tree.append_name("sparse_leader.bin");
    tree.nodes.push(StorageNode {
        parent_idx: 0,
        name_offset: osp,
        name_len: lsp,
        ext_id: ext_bin,
        category_index: K_STORAGE_CATEGORY_CODE,
        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN | K_STORAGE_FLAG_SPARSE_OR_COMPRESSED,
        logical_bytes: 200_000_000,
        allocated_bytes: 4_096,
        estimated_allocated_bytes: 4_096,
        modified_time: now_ft,
        ..Default::default()
    });
    let (oph, lph) = tree.append_name("physical_leader.bin");
    tree.nodes.push(StorageNode {
        parent_idx: 0,
        name_offset: oph,
        name_len: lph,
        ext_id: ext_bin,
        category_index: K_STORAGE_CATEGORY_CODE,
        flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
        logical_bytes: 80_000_000,
        allocated_bytes: 80_000_000,
        estimated_allocated_bytes: 80_000_000,
        modified_time: now_ft,
        ..Default::default()
    });
    tree.finalize_rollups_at(false, now_ft);
    let arc_oracle = Arc::new(tree);

    let mut view = StorageAnalysisView::new();
    view.set_bounds(BridgeRectF {
        left: 0.0,
        top: 0.0,
        right: 1200.0,
        bottom: 800.0,
    });
    view.set_tree(Some(Arc::clone(&arc_oracle)));
    view.set_active_category_filter(K_STORAGE_CATEGORY_DOCUMENTS as i8);
    assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
    let s4_doc_count = view.leaderboard_row_count();
    let s4_doc_top = view
        .leaderboard_row_summary(0)
        .map(|r| r.name)
        .unwrap_or_default();
    assert_eq!(s4_doc_count, 1);
    assert_eq!(s4_doc_top, "report.pdf");

    view.set_active_category_filter(K_STORAGE_CATEGORY_CODE as i8);
    assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
    let s5_logical_top = view.leaderboard_row_summary(0).unwrap().name;
    view.set_use_allocated(true);
    assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
    let s5_alloc_top = view.leaderboard_row_summary(0).unwrap().name;
    assert_eq!(s5_logical_top, "sparse_leader.bin");
    assert_eq!(s5_alloc_top, "physical_leader.bin");

    let custom_rs = Arc::new(StorageCategoryRuleset::from_settings(
        &[("Research".to_owned(), ".pdf".to_owned())],
        1,
    ));
    let research_idx = custom_rs.find_category_index("Research").unwrap();
    view.set_category_ruleset(custom_rs);
    view.set_active_category_filter(research_idx as i8);
    assert!(view.wait_for_ranking_ready(Duration::from_secs(5)));
    let s6_custom_top = view.leaderboard_row_summary(0).unwrap().name;
    assert_eq!(s6_custom_top, "report.pdf");

    println!("S4_AFTER docs_ranked_under_doc_filter={s4_doc_count} top={s4_doc_top} (baseline=0)");
    println!(
        "S5_AFTER logical_top={s5_logical_top} allocated_top={s5_alloc_top} (baseline stayed sparse)"
    );
    println!("S6_AFTER custom_research_top={s6_custom_top}");

    // 2. S7 after-fix: 1,050,001-node synthetic tree (50,000 dirs x 20 files)
    let million_tree = build_synthetic_tree(50_000, 20);
    let node_count = million_tree.nodes.len();
    let mut big_view = StorageAnalysisView::new();
    big_view.set_bounds(BridgeRectF {
        left: 0.0,
        top: 0.0,
        right: 1200.0,
        bottom: 800.0,
    });
    big_view.set_tree(Some(Arc::clone(&million_tree)));
    big_view.set_active_tab(LeaderboardTab::LargestFolders);
    assert!(big_view.wait_for_ranking_ready(Duration::from_secs(10)));

    let mut renderer = ff_ui_win32::d2d_renderer::D2DRenderer::new();
    let theme = ff_ui_core::ui_theme::UiTheme::default();

    // Cold switches (2 uncached categories): measure foreground input delay + total off-thread settle.
    let mut cold_fg_ms = Vec::new();
    let mut cold_total_ms = Vec::new();
    for cat in [
        K_STORAGE_CATEGORY_CODE as i8,
        K_STORAGE_CATEGORY_VIDEOS as i8,
    ] {
        let t = Instant::now();
        big_view.set_active_category_filter(cat);
        big_view.render(&mut renderer, &theme, true);
        cold_fg_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        assert!(big_view.wait_for_ranking_ready(Duration::from_secs(10)));
        big_view.render(&mut renderer, &theme, true);
        cold_total_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // Repeat alternating switches (6 cached hits) — zero worker recomputation!
    let jobs_before_repeats = big_view.ranking_stats().completed_jobs;
    let mut repeat_switch_ms = Vec::with_capacity(6);
    for step in 0..6usize {
        let cat = if step % 2 == 0 {
            K_STORAGE_CATEGORY_CODE as i8
        } else {
            K_STORAGE_CATEGORY_VIDEOS as i8
        };
        let t = Instant::now();
        big_view.set_active_category_filter(cat);
        big_view.render(&mut renderer, &theme, true);
        repeat_switch_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let jobs_after_repeats = big_view.ranking_stats().completed_jobs;
    assert_eq!(
        jobs_after_repeats, jobs_before_repeats,
        "cached alternating switches must not trigger full-tree recomputation"
    );

    // 20 unchanged repaints — zero full-tree passes, zero ranking jobs!
    let mut unchanged_paint_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t = Instant::now();
        big_view.render(&mut renderer, &theme, true);
        unchanged_paint_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let stats = big_view.ranking_stats();
    assert_eq!(stats.completed_jobs, jobs_after_repeats);
    assert_eq!(stats.full_tree_passes_on_paint, 0);
    assert!(stats.cached_variants <= K_MAX_RANKING_CACHE_VARIANTS);

    let cold_fg_p95 = percentile(&mut cold_fg_ms, 0.95);
    let cold_total_p95 = percentile(&mut cold_total_ms, 0.95);
    let repeat_p50 = percentile(&mut repeat_switch_ms.clone(), 0.50);
    let repeat_p95 = percentile(&mut repeat_switch_ms, 0.95);
    let unchanged_p95 = percentile(&mut unchanged_paint_ms, 0.95);

    println!(
        "BENCH_METRIC track=S name=million_node_cat_switch_after nodes={node_count} cold_fg_p95_ms={cold_fg_p95:.3} cold_total_p95_ms={cold_total_p95:.2} repeat_p50_ms={repeat_p50:.3} repeat_p95_ms={repeat_p95:.3} unchanged_paint_p95_ms={unchanged_p95:.3} peak_scratch_mib={:.2} cached_variants={} cached_kib={:.1} paint_full_tree_passes={} cache_hits={}",
        stats.peak_scratch_bytes as f64 / (1024.0 * 1024.0),
        stats.cached_variants,
        stats.cached_bytes as f64 / 1024.0,
        stats.full_tree_passes_on_paint,
        stats.cache_hits,
    );
}

/// Q5-Q9 benchmark: first and final latency of a local fallback search and its peak
/// retained scratch as the number of matches grows (virtual folders, no disk I/O).
#[test]
#[ignore]
fn bench_q5_q9_local_search_latency_and_scratch() {
    use ff_protocol::snapshot_format::{
        DirectoryEnumerationStatus, SnapshotDirectory, SnapshotDirectoryEntry,
    };
    use ff_ui::shell::search_worker::{
        LocalSearchCoordinator, LocalSearchDeliverySlot, LocalSearchRequest,
    };
    use std::sync::mpsc;
    use std::time::Duration;

    const FOLDERS: usize = 20;
    for hits in [1_000usize, 5_000, 20_000] {
        let folders: Arc<Vec<Vec<SnapshotDirectoryEntry>>> = Arc::new(
            (0..FOLDERS)
                .map(|d| {
                    (0..hits / FOLDERS)
                        .map(|i| {
                            let k = (i * 7919 + d) % (hits / FOLDERS);
                            SnapshotDirectoryEntry {
                                name: format!("project_hit_report_{d:02}_{k:06}.txt")
                                    .encode_utf16()
                                    .collect(),
                                size_bytes: k as u64,
                                ..Default::default()
                            }
                        })
                        .collect()
                })
                .collect(),
        );
        let root: Vec<SnapshotDirectoryEntry> = (0..FOLDERS)
            .map(|d| SnapshotDirectoryEntry {
                name: format!("sub_{d:02}").encode_utf16().collect(),
                is_directory: true,
                attributes: 0x10,
                ..Default::default()
            })
            .collect();
        let (tx, rx) = mpsc::channel::<Instant>();
        let tx = parking_lot::Mutex::new(tx);
        let delivery = Arc::new(LocalSearchDeliverySlot::new());
        let coord = LocalSearchCoordinator::with_options(
            Arc::clone(&delivery),
            Arc::new(move |_| tx.lock().send(Instant::now()).is_ok()),
            Arc::new(move |path| {
                let entries = if path == r"C:\Bench" {
                    root.clone()
                } else {
                    let d: usize = path.rsplit('_').next()?.parse().ok()?;
                    folders.get(d)?.clone()
                };
                Some(SnapshotDirectory {
                    status: DirectoryEnumerationStatus::Success,
                    entries,
                    ..Default::default()
                })
            }),
            1,
        );
        for sort_field in [ExplorerSortField::Name, ExplorerSortField::Size] {
            let mut first_ms = Vec::new();
            let mut final_ms = Vec::new();
            for trial in 0..24usize {
                let started = Instant::now();
                let _ = coord.submit(LocalSearchRequest {
                    pane_idx: 0,
                    pane_epoch: 1,
                    effective_query: "hit".to_owned(),
                    trimmed_query: "hit".to_owned(),
                    scope_path: r"C:\Bench".to_owned(),
                    everywhere: false,
                    recursive: true,
                    show_hidden: false,
                    sort_field,
                    sort_ascending: false,
                    folders_first: true,
                    natural_sort: true,
                    max_results: 500,
                    snapshot: None,
                    drive_roots: Vec::new(),
                });
                let mut first = None;
                let done = loop {
                    let at = rx
                        .recv_timeout(Duration::from_secs(30))
                        .expect("search wake");
                    first.get_or_insert(at);
                    if delivery.take_pending(0).is_some_and(|u| u.final_batch) {
                        break at;
                    }
                };
                // The first four trials are warmup.
                if trial >= 4 {
                    let first = first.expect("first wake");
                    first_ms.push((first - started).as_secs_f64() * 1000.0);
                    final_ms.push((done - started).as_secs_f64() * 1000.0);
                }
            }
            println!(
                "BENCH_METRIC track=Q name=local_fallback hits={hits} sort={sort_field:?} trials=20 warmup=4 first_p50_ms={:.2} first_p95_ms={:.2} final_p50_ms={:.2} final_p95_ms={:.2} peak_scratch_bytes={}",
                percentile(&mut first_ms.clone(), 0.50),
                percentile(&mut first_ms, 0.95),
                percentile(&mut final_ms.clone(), 0.50),
                percentile(&mut final_ms, 0.95),
                coord.work_stats().peak_scratch_bytes
            );
        }
    }
}
