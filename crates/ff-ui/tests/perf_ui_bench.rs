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
