//! Canonical treemap semantic projection shared by hover & UIA (`TreemapSemantics.h`).

use super::snapshot_aggregate::SnapshotAggregate;
use super::storage_percentage::compute_storage_percentage;
use super::treemap_layout::TreemapNode;
use super::uia_events::UiaEventRouter;
use super::uia_identity::{uia_hash_str, uia_item_identity_hash};
use super::uia_surface::UiaViewGeometry;

pub const K_OTHER_SMALL_ITEMS_NAME: &str = "Other small items";
pub const K_OTHER_SMALL_ITEMS_IDENTITY_SUFFIX: &str = "\\.ff-other-small-items";
pub const K_TREEMAP_CALCULATING_STATE_TEXT: &str = "Calculating folder sizes\u{2026}";
pub const K_TREEMAP_NO_SIZED_DATA_STATE_TEXT: &str = "No sized data for this scope.";

#[must_use]
pub fn treemap_format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 * 1024 {
        format!(
            "{:.2} TB",
            bytes as f64 / (1024.0 * 1024.0 * 1024.0 * 1024.0)
        )
    } else if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub fn resolve_degraded_treemap_totals(node: &mut TreemapNode, aggregate: &SnapshotAggregate) {
    if !node.is_directory || node.volume_row_id != 0 {
        return;
    }
    node.total_size_bytes = aggregate.total_size_bytes;
    node.aggregate_leaf = true;
    node.total_allocated_size_bytes = aggregate.total_allocated_size_bytes;
    node.allocated_known_count = aggregate.allocated_bytes_known_count;
    node.allocated_total_count = aggregate.allocated_bytes_total_count;
    node.calculating = false;
    node.aggregate_resolved = aggregate.complete;
    node.aggregate_failed = !aggregate.complete;
    node.allocated_aggregate_incomplete = !aggregate.allocated_complete;
}

#[must_use]
pub fn treemap_logical_size_text(node: &TreemapNode) -> String {
    if !node.is_directory && !node.synthetic {
        return treemap_format_size(node.size_bytes);
    }
    if node.calculating {
        return if node.total_size_bytes > 0 {
            format!(
                "At least {} (Calculating\u{2026})",
                treemap_format_size(node.total_size_bytes)
            )
        } else {
            "Calculating\u{2026}".to_owned()
        };
    }
    if node.aggregate_failed {
        return if node.total_size_bytes > 0 {
            format!(
                "At least {} \u{00B7} Partial",
                treemap_format_size(node.total_size_bytes)
            )
        } else {
            "Partial".to_owned()
        };
    }
    treemap_format_size(node.total_size_bytes)
}

#[must_use]
pub const fn treemap_empty_state_text(root: &TreemapNode) -> &'static str {
    if root.calculating {
        K_TREEMAP_CALCULATING_STATE_TEXT
    } else {
        K_TREEMAP_NO_SIZED_DATA_STATE_TEXT
    }
}

#[must_use]
pub fn treemap_node_identity_hash(node: &TreemapNode, scope_path: &str) -> u64 {
    if node.synthetic {
        return uia_hash_str(&format!(
            "{scope_path}{K_OTHER_SMALL_ITEMS_IDENTITY_SUFFIX}"
        ));
    }
    uia_item_identity_hash(
        node.volume_row_id,
        node.file_id_low,
        node.file_id_high,
        &node.path,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TreemapVolumeInfo {
    pub used_bytes: u64,
    pub known: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TreemapUiaItemInfo {
    pub generation: u64,
    pub scope_hash: u64,
    pub identity_hash: u64,
    pub name: String,
    pub full_path: String,
    pub is_directory: bool,
    pub synthetic: bool,
    pub aggregate_item_count: u64,
    pub invokable: bool,
    pub logical_size_bytes: u64,
    pub logical_size_known: bool,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub allocated_partial: bool,
    pub allocated_known_count: u64,
    pub allocated_total_count: u64,
    pub calculating: bool,
    pub aggregate_failed: bool,
    pub percent_of_parent: f64,
    pub percent_of_volume: f64,
    pub rect_x: f32,
    pub rect_y: f32,
    pub rect_width: f32,
    pub rect_height: f32,
    pub offscreen: bool,
    pub full_description: String,
    pub item_status: String,
    pub item_type: String,
    pub hover_lines: Vec<String>,
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_treemap_item_metadata(
    node: &TreemapNode,
    parent_total_bytes: u64,
    parent_known: bool,
    volume: &TreemapVolumeInfo,
    scope_path: &str,
    generation: u64,
    scope_hash: u64,
    rect_x: f32,
    rect_y: f32,
    rect_width: f32,
    rect_height: f32,
    offscreen: bool,
) -> TreemapUiaItemInfo {
    let aggregate = node.is_directory || node.synthetic;
    let logical_size_bytes = if !aggregate {
        node.size_bytes
    } else {
        node.total_size_bytes
    };
    let logical_size_known = if !aggregate {
        true
    } else {
        !node.calculating && !node.aggregate_failed
    };

    let (
        allocated_size_bytes,
        allocated_known_count,
        allocated_total_count,
        allocated_size_known,
        allocated_partial,
    ) = if aggregate {
        let known = !node.calculating
            && !node.aggregate_failed
            && !node.allocated_aggregate_incomplete
            && node.allocated_total_count > 0
            && node.allocated_known_count == node.allocated_total_count;
        let partial = node.allocated_total_count > 0
            && node.allocated_known_count > 0
            && (node.allocated_known_count < node.allocated_total_count
                || node.calculating
                || node.aggregate_failed
                || node.allocated_aggregate_incomplete);
        (
            node.total_allocated_size_bytes,
            node.allocated_known_count,
            node.allocated_total_count,
            known,
            partial,
        )
    } else {
        (
            node.allocated_size_bytes,
            0,
            0,
            node.allocated_size_known,
            false,
        )
    };

    let size_for_percent = if aggregate {
        node.total_size_bytes
    } else {
        node.size_bytes
    };
    let size_known_for_percent = if aggregate { logical_size_known } else { true };
    let pct_parent = compute_storage_percentage(
        size_for_percent,
        parent_total_bytes,
        parent_known && size_known_for_percent,
    );
    let pct_volume = compute_storage_percentage(
        size_for_percent,
        volume.used_bytes,
        volume.known && size_known_for_percent,
    );

    let item_status = if node.calculating {
        "Calculating\u{2026}".to_owned()
    } else if node.aggregate_failed {
        "Partial".to_owned()
    } else {
        String::new()
    };

    let item_type = if node.synthetic {
        K_OTHER_SMALL_ITEMS_NAME.to_owned()
    } else if node.is_directory {
        "Folder".to_owned()
    } else {
        "File".to_owned()
    };

    let size_line = format!("Size: {}", treemap_logical_size_text(node));
    let divergence_candidate = logical_size_known && allocated_size_known;

    let mut disk_line = if aggregate {
        if node.calculating && node.allocated_total_count == 0 {
            "Size on disk: Calculating\u{2026}".to_owned()
        } else if (node.aggregate_failed || node.allocated_aggregate_incomplete)
            && node.allocated_known_count == 0
        {
            "Size on disk: Unknown".to_owned()
        } else if node.allocated_total_count == 0 {
            "Size on disk: 0 B".to_owned()
        } else if allocated_size_known {
            format!(
                "Size on disk: {}",
                treemap_format_size(node.total_allocated_size_bytes)
            )
        } else if node.allocated_known_count == 0 {
            "Size on disk: Unknown".to_owned()
        } else {
            let suffix = if node.calculating {
                ", Calculating\u{2026})"
            } else if node.aggregate_failed || node.allocated_aggregate_incomplete {
                ", Partial)"
            } else {
                ")"
            };
            format!(
                "Size on disk: \u{2265} {} ({}/{}{suffix}",
                treemap_format_size(node.total_allocated_size_bytes),
                node.allocated_known_count,
                node.allocated_total_count
            )
        }
    } else if node.allocated_size_known {
        format!(
            "Size on disk: {}",
            treemap_format_size(node.allocated_size_bytes)
        )
    } else {
        "Size on disk: Unknown".to_owned()
    };

    if divergence_candidate {
        let alloc_known_bytes = if aggregate {
            node.total_allocated_size_bytes
        } else {
            node.allocated_size_bytes
        };
        let logical_known_bytes = if aggregate {
            node.total_size_bytes
        } else {
            node.size_bytes
        };
        let larger = logical_known_bytes.max(alloc_known_bytes);
        let smaller = logical_known_bytes.min(alloc_known_bytes);
        if smaller > 0 && (larger - smaller) >= smaller / 2 && (larger - smaller) >= 4096 {
            disk_line.push_str(" (differs from logical size)");
        }
    }

    let pct_line = format!(
        "% of parent: {}   % of volume: {}",
        pct_parent.display, pct_volume.display
    );

    let mut hover_lines = Vec::with_capacity(4);
    if node.synthetic {
        hover_lines.push(format!(
            "Other small items \u{2014} {} items",
            node.aggregate_item_count
        ));
    } else {
        const MAX_HOVER_PATH: usize = 64;
        let char_count = node.path.chars().count();
        if char_count > MAX_HOVER_PATH {
            let truncated: String = node.path.chars().take(MAX_HOVER_PATH).collect();
            hover_lines.push(format!("{truncated}\u{2026}"));
        } else {
            hover_lines.push(node.path.clone());
        }
    }
    hover_lines.push(size_line.clone());
    hover_lines.push(disk_line.clone());
    hover_lines.push(pct_line);

    let mut description = format!("Storage item: {}\nType: {item_type}\n", node.name);
    if node.synthetic {
        description.push_str(&format!("Aggregate: {} items\n", node.aggregate_item_count));
    } else {
        description.push_str(&format!("Path: {}\n", node.path));
    }
    description.push_str(&format!(
        "{size_line}\n{disk_line}\n% of parent: {}\n% of volume: {}",
        pct_parent.display, pct_volume.display
    ));
    if !item_status.is_empty() {
        description.push_str(&format!("\nStatus: {item_status}"));
    }

    TreemapUiaItemInfo {
        generation,
        scope_hash,
        identity_hash: treemap_node_identity_hash(node, scope_path),
        name: node.name.clone(),
        full_path: node.path.clone(),
        is_directory: node.is_directory,
        synthetic: node.synthetic,
        aggregate_item_count: node.aggregate_item_count,
        invokable: !node.synthetic && !node.path.is_empty(),
        logical_size_bytes,
        logical_size_known,
        allocated_size_bytes,
        allocated_size_known,
        allocated_partial,
        allocated_known_count,
        allocated_total_count,
        calculating: node.calculating,
        aggregate_failed: node.aggregate_failed,
        percent_of_parent: if pct_parent.known {
            pct_parent.sort_key
        } else {
            -1.0
        },
        percent_of_volume: if pct_volume.known {
            pct_volume.sort_key
        } else {
            -1.0
        },
        rect_x,
        rect_y,
        rect_width,
        rect_height,
        offscreen,
        full_description: description,
        item_status,
        item_type,
        hover_lines,
    }
}

pub trait TreemapUiaSurface {
    fn treemap_geometry(&self) -> UiaViewGeometry {
        UiaViewGeometry::default()
    }
    fn treemap_active(&self) -> bool {
        false
    }
    fn treemap_generation(&self) -> u64 {
        0
    }
    fn treemap_scope_hash(&self) -> u64 {
        0
    }
    fn treemap_scope_path(&self) -> String {
        String::new()
    }
    fn treemap_tile_count(&self) -> usize {
        0
    }
    fn treemap_tile_info(&self, _index: usize) -> TreemapUiaItemInfo {
        TreemapUiaItemInfo::default()
    }
    fn treemap_tile_index(&self, _identity_hash: u64) -> Option<usize> {
        None
    }
    fn treemap_find_tile(&self, _identity_hash: u64) -> Option<TreemapUiaItemInfo> {
        None
    }
    fn treemap_tile_hit_test(
        &self,
        _normalized_x: f32,
        _normalized_y: f32,
    ) -> Option<TreemapUiaItemInfo> {
        None
    }
    fn treemap_activate_item(&mut self, _item: &TreemapUiaItemInfo) {}
    fn treemap_events(&self) -> Option<&UiaEventRouter> {
        None
    }
}
