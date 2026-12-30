//! Gate 2 C4 empirical probes & regression tests for `ff-ui-core`:
//! - `NavigationLocation` & `parent_navigation_path` UNC edge cases
//! - `BatchRenamePlanner` / `mini_regex` edge cases
//! - `StorageTree` / `CushionTreemap` extreme geometries & CSR hit-test bounds

use ff_ui_core::file_ops::{
    BatchRenameCase, BatchRenameEntry, BatchRenameOptions, BatchRenameStageItem, RenameStep,
    build_phase2_rollback_steps, compute_batch_rename_plan, plan_two_phase_batch_rename,
};
use ff_ui_core::navigation::{
    NavigationLocation, NavigationWorkspace, parent_navigation_path, parse_navigation_path,
};
use ff_ui_core::storage::{
    CushionTreemap, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, StorageNode, StorageTree,
    TreemapLayoutOptions,
};

fn make_flat_tree(sizes: &[u64]) -> StorageTree {
    let mut tree = StorageTree::new();
    tree.root_path = r"C:\Extreme".to_owned();
    let (r_off, r_len) = tree.append_name("Extreme");
    tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: sizes.len() as u32,
        name_offset: r_off,
        name_len: r_len,
        flags: K_STORAGE_FLAG_DIR,
        ..Default::default()
    });
    for (i, &sz) in sizes.iter().enumerate() {
        let name = format!("f_{i}.bin");
        let (off, len) = tree.append_name(&name);
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: off,
            name_len: len,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: sz,
            allocated_bytes: sz,
            ..Default::default()
        });
    }
    tree.finalize_rollups_at(false, 0);
    tree
}

#[test]
fn c4_navigation_location_and_drive_roots() {
    let home = NavigationLocation::home();
    assert!(home.is_home());
    assert!(!home.is_file_system());
    assert_eq!(home.path(), "");

    assert_eq!(parent_navigation_path(""), None);
    assert_eq!(parent_navigation_path(r"C:\"), Some(String::new()));
    assert_eq!(
        parent_navigation_path(r"C:\Folder"),
        Some(r"C:\".to_owned())
    );
    assert_eq!(parent_navigation_path(r"\\?\C:\"), Some(String::new()));
    assert_eq!(
        parent_navigation_path(r"\\?\C:\Folder"),
        Some(r"\\?\C:\".to_owned())
    );

    let parsed_unc = parse_navigation_path(r"\\server\share\sub\");
    assert!(parsed_unc.error.is_empty());
    assert_eq!(parsed_unc.path, r"\\server\share\sub");

    for (typed, opened) in [
        ("d:", r"d:\"),
        (r"C:\", r"C:\"),
        (r"C:\Users\..", r"C:\"),
        (r"C:\..\..\Users", r"C:\Users"),
        (r"C:\Users\.\Public\", r"C:\Users\Public"),
        (r"C:\\Users//Public", r"C:\Users\Public"),
        (r"C:\a...\..b", r"C:\a...\..b"),
        (r"\\server\share\", r"\\server\share"),
        (r"\\server\share\..\..\sub", r"\\server\share\sub"),
        (r"\\server", r"\\server"),
        (r"\\?\C:\a\..", r"\\?\C:\a\.."),
    ] {
        let parsed = parse_navigation_path(typed);
        assert_eq!((parsed.path.as_str(), parsed.error.as_str()), (opened, ""));
    }
    assert!(!parse_navigation_path("d:sub").error.is_empty());

    let parsed_ext_unc = parse_navigation_path(r"\\?\UNC\server\share\sub");
    assert!(parsed_ext_unc.error.is_empty());

    let ws = NavigationWorkspace::new(r"\\?\UNC\server\share\sub");
    let crumbs = ws.breadcrumbs();
    assert_eq!(crumbs.len(), 3);
    assert_eq!(crumbs[0].label, "This PC");
    assert_eq!(crumbs[1].label, "share");
    assert_eq!(crumbs[1].path, r"\\?\UNC\server\share");
    assert_eq!(crumbs[2].label, "sub");
    assert_eq!(crumbs[2].path, r"\\?\UNC\server\share\sub");
}

#[test]
fn c4_parent_navigation_path_unc_share_root_must_return_this_pc() {
    assert_eq!(
        parent_navigation_path(r"\\server\share"),
        Some(String::new()),
        "UNC share root `\\\\server\\share` parent must be Some(\"\") (This PC)"
    );
    assert_eq!(
        parent_navigation_path(r"\\server\share\"),
        Some(String::new()),
        "UNC share root with trailing slash parent must be Some(\"\") (This PC)"
    );
    assert_eq!(
        parent_navigation_path(r"\\?\UNC\server\share"),
        Some(String::new()),
        "Extended UNC share root parent must be Some(\"\") (This PC)"
    );
}

#[test]
fn c4_parent_navigation_path_unc_subfolder_must_return_share_root() {
    assert_eq!(
        parent_navigation_path(r"\\server\share\sub"),
        Some(r"\\server\share".to_owned()),
        "UNC subfolder `\\\\server\\share\\sub` parent must be `\\\\server\\share`"
    );
    assert_eq!(
        parent_navigation_path(r"\\?\UNC\server\share\sub"),
        Some(r"\\?\UNC\server\share".to_owned()),
        "Extended UNC subfolder parent must be `\\\\?\\UNC\\server\\share`"
    );
    assert_eq!(
        parent_navigation_path(r"\\server\share\sub\deep"),
        Some(r"\\server\share\sub".to_owned())
    );
    assert_eq!(
        parent_navigation_path(r"\\?\UNC\server\share\sub\deep"),
        Some(r"\\?\UNC\server\share\sub".to_owned())
    );
}

#[test]
fn c4_batch_rename_non_capturing_group_must_not_shift_capture_indices() {
    let opts = BatchRenameOptions {
        find_text: "(?:foo)(bar)".to_owned(),
        replace_text: "$1".to_owned(),
        use_regex: true,
        case_sensitive: true,
        ..Default::default()
    };
    let plan = compute_batch_rename_plan(
        &[r"C:\dir\foobar.txt".to_owned()],
        &opts,
        |_| false,
        |_| false,
    );
    assert!(!plan[0].has_error);
    assert_eq!(
        plan[0].proposed_name, "bar.txt",
        "Non-capturing `(?:foo)` must not consume `$1` capture index"
    );
}

#[test]
fn c4_batch_rename_regex_classes_empty_captures_bounds_and_rollback() {
    let mut opts = BatchRenameOptions {
        find_text: "[-a]+".to_owned(),
        replace_text: "_".to_owned(),
        use_regex: true,
        case_sensitive: true,
        ..Default::default()
    };
    let plan_hyphen = compute_batch_rename_plan(
        &[r"C:\dir\a-b-a.txt".to_owned()],
        &opts,
        |_| false,
        |_| false,
    );
    assert!(!plan_hyphen[0].has_error);
    assert_eq!(plan_hyphen[0].proposed_name, "_b_.txt");

    opts.find_text = "[a-]+".to_owned();
    let plan_trail_hyphen = compute_batch_rename_plan(
        &[r"C:\dir\a-b-a.txt".to_owned()],
        &opts,
        |_| false,
        |_| false,
    );
    assert!(!plan_trail_hyphen[0].has_error);
    assert_eq!(plan_trail_hyphen[0].proposed_name, "_b_.txt");

    opts.find_text = r"(\d+)".to_owned();
    opts.replace_text = "[$0-$&]".to_owned();
    let plan_d0 = compute_batch_rename_plan(
        &[r"C:\dir\img42.txt".to_owned()],
        &opts,
        |_| false,
        |_| false,
    );
    assert!(!plan_d0[0].has_error);
    assert_eq!(plan_d0[0].proposed_name, "img[42-42].txt");

    opts.find_text = "(foo)?(bar)".to_owned();
    opts.replace_text = "[$1-$2]".to_owned();
    let plan_empty_cap =
        compute_batch_rename_plan(&[r"C:\dir\bar.txt".to_owned()], &opts, |_| false, |_| false);
    assert!(!plan_empty_cap[0].has_error);
    assert_eq!(plan_empty_cap[0].proposed_name, "[-bar].txt");

    // Nullable and exponential-backtracking patterns stay bounded
    opts.find_text = "(a*)*".to_owned();
    opts.replace_text = "X".to_owned();
    let plan_nullable =
        compute_batch_rename_plan(&[r"C:\dir\b.txt".to_owned()], &opts, |_| false, |_| false);
    assert!(!plan_nullable[0].has_error);

    opts.find_text = "(a+)+b".to_owned();
    opts.replace_text = "Z".to_owned();
    let plan_redos = compute_batch_rename_plan(
        &[format!(r"C:\dir\{}c.txt", "a".repeat(25))],
        &opts,
        |_| false,
        |_| false,
    );
    assert!(!plan_redos[0].has_error);

    // Case-only rename against case-insensitive disk probe
    let case_opts = BatchRenameOptions {
        case_transform: BatchRenameCase::Uppercase,
        ..Default::default()
    };
    let case_plan = compute_batch_rename_plan(
        &[r"C:\dir\foo.txt".to_owned()],
        &case_opts,
        |_| false,
        |p| p.eq_ignore_ascii_case(r"C:\dir\foo.txt"),
    );
    assert!(!case_plan[0].has_error);
    assert!(case_plan[0].changed);
    assert_eq!(case_plan[0].proposed_name, "FOO.txt");

    // Collision chain detection
    let chain_plan = compute_batch_rename_plan(
        &[
            r"C:\dir\a.txt".to_owned(),
            r"C:\dir\b.txt".to_owned(),
            r"C:\dir\c.txt".to_owned(),
        ],
        &BatchRenameOptions {
            find_text: "a".to_owned(),
            replace_text: "b".to_owned(),
            ..Default::default()
        },
        |_| false,
        |_| false,
    );
    assert!(chain_plan[0].has_error);
    assert!(chain_plan[1].has_error);

    // Valid 3-way swap/chain staging + Phase 2 rollback when step 3 fails (`committed_count = 2`)
    let valid_entries = vec![
        BatchRenameEntry {
            source_path: r"C:\dir\a.txt".to_owned(),
            original_name: "a.txt".to_owned(),
            proposed_name: "b.txt".to_owned(),
            changed: true,
            has_error: false,
            error_reason: String::new(),
        },
        BatchRenameEntry {
            source_path: r"C:\dir\b.txt".to_owned(),
            original_name: "b.txt".to_owned(),
            proposed_name: "c.txt".to_owned(),
            changed: true,
            has_error: false,
            error_reason: String::new(),
        },
        BatchRenameEntry {
            source_path: r"C:\dir\c.txt".to_owned(),
            original_name: "c.txt".to_owned(),
            proposed_name: "a.txt".to_owned(),
            changed: true,
            has_error: false,
            error_reason: String::new(),
        },
    ];
    let staged: Vec<BatchRenameStageItem> =
        plan_two_phase_batch_rename(&valid_entries, 999, 1, |_| false).expect("staged");
    assert_eq!(staged.len(), 3);
    let rb: Vec<RenameStep> = build_phase2_rollback_steps(&staged, 2);
    assert_eq!(rb.len(), 5);
    assert_eq!(rb[0].from, r"C:\dir\c.txt");
    assert_eq!(rb[0].to, staged[1].staging_path);
    assert_eq!(rb[1].from, r"C:\dir\b.txt");
    assert_eq!(rb[1].to, staged[0].staging_path);
    assert_eq!(rb[2].from, staged[2].staging_path);
    assert_eq!(rb[2].to, r"C:\dir\c.txt");
}

#[test]
fn c4_storage_treemap_zero_1x1_overflow_and_10k_siblings() {
    // 1. 0-byte files only
    let zero_tree = make_flat_tree(&[0, 0, 0, 0]);
    assert_eq!(zero_tree.nodes[0].file_count, 4);
    assert_eq!(zero_tree.nodes[0].logical_bytes, 0);
    assert!(zero_tree.top_largest_files.is_empty());

    let mut tm = CushionTreemap::new();
    tm.build_layout(
        &zero_tree,
        &TreemapLayoutOptions {
            width: 400.0,
            height: 300.0,
            ..Default::default()
        },
    );
    assert!(tm.leaf_tiles().is_empty());
    assert!(!tm.hit_test(10.0, 10.0).hit);

    // 2. 0x0 and NaN viewport dimensions
    let normal_tree = make_flat_tree(&[1024, 2048]);
    for (w, h) in [(0.0, 0.0), (-10.0, 50.0), (f32::NAN, 100.0)] {
        tm.build_layout(
            &normal_tree,
            &TreemapLayoutOptions {
                width: w,
                height: h,
                ..Default::default()
            },
        );
        assert!(tm.leaf_tiles().is_empty());
        assert!(!tm.hit_test(0.0, 0.0).hit);
        assert!(!tm.hit_test(f32::NAN, f32::NAN).hit);
        let (buf, rw, rh) =
            tm.render_to_bgra_buffer(&normal_tree, &TreemapLayoutOptions::default());
        assert!(buf.is_empty() && rw == 0 && rh == 0);
    }

    // 3. 1x1 viewport
    let opts_1x1 = TreemapLayoutOptions {
        width: 1.0,
        height: 1.0,
        ..Default::default()
    };
    tm.build_layout(&normal_tree, &opts_1x1);
    assert_eq!(tm.leaf_tiles().len(), 1);
    assert!(tm.leaf_tiles()[0].is_aggregated);
    assert_eq!(tm.leaf_tiles()[0].aggregated_count, 2);
    assert!(tm.hit_test(0.5, 0.5).hit);
    assert!(tm.hit_test(0.999, 0.999).hit);
    assert!(!tm.hit_test(1.0, 0.5).hit);
    assert!(!tm.hit_test(-0.001, 0.5).hit);
    assert!(!tm.hit_test(f32::NAN, 0.5).hit);
    let (buf1, w1, h1) = tm.render_to_bgra_buffer(&normal_tree, &opts_1x1);
    assert_eq!((w1, h1, buf1.len()), (1, 1, 1));

    // 4. u64::MAX overflow rollups
    let max_tree = make_flat_tree(&[u64::MAX, u64::MAX]);
    assert_eq!(max_tree.nodes[0].logical_bytes, u64::MAX);
    assert_eq!(max_tree.nodes[0].allocated_bytes, u64::MAX);
    let opts_max = TreemapLayoutOptions {
        width: 200.0,
        height: 100.0,
        ..Default::default()
    };
    tm.build_layout(&max_tree, &opts_max);
    assert_eq!(tm.leaf_tiles().len(), 2);
    for t in tm.leaf_tiles() {
        assert!(t.rect.width().is_finite() && t.rect.height().is_finite());
        assert!((t.rect.width() - 100.0).abs() < 1.0);
    }
    let (buf_max, wm, hm) = tm.render_to_bgra_buffer(&max_tree, &opts_max);
    assert_eq!((wm, hm, buf_max.len()), (200, 100, 20_000));

    // 5. 10,000 sibling files (plus a few 0-byte files mixed in)
    let mut sizes_10k = vec![1000u64; 10_000];
    sizes_10k.extend([0, 0, 0]);
    let tree_10k = make_flat_tree(&sizes_10k);
    assert_eq!(tree_10k.nodes[0].file_count, 10_003);
    let opts_10k = TreemapLayoutOptions {
        width: 1200.0,
        height: 800.0,
        ..Default::default()
    };
    tm.build_layout(&tree_10k, &opts_10k);
    assert!(!tm.leaf_tiles().is_empty());
    for tile in tm.leaf_tiles() {
        assert!(tile.rect.left >= -0.01 && tile.rect.top >= -0.01);
        assert!(tile.rect.right <= 1200.01 && tile.rect.bottom <= 800.01);
        let cx = (tile.rect.left + tile.rect.right) * 0.5;
        let cy = (tile.rect.top + tile.rect.bottom) * 0.5;
        let hit = tm.hit_test(cx, cy);
        assert!(
            hit.hit,
            "Center ({cx}, {cy}) of tile {:?} missed hit_test",
            tile.rect
        );
        assert_eq!(hit.node_idx, tile.node_idx);
    }
}

#[test]
fn c4_treemap_csr_grid_cell_boundary_hit_test_must_not_miss_contained_points() {
    // At width = 6400.0, CSR cell width = 100.0.
    // Sorted descending, tile 0 has weight 62_000_005 -> width = 6200.0005 (`right = 6200.0005`).
    // Because `build_spatial_grid` computes `gx1 = floor((r.right - 0.001) * 64 / 6400) = 61`,
    // tile 0 is omitted from cell gx=62 even though it covers [6200.0, 6200.0005).
    let csr_tree = make_flat_tree(&[62_000_005, 1_999_995]);
    let mut tm = CushionTreemap::new();
    tm.build_layout(
        &csr_tree,
        &TreemapLayoutOptions {
            width: 6400.0,
            height: 100.0,
            ..Default::default()
        },
    );
    assert_eq!(tm.leaf_tiles().len(), 2);
    let t0 = tm.leaf_tiles()[0];
    assert!(
        t0.rect.right > 6200.0 && t0.rect.right < 6200.001,
        "unexpected rect {:?}",
        t0.rect
    );
    let probe_x = 6200.0 + (t0.rect.right - 6200.0) * 0.5;
    assert!(t0.rect.contains(probe_x, 50.0));
    let hit = tm.hit_test(probe_x, 50.0);
    assert!(
        hit.hit && hit.node_idx == t0.node_idx,
        "CSR spatial grid missed point ({probe_x}, 50.0) contained in tile {:?}",
        t0.rect
    );
}
