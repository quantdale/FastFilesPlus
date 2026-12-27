//! Repeatable Phase-1 performance campaign benchmarks for `ff-ui-core`
//! (StorageTree, CushionTreemap, TreemapLayout, CategoryEngine, StorageRanking,
//! SnapshotPathLookup, IconLru).
//!
//! Run with:
//! `cargo test --profile release-test -p ff-ui-core --test perf_ui_core_bench -- --ignored --nocapture`

use std::collections::BTreeMap;
use std::time::Instant;

use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, SnapshotDirectory, SnapshotDirectoryEntry,
};
use ff_ui_core::seams::icon_lru::IconLru;
use ff_ui_core::seams::snapshot_path_lookup::find_snapshot_directory;
use ff_ui_core::seams::storage_ranking::{
    normalize_storage_ranking_scope, rank_known_storage_snapshot,
};
use ff_ui_core::seams::treemap_layout::{TreemapNode, layout_treemap};
use ff_ui_core::storage::{
    CategoryEngine, CushionTreemap, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR,
    StorageNode, StorageTree, TreemapLayoutOptions,
};

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn build_synthetic_storage_tree(num_dirs: usize, files_per_dir: usize) -> StorageTree {
    let mut tree = StorageTree::new();
    tree.root_path = r"C:\".to_owned();
    let total_nodes = 1 + num_dirs + num_dirs * files_per_dir;
    tree.nodes.reserve(total_nodes);
    tree.name_pool.reserve(total_nodes * 18);

    // Root node 0
    let (off, len) = tree.append_name("C:");
    tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: num_dirs as u32,
        name_offset: off,
        name_len: len,
        ext_id: 0,
        category_index: 0,
        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
        ..StorageNode::default()
    });

    // Directory nodes 1..=num_dirs
    let first_file_base = (1 + num_dirs) as u32;
    for d in 0..num_dirs {
        let (noff, nlen) = tree.append_name(&format!("folder_{d:04}"));
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: first_file_base + (d * files_per_dir) as u32,
            child_count: files_per_dir as u32,
            name_offset: noff,
            name_len: nlen,
            ext_id: 0,
            category_index: 0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..StorageNode::default()
        });
    }

    // 600 distinct realistic extensions (triggers realistic O(E) interning behavior)
    let base_exts = [
        "rs", "toml", "dll", "exe", "png", "jpg", "mp4", "pdf", "json", "log", "txt", "zip", "cpp",
        "h", "py", "ts", "md", "yaml", "xml", "dat", "bin", "sys", "pdb", "lib",
    ];
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    for d in 0..num_dirs {
        let parent_idx = (1 + d) as u32;
        for f in 0..files_per_dir {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let name = if f % 5 == 0 {
                format!("asset_{d:04}_{f:03}.ext{:03}", (state >> 20) % 600)
            } else {
                let ext = base_exts[((state >> 20) as usize) % base_exts.len()];
                format!("file_{d:04}_{f:03}.{ext}")
            };
            let (noff, nlen) = tree.append_name(&name);
            let ext_lower = StorageTree::extract_lower_extension(&name);
            let ext_id = tree.intern_extension(&ext_lower);
            let cat = StorageTree::classify_extension(&ext_lower);
            let sz = 1024 + ((state >> 32) & 0x00FF_FFFF);
            tree.nodes.push(StorageNode {
                parent_idx,
                first_child_idx: 0,
                child_count: 0,
                name_offset: noff,
                name_len: nlen,
                ext_id,
                category_index: cat,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: sz,
                allocated_bytes: (sz + 4095) & !4095,
                file_count: 1,
                folder_count: 0,
                modified_time: 134_100_000_000_000_000,
            });
        }
    }
    tree
}

#[test]
#[ignore]
fn bench_ui_core_storage_and_seams() {
    // 1. StorageTree construction + finalize_rollups_at on 250k nodes (5 runs)
    const NUM_DIRS: usize = 2500;
    const FILES_PER_DIR: usize = 100;
    let mut build_ms = Vec::with_capacity(5);
    let mut rollup_ms = Vec::with_capacity(5);
    let mut built_tree = None;
    for _ in 0..5 {
        let t_b = Instant::now();
        let mut tree = build_synthetic_storage_tree(NUM_DIRS, FILES_PER_DIR);
        build_ms.push(t_b.elapsed().as_secs_f64() * 1000.0);

        let t_r = Instant::now();
        tree.finalize_rollups_at(false, 134_100_000_000_000_000);
        rollup_ms.push(t_r.elapsed().as_secs_f64() * 1000.0);
        built_tree = Some(tree);
    }
    let tree = built_tree.expect("tree");
    println!(
        "BENCH_METRIC track=C name=storage_tree_build_250k median_ms={:.2} nodes={} exts={}",
        median(&mut build_ms),
        tree.nodes.len(),
        tree.extensions.len()
    );
    println!(
        "BENCH_METRIC track=C name=storage_tree_finalize_rollups_250k median_ms={:.2}",
        median(&mut rollup_ms)
    );

    // 2. CushionTreemap layout + 1920x1080 BGRA render + 100k hit tests (5 runs)
    let opts = TreemapLayoutOptions {
        width: 1920.0,
        height: 1080.0,
        color_by_extension: true,
        show_folder_headers: true,
        ..TreemapLayoutOptions::default()
    };
    let mut layout_ms = Vec::with_capacity(5);
    let mut render_ms = Vec::with_capacity(5);
    let mut hit_ms = Vec::with_capacity(5);
    let mut treemap = CushionTreemap::new();
    for _ in 0..5 {
        let t_l = Instant::now();
        treemap.build_layout(&tree, &opts);
        layout_ms.push(t_l.elapsed().as_secs_f64() * 1000.0);

        let t_r = Instant::now();
        let buf = treemap.render_to_bgra_buffer(&tree, &opts);
        assert_eq!(buf.0.len(), 1920 * 1080);
        render_ms.push(t_r.elapsed().as_secs_f64() * 1000.0);

        let t_h = Instant::now();
        let mut hits = 0usize;
        for i in 0..100_000u32 {
            let x = ((i * 73) % 1920) as f32 + 0.5;
            let y = ((i * 41) % 1080) as f32 + 0.5;
            if treemap.hit_test(x, y).hit {
                hits += 1;
            }
        }
        assert!(hits > 0);
        hit_ms.push(t_h.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=C name=cushion_treemap_layout_250k median_ms={:.2} tiles={}",
        median(&mut layout_ms),
        treemap.leaf_tiles().len()
    );
    println!(
        "BENCH_METRIC track=C name=cushion_treemap_render_1080p median_ms={:.2}",
        median(&mut render_ms)
    );
    println!(
        "BENCH_METRIC track=C name=cushion_treemap_hit_test_100k median_ms={:.2}",
        median(&mut hit_ms)
    );

    // 3. seams::treemap_layout::layout_treemap on 10,000-child directory (5 runs)
    let mut seam_nodes_template = Vec::with_capacity(10_001);
    let children_indices: Vec<usize> = (1..=10_000).collect();
    seam_nodes_template.push(TreemapNode {
        parent: None,
        name: "root".to_owned(),
        size_bytes: 0,
        total_size_bytes: 0,
        is_directory: true,
        children: children_indices.clone(),
        ..TreemapNode::default()
    });
    for i in 1..=10_000usize {
        let sz = ((10_001 - i) as u64) * 1024;
        seam_nodes_template.push(TreemapNode {
            parent: Some(0),
            name: format!("item_{i}.bin"),
            size_bytes: sz,
            total_size_bytes: sz,
            is_directory: false,
            children: Vec::new(),
            ..TreemapNode::default()
        });
    }
    let mut seam_tm_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let mut seam_nodes = seam_nodes_template.clone();
        let mut rects = Vec::new();
        let t = Instant::now();
        layout_treemap(
            &mut seam_nodes,
            &mut rects,
            0.0,
            0.0,
            1920.0,
            1080.0,
            &children_indices,
            0,
            false,
        );
        assert!(!rects.is_empty());
        seam_tm_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=C name=seam_treemap_layout_10k median_ms={:.2}",
        median(&mut seam_tm_ms)
    );

    // 4. CategoryEngine::matches on 300k filenames (5 runs)
    let cat_engine = CategoryEngine::new();
    let sample_names: Vec<String> = (0..300_000)
        .map(|i| match i % 10 {
            0 => format!("movie_{i}.MP4"),
            1 => format!("song_{i}.flac"),
            2 => format!("photo_{i}.PNG"),
            3 => format!("report_{i}.pdf"),
            4 => format!("archive_{i}.7z"),
            5 => format!("tool_{i}.exe"),
            6 => format!("source_{i}.RS"),
            7 => format!("disk_{i}.vhdx"),
            8 => format!("rom_{i}.pak"),
            _ => format!("data_{i}.unknown"),
        })
        .collect();
    let mut cat_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        let mut matched = 0usize;
        for name in &sample_names {
            if cat_engine.matches(name, "development") {
                matched += 1;
            }
        }
        assert_eq!(matched, 30_000);
        cat_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=C name=category_engine_matches_300k median_ms={:.2}",
        median(&mut cat_ms)
    );

    // 5. rank_known_storage_snapshot on 200k files across 2,000 dirs (5 runs)
    let mut snapshot: BTreeMap<String, SnapshotDirectory> = BTreeMap::new();
    for d in 0..2000usize {
        let folder = format!(r"C:\Workspace\Group_{:02}\Folder_{d:04}", d % 20);
        let mut entries = Vec::with_capacity(100);
        for f in 0..100usize {
            entries.push(SnapshotDirectoryEntry {
                name: format!("file_{d:04}_{f:03}.dat").encode_utf16().collect(),
                size_bytes: ((d * 997 + f * 31) % 10_000_000) as u64,
                allocated_size_bytes: 4096,
                allocated_size_known: true,
                creation_time: 100,
                last_modified_time: 200,
                attributes: 0x20,
                is_directory: false,
                volume_row_id: 1,
                file_id_low: (d * 100 + f) as u64,
                parent_id_low: d as u64,
                ..SnapshotDirectoryEntry::default()
            });
        }
        snapshot.insert(
            folder,
            SnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                entries,
                ..SnapshotDirectory::default()
            },
        );
    }
    let scope = normalize_storage_ranking_scope(r"C:\Workspace").expect("scope");
    let mut rank_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        let resp = rank_known_storage_snapshot(&snapshot, &scope, || false);
        assert_eq!(resp.total_matched, 200_000);
        assert_eq!(resp.items.len(), 100);
        rank_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=C name=storage_ranking_200k median_ms={:.2}",
        median(&mut rank_ms)
    );

    // 6. find_snapshot_directory with mixed-case lookups (2,000 dirs, 20,000 lookups, 5 runs)
    let lookup_paths: Vec<String> = (0..2000)
        .map(|d| format!(r"c:\workspace\group_{:02}\folder_{d:04}", d % 20))
        .collect();
    let mut lookup_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        let mut found = 0usize;
        for i in 0..20_000 {
            if find_snapshot_directory(&snapshot, &lookup_paths[i % lookup_paths.len()]).is_some() {
                found += 1;
            }
        }
        assert_eq!(found, 20_000);
        lookup_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=C name=snapshot_path_lookup_20k_mixed_case median_ms={:.2}",
        median(&mut lookup_ms)
    );

    // 7. IconLru::touch (1,000,000 cache hits, 5 runs)
    let mut lru = IconLru::new();
    let keys: Vec<String> = (0..1024).map(|i| format!("icon_key_{i:04}")).collect();
    for k in &keys {
        lru.touch(k);
    }
    let mut lru_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        for i in 0..1_000_000 {
            lru.touch(&keys[i & 1023]);
        }
        lru_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "BENCH_METRIC track=C name=icon_lru_touch_1m_hits median_ms={:.2}",
        median(&mut lru_ms)
    );
}
