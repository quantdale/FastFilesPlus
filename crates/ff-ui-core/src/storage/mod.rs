//! Storage analysis flat-arena tree, cushion treemap, and extension category engine.

pub mod category_engine;
pub mod ranking;
mod shared;
pub mod tree;
pub mod treemap;

use std::collections::VecDeque;
use std::sync::Arc;

pub use category_engine::{CategoryDefinition, CategoryEngine, CategoryMatch};
pub use ranking::{
    K_DEFAULT_RANKING_LIMIT, K_MAX_STORAGE_CATEGORIES, K_RECENT_LARGE_MIN_BYTES,
    K_THIRTY_DAYS_FILETIME, RankedFolderEntry, StorageCategoryRule, StorageCategoryRuleset,
    StorageRankingKey, StorageRankingSnapshot, compute_storage_ranking_snapshot,
    compute_storage_ranking_snapshot_cancellable,
};
pub use shared::Shared;
pub use tree::{
    AllocationCoverage, CategorySummary, ExtensionSummary, K_STORAGE_CATEGORY_APPS,
    K_STORAGE_CATEGORY_ARCHIVES, K_STORAGE_CATEGORY_AUDIO, K_STORAGE_CATEGORY_CODE,
    K_STORAGE_CATEGORY_COUNT, K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_CATEGORY_GAMES,
    K_STORAGE_CATEGORY_IMAGES, K_STORAGE_CATEGORY_OTHER, K_STORAGE_CATEGORY_VIDEOS,
    K_STORAGE_CATEGORY_VMS, K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_ALLOCATED_PARTIAL,
    K_STORAGE_FLAG_CLOUD_PLACEHOLDER, K_STORAGE_FLAG_DIR, K_STORAGE_FLAG_HARD_LINK_ALIAS,
    K_STORAGE_FLAG_IDENTITY_UNCERTAIN, K_STORAGE_FLAG_PARTIAL, K_STORAGE_FLAG_SPARSE_OR_COMPRESSED,
    ScanCoverageStatus, StorageClassification, StorageFileIdentity, StorageNode, StorageTree,
    StorageTreePayload, format_node_allocated_label, format_summary_allocated_label,
};
pub use treemap::{
    CushionSurface, CushionTreemap, K_TREEMAP_MAX_DIMENSION, K_TREEMAP_MAX_PIXELS,
    TreemapFolderRegion, TreemapHitResult, TreemapLayoutOptions, TreemapLeafTile,
    clamp_treemap_dimensions_to_budget,
};

/// Strictly bounded LRU cache of scanned [`StorageTree`] snapshots.
///
/// Defaults to retaining at most 1 scope (`single_scope()`) so switching between
/// Storage Analysis and Disk Map on the same drive is instant while scanning a new
/// scope immediately evicts and drops the previous drive's multi-hundred-MB tree.
#[derive(Debug, Clone)]
pub struct BoundedStorageTreeCache {
    max_entries: usize,
    entries: VecDeque<(String, Arc<StorageTree>)>,
}

impl Default for BoundedStorageTreeCache {
    fn default() -> Self {
        Self::single_scope()
    }
}

impl BoundedStorageTreeCache {
    #[must_use]
    pub fn single_scope() -> Self {
        Self::with_capacity(1)
    }

    #[must_use]
    pub fn with_capacity(max_entries: usize) -> Self {
        let cap = max_entries.max(1);
        Self {
            max_entries: cap,
            entries: VecDeque::with_capacity(cap),
        }
    }

    #[must_use]
    pub const fn max_entries(&self) -> usize {
        self.max_entries
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn get(&self, scope_key: &str) -> Option<Arc<StorageTree>> {
        self.entries
            .iter()
            .find(|(k, _)| k == scope_key)
            .map(|(_, v)| Arc::clone(v))
    }

    pub fn insert(&mut self, scope_key: String, tree: Arc<StorageTree>) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &scope_key) {
            self.entries.remove(pos);
        }
        while self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        self.entries.push_back((scope_key, tree));
    }

    /// Marks the cached entry for `scope_key` (if present) incomplete with `status` so
    /// cancelled or failed cached results never look complete. The new revision shares its
    /// bulk data with the old one and is returned for the views to adopt (S8).
    pub fn mark_incomplete(
        &mut self,
        scope_key: &str,
        status: ScanCoverageStatus,
    ) -> Option<Arc<StorageTree>> {
        let (_, existing) = self.entries.iter_mut().find(|(k, _)| k == scope_key)?;
        Arc::make_mut(existing).mark_coverage_status(status);
        Some(Arc::clone(existing))
    }

    /// Replaces the cached revision of `scope_key` when `tree` is a newer revision of the
    /// same scanned data. Entries holding other data are left alone.
    pub fn adopt_revision(&mut self, scope_key: &str, tree: &Arc<StorageTree>) -> bool {
        let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == scope_key) else {
            return false;
        };
        if !Shared::ptr_eq(&existing.nodes, &tree.nodes) {
            return false;
        }
        *existing = Arc::clone(tree);
        true
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }
}

#[cfg(test)]
mod tests {
    use super::tree::*;
    use super::*;

    #[test]
    fn storage_tree_rollups_parent_repair_and_top_k() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Test".to_owned();
        let (r_off, r_len) = tree.append_name("Test");
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 2,
            name_offset: r_off,
            name_len: r_len,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });

        let (d1_off, d1_len) = tree.append_name("SmallDir");
        let (d2_off, d2_len) = tree.append_name("BigDir");
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: 3,
            child_count: 1,
            name_offset: d1_off,
            name_len: d1_len,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: 4,
            child_count: 1,
            name_offset: d2_off,
            name_len: d2_len,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });

        let ext_mp4 = tree.intern_extension(".mp4");
        let ext_txt = tree.intern_extension(".txt");
        let (f1_off, f1_len) = tree.append_name("note.txt");
        let (f2_off, f2_len) = tree.append_name("movie.mp4");
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: f1_off,
            name_len: f1_len,
            ext_id: ext_txt,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 100,
            allocated_bytes: 4096,
            ..Default::default()
        });
        tree.nodes.push(StorageNode {
            parent_idx: 2,
            name_offset: f2_off,
            name_len: f2_len,
            ext_id: ext_mp4,
            category_index: K_STORAGE_CATEGORY_VIDEOS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 20_000_000,
            allocated_bytes: 20_000_000,
            modified_time: 133_000_000_000_000_000,
            ..Default::default()
        });

        tree.finalize_rollups_at(false, 133_000_000_000_000_000);
        assert_eq!(tree.nodes[0].logical_bytes, 20_000_100);
        assert_eq!(tree.nodes[0].file_count, 2);
        assert_eq!(tree.nodes[0].folder_count, 2);
        // BigDir must be sorted into slot 1, and movie.mp4's parent_idx repaired to 1!
        assert_eq!(tree.name_of(1), "BigDir");
        assert_eq!(tree.nodes[4].parent_idx, 1);
        assert_eq!(tree.full_path_of(4), r"C:\Test\BigDir\movie.mp4");
        assert_eq!(tree.top_largest_files, vec![4, 3]);
        assert_eq!(tree.recent_large_files, vec![4]);
        assert_eq!(tree.category_breakdown[0].id, "videos");

        let mut treemap = CushionTreemap::new();
        let opts = TreemapLayoutOptions {
            width: 320.0,
            height: 200.0,
            ..Default::default()
        };
        treemap.build_layout(&tree, &opts);
        assert_eq!(treemap.leaf_tiles().len(), 2);
        let (bgra, w, h) = treemap.render_to_bgra_buffer(&tree, &opts);
        assert_eq!((w, h), (320, 200));
        assert_eq!(bgra.len(), 320 * 200);
        let tile = treemap.leaf_tiles()[0];
        let hit = treemap.hit_test(
            (tile.rect.left + tile.rect.right) * 0.5,
            (tile.rect.top + tile.rect.bottom) * 0.5,
        );
        assert!(hit.hit);
        assert_eq!(hit.node_idx, tile.node_idx);

        let mut cats = CategoryEngine::new();
        assert!(cats.matches("video.MP4", "video"));
        assert!(cats.matches("unknown.xyz", "other"));
        cats.load_from_settings(&[("Custom".to_owned(), "foo;bar".to_owned())]);
        assert!(cats.matches("test.FOO", "Custom"));
        assert!(!cats.matches("test.txt", "Custom"));
    }

    #[test]
    fn bounded_storage_tree_cache_evicts_previous_scope_and_treemap_shrinks() {
        let mut cache = BoundedStorageTreeCache::single_scope();
        assert_eq!(cache.max_entries(), 1);
        assert!(cache.is_empty());

        let mut tree_c = StorageTree::new();
        tree_c.root_path = r"C:\".to_owned();
        let (o0, l0) = tree_c.append_name("C:");
        let (o1, l1) = tree_c.append_name("big.bin");
        tree_c.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 1,
            name_offset: o0,
            name_len: l0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree_c.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: o1,
            name_len: l1,
            logical_bytes: 10_000,
            allocated_bytes: 12_288,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree_c.finalize_rollups_at(false, 1);

        let arc_c = Arc::new(tree_c);
        let weak_c = Arc::downgrade(&arc_c);
        cache.insert(r"c:\".to_owned(), arc_c);
        assert_eq!(cache.len(), 1);
        assert!(cache.get(r"c:\").is_some());
        assert!(weak_c.upgrade().is_some());

        // Inserting a second scope MUST evict and drop the first scope's Arc immediately.
        let arc_d = Arc::new(StorageTree::new());
        let weak_d = Arc::downgrade(&arc_d);
        cache.insert(r"d:\".to_owned(), arc_d);
        assert_eq!(cache.len(), 1);
        assert!(cache.get(r"c:\").is_none());
        assert!(weak_c.upgrade().is_none(), "evicted tree must be dropped");
        assert!(cache.get(r"d:\").is_some());

        // Clearing releases the remaining cached scope immediately.
        cache.clear();
        assert!(cache.is_empty());
        assert!(weak_d.upgrade().is_none(), "cleared tree must be dropped");

        // CushionTreemap::clear_and_shrink must release all tile/grid backing buffers.
        let mut treemap = CushionTreemap::new();
        let mut tree_for_tm = StorageTree::new();
        tree_for_tm.root_path = r"C:\".to_owned();
        let (r0, rl0) = tree_for_tm.append_name("C:");
        let (f0, fl0) = tree_for_tm.append_name("a.bin");
        tree_for_tm.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 1,
            name_offset: r0,
            name_len: rl0,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree_for_tm.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: f0,
            name_len: fl0,
            logical_bytes: 4096,
            allocated_bytes: 4096,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            ..Default::default()
        });
        tree_for_tm.finalize_rollups_at(false, 1);
        treemap.build_layout(
            &tree_for_tm,
            &TreemapLayoutOptions {
                width: 800.0,
                height: 600.0,
                ..Default::default()
            },
        );
        assert!(!treemap.leaf_tiles().is_empty());
        assert!(treemap.retained_buffer_bytes() > 0);
        treemap.clear_and_shrink();
        assert!(treemap.leaf_tiles().is_empty());
        assert_eq!(treemap.retained_buffer_bytes(), 0);
    }

    #[test]
    fn a4_a5_partial_propagation_mixed_allocation_and_known_zero_preservation() {
        let mut tree = StorageTree::new();
        tree.root_path = r"C:\Audit".to_owned();
        tree.scan_complete = true;
        let (r0, rl0) = tree.append_name("Audit");
        let (d_mixed, dl_mixed) = tree.append_name("Mixed");
        let (d_unknown_only, dl_unknown_only) = tree.append_name("UnknownOnly");
        let (d_denied, dl_denied) = tree.append_name("DeniedNested");
        let (d_empty1, dl_empty1) = tree.append_name("Empty1");
        let (d_empty2, dl_empty2) = tree.append_name("Empty2");

        // 0: Root (3 children: 1=Mixed, 2=UnknownOnly, 3=DeniedNested)
        tree.nodes.push(StorageNode {
            parent_idx: u32::MAX,
            first_child_idx: 1,
            child_count: 3,
            name_offset: r0,
            name_len: rl0,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        // 1: Mixed (4 children: 4=Empty1, 5=zero.doc, 6=sparse.doc, 7=unknown.doc)
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: 4,
            child_count: 4,
            name_offset: d_mixed,
            name_len: dl_mixed,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        // 2: UnknownOnly (2 children: 8=Empty2, 9=only_unknown.bin)
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            first_child_idx: 8,
            child_count: 2,
            name_offset: d_unknown_only,
            name_len: dl_unknown_only,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        // 3: DeniedNested (partial dir)
        tree.nodes.push(StorageNode {
            parent_idx: 0,
            name_offset: d_denied,
            name_len: dl_denied,
            flags: K_STORAGE_FLAG_DIR | K_STORAGE_FLAG_PARTIAL,
            ..Default::default()
        });

        let ext_doc = tree.intern_extension(".doc");
        let ext_bin = tree.intern_extension(".bin");
        let (fz, fzl) = tree.append_name("zero.doc");
        let (fs, fsl) = tree.append_name("sparse.doc");
        let (fu, ful) = tree.append_name("unknown.doc");
        let (fb, fbl) = tree.append_name("only_unknown.bin");

        // 4: Empty1
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: d_empty1,
            name_len: dl_empty1,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        // 5: zero.doc (known zero allocation!)
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: fz,
            name_len: fzl,
            ext_id: ext_doc,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
            logical_bytes: 4096,
            allocated_bytes: 0,
            ..Default::default()
        });
        // 6: sparse.doc (known sparse 4 KiB allocated for 64 KiB logical)
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: fs,
            name_len: fsl,
            ext_id: ext_doc,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: K_STORAGE_FLAG_ALLOCATED_KNOWN | K_STORAGE_FLAG_SPARSE_OR_COMPRESSED,
            logical_bytes: 65_536,
            allocated_bytes: 4096,
            ..Default::default()
        });
        // 7: unknown.doc (unknown allocation, logical 8192)
        tree.nodes.push(StorageNode {
            parent_idx: 1,
            name_offset: fu,
            name_len: ful,
            ext_id: ext_doc,
            category_index: K_STORAGE_CATEGORY_DOCUMENTS,
            flags: 0,
            logical_bytes: 8192,
            allocated_bytes: 8192, // fallback must be normalized out of measured bytes!
            ..Default::default()
        });
        // 8: Empty2
        tree.nodes.push(StorageNode {
            parent_idx: 2,
            name_offset: d_empty2,
            name_len: dl_empty2,
            flags: K_STORAGE_FLAG_DIR,
            ..Default::default()
        });
        // 9: only_unknown.bin (unknown allocation)
        tree.nodes.push(StorageNode {
            parent_idx: 2,
            name_offset: fb,
            name_len: fbl,
            ext_id: ext_bin,
            category_index: K_STORAGE_CATEGORY_OTHER,
            flags: 0,
            logical_bytes: 16_384,
            allocated_bytes: 0,
            ..Default::default()
        });

        tree.finalize_rollups_at(false, 134_100_000_000_000_000);

        // A4: Nested denied dir propagates partial to root and distinguishes finished vs complete.
        assert!(tree.scan_complete);
        assert!(tree.is_partial);
        assert!(!tree.is_listing_complete());
        assert_eq!(tree.coverage_status, ScanCoverageStatus::Partial);
        assert_eq!(tree.partial_dir_count, 1);
        assert!(tree.nodes[0].is_partial());

        // A5: Mixed folder is Partial (NOT Exact!), measured = 4096, estimated = 4096 + 8192.
        let mixed_idx = (1..tree.nodes.len() as u32)
            .find(|&i| tree.name_of(i) == "Mixed")
            .expect("Mixed");
        let mixed = tree.nodes[mixed_idx as usize];
        assert_eq!(mixed.allocation_coverage(), AllocationCoverage::Partial);
        assert!(!mixed.is_allocated_known());
        assert_eq!(mixed.allocated_bytes, 4096);
        assert_eq!(mixed.estimated_allocated_bytes, 4096 + 8192);
        assert!(format_node_allocated_label(&mixed).contains("est."));

        // UnknownOnly + Empty2 must remain Unknown (empty subfolder must NOT flip it to Exact/Partial).
        let unk_dir_idx = (1..tree.nodes.len() as u32)
            .find(|&i| tree.name_of(i) == "UnknownOnly")
            .expect("UnknownOnly");
        let unk_dir = tree.nodes[unk_dir_idx as usize];
        assert_eq!(unk_dir.allocation_coverage(), AllocationCoverage::Unknown);
        assert!(!unk_dir.is_allocated_known());
        assert_eq!(unk_dir.allocated_bytes, 0);
        assert_eq!(unk_dir.estimated_allocated_bytes, 16_384);

        // Known zero file stays Exact with "0 B" label.
        let zero_idx = (1..tree.nodes.len() as u32)
            .find(|&i| tree.name_of(i) == "zero.doc")
            .expect("zero.doc");
        let zero_node = tree.nodes[zero_idx as usize];
        assert_eq!(zero_node.allocation_coverage(), AllocationCoverage::Exact);
        assert_eq!(zero_node.allocated_bytes, 0);
        assert_eq!(zero_node.estimated_allocated_bytes, 0);
        assert_eq!(format_node_allocated_label(&zero_node), "0 B");

        // Extension and category breakdowns keep measured vs estimated distinct.
        let doc_cat = tree
            .category_breakdown
            .iter()
            .find(|c| c.category_index == K_STORAGE_CATEGORY_DOCUMENTS)
            .expect("documents cat");
        assert_eq!(doc_cat.allocation_coverage, AllocationCoverage::Partial);
        assert_eq!(doc_cat.allocated_bytes, 4096);
        assert_eq!(doc_cat.estimated_allocated_bytes, 4096 + 8192);
        assert_eq!(doc_cat.logical_bytes, 4096 + 65_536 + 8192);

        let doc_ext = tree
            .extension_breakdown
            .iter()
            .find(|e| e.ext_id == ext_doc)
            .expect(".doc ext");
        assert_eq!(doc_ext.allocation_coverage, AllocationCoverage::Partial);
        assert_eq!(doc_ext.allocated_bytes, 4096);
        assert_eq!(doc_ext.estimated_allocated_bytes, 4096 + 8192);

        // Cache marks cancelled/failed cached results visibly incomplete.
        let mut cache = BoundedStorageTreeCache::single_scope();
        cache.insert(r"c:\audit".to_owned(), Arc::new(tree));
        cache.mark_incomplete(r"c:\audit", ScanCoverageStatus::Cancelled);
        let cached = cache.get(r"c:\audit").expect("cached");
        assert_eq!(cached.coverage_status, ScanCoverageStatus::Cancelled);
        assert!(cached.is_partial);
        assert!(!cached.scan_complete);
    }

    #[test]
    fn a6_deterministic_hard_link_ownership_across_orders_volumes_and_uncertain_identity() {
        let build_two_alias_tree = |reverse_order: bool| -> StorageTree {
            let mut tree = StorageTree::new();
            tree.root_path = r"C:\Links".to_owned();
            tree.scan_complete = true;
            let (r0, rl0) = tree.append_name("Links");
            let (da, dal) = tree.append_name(if reverse_order { "zeta" } else { "alpha" });
            let (db, dbl) = tree.append_name(if reverse_order { "alpha" } else { "zeta" });
            let (dv, dvl) = tree.append_name("other_vol");
            let (du, dul) = tree.append_name("uncertain");
            tree.nodes.push(StorageNode {
                parent_idx: u32::MAX,
                first_child_idx: 1,
                child_count: 4,
                name_offset: r0,
                name_len: rl0,
                flags: K_STORAGE_FLAG_DIR,
                ..Default::default()
            });
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                first_child_idx: 5,
                child_count: 1,
                name_offset: da,
                name_len: dal,
                flags: K_STORAGE_FLAG_DIR,
                ..Default::default()
            });
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                first_child_idx: 6,
                child_count: 1,
                name_offset: db,
                name_len: dbl,
                flags: K_STORAGE_FLAG_DIR,
                ..Default::default()
            });
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                first_child_idx: 7,
                child_count: 1,
                name_offset: dv,
                name_len: dvl,
                flags: K_STORAGE_FLAG_DIR,
                ..Default::default()
            });
            tree.nodes.push(StorageNode {
                parent_idx: 0,
                first_child_idx: 8,
                child_count: 1,
                name_offset: du,
                name_len: dul,
                flags: K_STORAGE_FLAG_DIR,
                ..Default::default()
            });

            let ext_bin = tree.intern_extension(".bin");
            let names = [
                (
                    1u32,
                    if reverse_order {
                        "z_link.bin"
                    } else {
                        "a_link.bin"
                    },
                ),
                (
                    2u32,
                    if reverse_order {
                        "a_link.bin"
                    } else {
                        "z_link.bin"
                    },
                ),
                (3u32, "same_num_other_vol.bin"),
                (4u32, "no_id.bin"),
            ];
            for (parent, name) in names {
                let (o, l) = tree.append_name(name);
                tree.nodes.push(StorageNode {
                    parent_idx: parent,
                    name_offset: o,
                    name_len: l,
                    ext_id: ext_bin,
                    category_index: K_STORAGE_CATEGORY_OTHER,
                    flags: K_STORAGE_FLAG_ALLOCATED_KNOWN,
                    logical_bytes: 65_536,
                    allocated_bytes: 65_536,
                    ..Default::default()
                });
            }

            // Same volume (1) + same file ID (42) for both aliases in alpha and zeta.
            let shared_id = StorageFileIdentity {
                volume_id: 1,
                file_id_low: 42,
                file_id_high: 0,
            };
            tree.register_file_identity(5, shared_id);
            tree.register_file_identity(6, shared_id);
            // Same numeric file ID (42) on a DIFFERENT volume (2) -> must stay separate!
            tree.register_file_identity(
                7,
                StorageFileIdentity {
                    volume_id: 2,
                    file_id_low: 42,
                    file_id_high: 0,
                },
            );
            // Invalid/unsupported identity -> stays separate and marks uncertain!
            tree.register_file_identity(8, StorageFileIdentity::default());

            tree.finalize_rollups_at(true, 134_100_000_000_000_000);
            tree
        };

        let fwd = build_two_alias_tree(false);
        let rev = build_two_alias_tree(true);

        for tree in [&fwd, &rev] {
            // All 4 logical paths remain navigable and counted in logical bytes.
            assert_eq!(tree.nodes[0].file_count, 4);
            assert_eq!(tree.nodes[0].logical_bytes, 4 * 65_536);
            // Physical bytes: 1x shared + 1x other_vol + 1x no_id = 3 * 65_536 (shared counted ONCE).
            assert_eq!(tree.nodes[0].allocated_bytes, 3 * 65_536);
            assert_eq!(tree.shared_file_groups, 1);
            assert_eq!(tree.shared_alias_count, 1);
            assert_eq!(tree.shared_bytes_saved, 65_536);
            // Unsupported identity file flags root as identity-uncertain estimate.
            assert!(tree.identity_uncertain);
            assert!(!tree.nodes[0].is_physical_total_exact());
            assert!(format_node_allocated_label(&tree.nodes[0]).contains("est."));

            let alpha = tree
                .nodes
                .iter()
                .enumerate()
                .find(|&(i, _)| tree.name_of(i as u32) == "alpha")
                .expect("alpha")
                .1;
            let zeta = tree
                .nodes
                .iter()
                .enumerate()
                .find(|&(i, _)| tree.name_of(i as u32) == "zeta")
                .expect("zeta")
                .1;
            let z_file = tree
                .nodes
                .iter()
                .enumerate()
                .find(|&(i, _)| tree.name_of(i as u32) == "z_link.bin")
                .expect("z_link")
                .1;
            let other_vol = tree
                .nodes
                .iter()
                .enumerate()
                .find(|&(i, _)| tree.name_of(i as u32) == "other_vol")
                .expect("other_vol")
                .1;

            // Deterministic ownership: `alpha\a_link.bin` ALWAYS owns the physical charge!
            assert_eq!(alpha.allocated_bytes, 65_536);
            assert_eq!(zeta.allocated_bytes, 0);
            assert_eq!(zeta.logical_bytes, 65_536);
            assert!(z_file.is_hard_link_alias());
            assert_eq!(format_node_allocated_label(z_file), "0 B (shared)");
            // Other volume with same numeric ID stays separate and exact!
            assert_eq!(other_vol.allocated_bytes, 65_536);
            assert!(other_vol.is_physical_total_exact());
        }
    }
}
