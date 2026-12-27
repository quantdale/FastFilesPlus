//! Storage analysis flat-arena tree, cushion treemap, and extension category engine.

pub mod category_engine;
pub mod tree;
pub mod treemap;

use std::collections::VecDeque;
use std::sync::Arc;

pub use category_engine::{CategoryDefinition, CategoryEngine, CategoryMatch};
pub use tree::{
    CategorySummary, ExtensionSummary, K_STORAGE_CATEGORY_APPS, K_STORAGE_CATEGORY_ARCHIVES,
    K_STORAGE_CATEGORY_AUDIO, K_STORAGE_CATEGORY_CODE, K_STORAGE_CATEGORY_COUNT,
    K_STORAGE_CATEGORY_DOCUMENTS, K_STORAGE_CATEGORY_GAMES, K_STORAGE_CATEGORY_IMAGES,
    K_STORAGE_CATEGORY_OTHER, K_STORAGE_CATEGORY_VIDEOS, K_STORAGE_CATEGORY_VMS,
    K_STORAGE_FLAG_ALLOCATED_KNOWN, K_STORAGE_FLAG_CLOUD_PLACEHOLDER, K_STORAGE_FLAG_DIR,
    K_STORAGE_FLAG_PARTIAL, K_STORAGE_FLAG_SPARSE_OR_COMPRESSED, StorageNode, StorageTree,
};
pub use treemap::{
    CushionSurface, CushionTreemap, TreemapFolderRegion, TreemapHitResult, TreemapLayoutOptions,
    TreemapLeafTile,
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
}
