//! Bounded, reparse-safe snapshot subtree aggregation (`SnapshotAggregate.h`).

use std::collections::{BTreeMap, BTreeSet};

use ff_protocol::snapshot_format::{DirectoryEnumerationStatus, SnapshotDirectory};
use ff_protocol::windows_path::normalize_windows_path_for_prefix_match;

use super::snapshot_path_lookup::find_snapshot_directory;

pub const K_SNAPSHOT_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SnapshotAggregate {
    pub item_count: u64,
    pub total_size_bytes: u64,
    pub total_allocated_size_bytes: u64,
    pub allocated_bytes_known_count: u64,
    pub allocated_bytes_total_count: u64,
    pub complete: bool,
    pub allocated_complete: bool,
}

#[must_use]
pub fn join_snapshot_path(base: &str, name: &str) -> String {
    if base.is_empty() {
        return name.to_owned();
    }
    if base.ends_with('\\') || base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}\\{name}")
    }
}

fn add_snapshot_count(dest: &mut u64, value: u64) -> bool {
    match dest.checked_add(value) {
        Some(sum) => {
            *dest = sum;
            true
        }
        None => {
            *dest = u64::MAX;
            false
        }
    }
}

fn canonical_visit_key(path: &str) -> String {
    normalize_windows_path_for_prefix_match(path).to_ascii_lowercase()
}

#[must_use]
pub fn aggregate_snapshot_directory(
    snapshot: &BTreeMap<String, SnapshotDirectory>,
    path: &str,
) -> SnapshotAggregate {
    let Some(root_dir) = find_snapshot_directory(snapshot, path) else {
        return SnapshotAggregate::default();
    };
    if root_dir.status != DirectoryEnumerationStatus::Success {
        return SnapshotAggregate::default();
    }

    let mut result = SnapshotAggregate {
        complete: true,
        allocated_complete: true,
        ..Default::default()
    };
    let mut visited_paths: BTreeSet<String> = BTreeSet::new();
    let mut worklist: Vec<String> = Vec::new();
    visited_paths.insert(canonical_visit_key(path));
    worklist.push(path.to_owned());

    while let Some(current_path) = worklist.pop() {
        let Some(found) = find_snapshot_directory(snapshot, &current_path) else {
            result.complete = false;
            result.allocated_complete = false;
            continue;
        };
        if found.status != DirectoryEnumerationStatus::Success {
            result.complete = false;
            result.allocated_complete = false;
            continue;
        }

        for entry in &found.entries {
            if !add_snapshot_count(&mut result.item_count, 1) {
                result.complete = false;
            }
            result.allocated_bytes_total_count =
                result.allocated_bytes_total_count.saturating_add(1);
            if entry.allocated_size_known {
                if !add_snapshot_count(
                    &mut result.total_allocated_size_bytes,
                    entry.allocated_size_bytes,
                ) {
                    result.allocated_complete = false;
                }
                result.allocated_bytes_known_count =
                    result.allocated_bytes_known_count.saturating_add(1);
            }
            if !entry.is_directory {
                if !add_snapshot_count(&mut result.total_size_bytes, entry.size_bytes) {
                    result.complete = false;
                }
                continue;
            }
            if (entry.attributes & K_SNAPSHOT_FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                continue;
            }

            let entry_name = String::from_utf16_lossy(&entry.name);
            let child_path = join_snapshot_path(&current_path, &entry_name);
            if !visited_paths.insert(canonical_visit_key(&child_path)) {
                result.complete = false;
                result.allocated_complete = false;
                continue;
            }
            worklist.push(child_path);
        }
    }

    result.allocated_complete = result.allocated_complete
        && result.allocated_bytes_known_count == result.allocated_bytes_total_count;
    result
}
