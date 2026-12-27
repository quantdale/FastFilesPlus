//! GUARDRAIL #2 differential test comparing 4-wide SSE2 + multi-threaded
//! `ff_ui_win32::treemap_simd` against the pure-safe scalar reference
//! `ff_ui_core::storage::CushionTreemap::render_to_bgra_buffer`.

use ff_ui_core::storage::{
    CushionTreemap, K_STORAGE_CATEGORY_ARCHIVES, K_STORAGE_CATEGORY_AUDIO, K_STORAGE_CATEGORY_CODE,
    K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_CATEGORY_IMAGES, K_STORAGE_CATEGORY_OTHER,
    K_STORAGE_CATEGORY_VIDEOS, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_DIR, StorageNode,
    StorageTree, TreemapLayoutOptions,
};
use ff_ui_win32::treemap_simd::{render_treemap_into_bgra_bytes, render_treemap_to_bgra_u32};

fn build_varied_tree(num_dirs: usize, files_per_dir: usize) -> StorageTree {
    let mut tree = StorageTree::new();
    tree.root_path = r"C:\".to_owned();
    let (r_off, r_len) = tree.append_name("C:");
    tree.nodes.push(StorageNode {
        parent_idx: u32::MAX,
        first_child_idx: 1,
        child_count: num_dirs as u32,
        name_offset: r_off,
        name_len: r_len,
        flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
        ..Default::default()
    });

    let exts: &[(&str, u8)] = &[
        (".mp4", K_STORAGE_CATEGORY_VIDEOS),
        (".png", K_STORAGE_CATEGORY_IMAGES),
        (".flac", K_STORAGE_CATEGORY_AUDIO),
        (".pdf", K_STORAGE_CATEGORY_DOCUMENTS),
        (".rs", K_STORAGE_CATEGORY_CODE),
        (".zip", K_STORAGE_CATEGORY_ARCHIVES),
        ("", K_STORAGE_CATEGORY_OTHER),
    ];

    let base = (1 + num_dirs) as u32;
    for d in 0..num_dirs {
        let (off, len) = tree.append_name(&format!("folder_{d:03}"));
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: base + (d * files_per_dir) as u32,
            child_count: files_per_dir as u32,
            name_offset: off,
            name_len: len,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
    }

    for d in 0..num_dirs {
        for f in 0..files_per_dir {
            let (ext, cat) = exts[(d * 7 + f) % exts.len()];
            let name = if ext.is_empty() {
                format!("README_{d}_{f}")
            } else {
                format!("asset_{d:03}_{f:03}{ext}")
            };
            let (off, len) = tree.append_name(&name);
            let ext_id = if ext.is_empty() {
                0
            } else {
                tree.intern_extension(ext)
            };
            // Include huge files alongside tiny files so both large tiles, 1px tiles,
            // and sub-pixel aggregated tiles are exercised.
            let bytes = if f == 0 {
                ((d + 1) as u64) * 500_000
            } else if f % 5 == 0 {
                128
            } else {
                ((d + 1) as u64) * ((f + 1) as u64) * 1_024
            };
            tree.nodes.push(StorageNode {
                parent_idx: (1 + d) as u32,
                name_offset: off,
                name_len: len,
                ext_id,
                category_index: cat,
                flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                logical_bytes: bytes,
                allocated_bytes: bytes.next_multiple_of(4096),
                file_count: 1,
                ..Default::default()
            });
        }
    }

    tree.finalize_rollups_at(false, 134_100_000_000_000_000);
    tree
}

fn assert_pixels_match(
    label: &str,
    scalar: &[u32],
    simd_u32: &[u32],
    simd_bytes: &[u8],
    w: u32,
    h: u32,
) {
    let expected_len = (w as usize) * (h as usize);
    assert_eq!(scalar.len(), expected_len, "{label}: scalar len");
    assert_eq!(simd_u32.len(), expected_len, "{label}: simd u32 len");
    assert_eq!(
        simd_bytes.len(),
        expected_len * 4,
        "{label}: simd bytes len"
    );

    for (idx, (&s_px, &v_px)) in scalar.iter().zip(simd_u32.iter()).enumerate() {
        let s_le = s_px.to_le_bytes();
        let v_le = v_px.to_le_bytes();
        let b_le = &simd_bytes[idx * 4..idx * 4 + 4];

        // Byte API must match u32 API bit-for-bit.
        assert_eq!(
            v_le.as_slice(),
            b_le,
            "{label}: byte vs u32 mismatch at pixel {idx} ({}, {})",
            idx % (w as usize),
            idx / (w as usize)
        );

        // Exact opaque alpha = 255.
        assert_eq!(v_le[3], 255, "{label}: alpha != 255 at pixel {idx}");
        assert_eq!(s_le[3], 255, "{label}: scalar alpha != 255 at pixel {idx}");

        for ch in 0..4 {
            let diff = s_le[ch].abs_diff(v_le[ch]);
            assert!(
                diff <= 1,
                "{label}: channel {ch} diff {diff} > 1 at pixel ({}, {}): scalar={s_le:?}, simd={v_le:?}",
                idx % (w as usize),
                idx / (w as usize)
            );
        }
    }
}

fn verify_case(label: &str, tree: &StorageTree, opts: &TreemapLayoutOptions) {
    let mut treemap = CushionTreemap::new();
    treemap.build_layout(tree, opts);

    let (scalar, sw, sh) = treemap.render_to_bgra_buffer(tree, opts);
    let (simd_u32, vw, vh) = render_treemap_to_bgra_u32(&treemap, tree, opts);
    let mut simd_bytes = Vec::new();
    let (bw, bh) = render_treemap_into_bgra_bytes(&treemap, tree, opts, &mut simd_bytes);

    assert_eq!((sw, sh), (vw, vh), "{label}: u32 dimensions");
    assert_eq!((sw, sh), (bw, bh), "{label}: byte dimensions");
    assert_pixels_match(label, &scalar, &simd_u32, &simd_bytes, sw, sh);
}

#[test]
fn differential_odd_and_standard_dimensions() {
    let tree = build_varied_tree(24, 30);
    let dims: &[(u32, u32)] = &[
        (1, 1),
        (3, 5),
        (7, 9),
        (13, 17),
        (127, 63),
        (333, 251),
        (1919, 1081),
        (1920, 1080),
    ];

    for &(w, h) in dims {
        let opts = TreemapLayoutOptions {
            width: w as f32,
            height: h as f32,
            dark_theme: true,
            show_folder_headers: true,
            ..Default::default()
        };
        verify_case(&format!("dim_{w}x{h}"), &tree, &opts);
    }
}

#[test]
fn differential_modes_headers_themes_spotlight_and_tiny_tiles() {
    let tree = build_varied_tree(40, 40);
    let mp4_ext_id = tree
        .extensions
        .iter()
        .position(|e| e == ".mp4")
        .expect("mp4 ext") as u16;

    // Exercise 1px tiles and sub-pixel aggregated tiles.
    let tiny_opts = TreemapLayoutOptions {
        width: 197.0,
        height: 149.0,
        min_tile_dim_px: 1.0,
        min_tile_area_px: 1.0,
        show_folder_headers: true,
        dark_theme: true,
        ..Default::default()
    };
    verify_case("tiny_1px_tiles", &tree, &tiny_opts);

    let agg_opts = TreemapLayoutOptions {
        width: 197.0,
        height: 149.0,
        min_tile_dim_px: 8.0,
        min_tile_area_px: 64.0,
        show_folder_headers: false,
        dark_theme: false,
        ..Default::default()
    };
    verify_case("aggregated_tiles_light", &tree, &agg_opts);

    for &dark_theme in &[true, false] {
        for &show_folder_headers in &[false, true] {
            for &colorblind_safe in &[false, true] {
                for &color_by_extension in &[false, true] {
                    let opts = TreemapLayoutOptions {
                        width: 333.0,
                        height: 251.0,
                        dark_theme,
                        show_folder_headers,
                        colorblind_safe,
                        color_by_extension,
                        ..Default::default()
                    };
                    verify_case(
                        &format!(
                            "mode_dark={dark_theme}_hdr={show_folder_headers}_cb={colorblind_safe}_ext={color_by_extension}"
                        ),
                        &tree,
                        &opts,
                    );
                }
            }
        }
    }

    // Spotlight by extension (dark + light + colorblind).
    for &(dark_theme, colorblind_safe) in &[(true, false), (false, false), (true, true)] {
        let opts = TreemapLayoutOptions {
            width: 333.0,
            height: 251.0,
            dark_theme,
            colorblind_safe,
            highlight_ext_id: mp4_ext_id,
            ..Default::default()
        };
        verify_case(
            &format!("spotlight_ext_dark={dark_theme}_cb={colorblind_safe}"),
            &tree,
            &opts,
        );
    }

    // Spotlight by category (dark + light + colorblind).
    for &(dark_theme, colorblind_safe) in &[(true, false), (false, false), (false, true)] {
        let opts = TreemapLayoutOptions {
            width: 333.0,
            height: 251.0,
            dark_theme,
            colorblind_safe,
            highlight_category: K_STORAGE_CATEGORY_CODE as i8,
            ..Default::default()
        };
        verify_case(
            &format!("spotlight_cat_dark={dark_theme}_cb={colorblind_safe}"),
            &tree,
            &opts,
        );
    }
}

#[test]
fn differential_empty_and_zero_dimension_trees() {
    let empty_tree = StorageTree::new();
    let zero_opts = TreemapLayoutOptions {
        width: 0.0,
        height: 0.0,
        ..Default::default()
    };
    verify_case("zero_dim", &empty_tree, &zero_opts);

    let mut treemap = CushionTreemap::new();
    let empty_opts = TreemapLayoutOptions {
        width: 13.0,
        height: 17.0,
        dark_theme: true,
        ..Default::default()
    };
    treemap.build_layout(&empty_tree, &empty_opts);
    let (scalar, sw, sh) = treemap.render_to_bgra_buffer(&empty_tree, &empty_opts);
    let (simd_u32, vw, vh) = render_treemap_to_bgra_u32(&treemap, &empty_tree, &empty_opts);
    let mut simd_bytes = Vec::new();
    let (bw, bh) =
        render_treemap_into_bgra_bytes(&treemap, &empty_tree, &empty_opts, &mut simd_bytes);
    assert_eq!((sw, sh), (vw, vh));
    assert_eq!((sw, sh), (bw, bh));
    assert_pixels_match("empty_tree", &scalar, &simd_u32, &simd_bytes, sw, sh);
}
