//! Memory-bounded in-memory projection (`500 MiB` default budget, `80%` low watermark).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::entry_record::{EntryFieldMask, EntryRecord};
use crate::flat_children_map::FlatChildrenMap;
use crate::flat_hash_map::FlatHashMap;
use crate::fold_classification::name_requires_candidate_side_set;
use crate::identity::{EntryKey, FileId, VolumeRowId};
use crate::name_pool::{NameId, NamePool};
use crate::read_session::ReconstructPathResult;
use crate::store::Store;

pub const K_PROJECTION_MEMORY_LAYOUT_REVISION: u32 = 2;
pub const K_DEFAULT_MAXIMUM_MEMORY_BYTES: usize = 500 * 1024 * 1024;
const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_MAX_PROJECTION_PATH_DEPTH: usize = 4096;
const K_PER_ENTRY_FILENAME_REMOVAL_THRESHOLD: usize = 256;
const K_MAX_ENFORCEMENT_PASSES: usize = 8;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectionEntry {
    pub volume_row_id: VolumeRowId,
    pub frn: FileId,
    pub parent_frn: FileId,
    pub name_id: NameId,
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub last_access_time: u64,
    pub attributes: u32,
    pub name_ascii_lower: bool,
    pub name_is_ascii: bool,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FolderAggregate {
    pub item_count: u64,
    pub total_size_bytes: u64,
    pub total_allocated_size_bytes: u64,
    pub allocated_bytes_known_count: u64,
    pub allocated_bytes_total_count: u64,
    pub complete: bool,
    pub truncated_or_overflowed: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MemoryBreakdown {
    pub entry_count: usize,
    pub row_capacity: usize,
    pub row_bytes: usize,
    pub row_live_bytes: usize,
    pub row_slack_bytes: usize,
    pub free_list_slots: usize,
    pub free_list_bytes: usize,

    pub id_map_elements: usize,
    pub id_map_buckets: usize,
    pub id_map_key_bytes: usize,
    pub id_map_value_bytes: usize,
    pub id_map_state_bytes: usize,
    pub id_map_bytes: usize,

    pub child_map_elements: usize,
    pub child_map_buckets: usize,
    pub child_map_child_links: usize,
    pub child_map_key_bytes: usize,
    pub child_map_child_bytes: usize,
    pub child_map_state_bytes: usize,
    pub child_map_offset_bytes: usize,
    pub child_map_count_bytes: usize,
    pub child_map_bytes: usize,

    pub unique_name_count: usize,
    pub name_arena_chars: usize,
    pub name_arena_capacity_chars: usize,
    pub name_arena_bytes: usize,
    pub name_arena_slack_bytes: usize,
    pub name_table_slot_count: usize,
    pub name_table_bytes: usize,
    pub name_hash_bucket_count: usize,
    pub name_hash_bucket_bytes: usize,
    pub name_hash_node_count: usize,
    pub name_hash_approx_node_bytes: usize,
    pub name_hash_payload_bytes: usize,
    pub name_bytes: usize,

    pub filename_index_valid: bool,
    pub filename_index_distinct_trigrams: usize,
    pub filename_index_posting_slots: usize,
    pub filename_index_posting_payload: usize,
    pub filename_index_posting_bytes: usize,
    pub filename_index_posting_header_bytes: usize,
    pub filename_index_bucket_count: usize,
    pub filename_index_bucket_bytes: usize,
    pub filename_index_approx_node_bytes: usize,
    pub filename_index_exceptional_count: usize,
    pub filename_index_exceptional_slots: usize,
    pub filename_index_exceptional_bytes: usize,
    pub filename_index_char_mask_slots: usize,
    pub filename_index_char_mask_bytes: usize,
    pub filename_index_bytes: usize,

    pub lru_slot_capacity: usize,
    pub lru_slot_count: usize,
    pub lru_tracked_count: usize,
    pub lru_bytes: usize,

    pub evicted_volume_count: usize,
    pub evicted_volume_bucket_count: usize,
    pub evicted_volume_bucket_bytes: usize,

    pub normalized_name_storage_bytes: usize,
    pub stored_path_bytes: usize,

    pub modeled_category_bytes: usize,
    pub reported_total_bytes: usize,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MemoryDiagnostics {
    pub configured_maximum_bytes: usize,
    pub estimated_bytes: usize,
    pub last_eviction_bytes_before: usize,
    pub last_eviction_bytes_after: usize,
    pub subtree_eviction_count: u64,
    pub cold_reload_count: u64,
    pub cold_reload_failed_count: u64,
}

/// Borrow-free cursor over live entries in a [`Projection`].
/// Detects structural reallocation/reordering/tombstoning via [`Self::stale`].
#[derive(Clone, Debug, Default)]
pub struct ProjectionEntryCursor {
    dense: bool,
    cursor_pos: usize,
    current_slot_index: u32,
    entries_ptr: usize,
    map_buckets: usize,
    structural_mutation_counter: u64,
}

impl ProjectionEntryCursor {
    fn from_projection(projection: &Projection) -> Self {
        Self {
            dense: projection.dense_iteration_order_valid,
            cursor_pos: 0,
            current_slot_index: 0,
            entries_ptr: projection.entries.as_ptr() as usize,
            map_buckets: projection.id_to_index.bucket_count(),
            structural_mutation_counter: projection.structural_mutation_counter,
        }
    }

    #[inline]
    pub fn current_slot_index(&self) -> u32 {
        self.current_slot_index
    }

    #[inline]
    pub fn stale(&self, projection: &Projection) -> bool {
        (projection.entries.as_ptr() as usize) != self.entries_ptr
            || projection.id_to_index.bucket_count() != self.map_buckets
            || projection.structural_mutation_counter != self.structural_mutation_counter
    }

    pub fn next_with_index<'p>(
        &mut self,
        projection: &'p Projection,
    ) -> Option<(u32, &'p ProjectionEntry)> {
        if self.stale(projection) {
            return None;
        }
        if self.dense {
            if self.cursor_pos >= projection.entries.len() {
                return None;
            }
            let idx = self.cursor_pos as u32;
            self.cursor_pos += 1;
            self.current_slot_index = idx;
            return Some((idx, &projection.entries[idx as usize]));
        }
        while self.cursor_pos < projection.id_to_index.bucket_count() {
            let bucket = self.cursor_pos;
            self.cursor_pos += 1;
            if let Some((_key, &idx)) = projection.id_to_index.entry_at_bucket(bucket) {
                self.current_slot_index = idx;
                return Some((idx, &projection.entries[idx as usize]));
            }
        }
        None
    }

    #[inline]
    pub fn next<'p>(&mut self, projection: &'p Projection) -> Option<&'p ProjectionEntry> {
        self.next_with_index(projection).map(|(_, entry)| entry)
    }
}

/// Compact, RAM-resident view of the indexed volumes bounded by an LRU/volume
/// memory budget (`500 MiB` default, `80%` low watermark).
pub struct Projection {
    name_pool: NamePool,
    entries: Vec<ProjectionEntry>,
    free_list: Vec<u32>,
    id_to_index: FlatHashMap<EntryKey, u32>,
    parent_to_children: FlatChildrenMap,
    dense_iteration_order_valid: bool,
    filename_trigram_postings: HashMap<u64, Vec<u32>>,
    filename_trigram_posting_capacity_slots: usize,
    filename_exceptional_entries: Vec<u32>,
    filename_index_valid: bool,
    filename_index_building: bool,
    bulk_scan_active: bool,
    maximum_memory_bytes: usize,
    access_clock: AtomicU64,
    last_access_times: Vec<AtomicU64>,
    name_char_masks: Vec<u64>,
    evicted_volumes: HashSet<VolumeRowId>,
    enforcing_memory_limit: bool,
    structural_mutation_counter: u64,
    subtree_eviction_count: u64,
    cold_reload_count: u64,
    cold_reload_failed_count: u64,
    last_eviction_bytes_before: usize,
    last_eviction_bytes_after: usize,
}

impl Default for Projection {
    fn default() -> Self {
        Self::new()
    }
}

impl Projection {
    pub fn new() -> Self {
        Self {
            name_pool: NamePool::new(),
            entries: Vec::new(),
            free_list: Vec::new(),
            id_to_index: FlatHashMap::new(),
            parent_to_children: FlatChildrenMap::new(),
            dense_iteration_order_valid: false,
            filename_trigram_postings: HashMap::new(),
            filename_trigram_posting_capacity_slots: 0,
            filename_exceptional_entries: Vec::new(),
            filename_index_valid: true,
            filename_index_building: false,
            bulk_scan_active: false,
            maximum_memory_bytes: K_DEFAULT_MAXIMUM_MEMORY_BYTES,
            access_clock: AtomicU64::new(0),
            last_access_times: Vec::new(),
            name_char_masks: Vec::new(),
            evicted_volumes: HashSet::new(),
            enforcing_memory_limit: true,
            structural_mutation_counter: 0,
            subtree_eviction_count: 0,
            cold_reload_count: 0,
            cold_reload_failed_count: 0,
            last_eviction_bytes_before: 0,
            last_eviction_bytes_after: 0,
        }
    }

    pub fn set_testing_fold_exceptional_unit(unit: u16, exceptional: bool) {
        crate::fold_classification::set_testing_fold_exceptional_unit(unit, exceptional);
    }

    #[inline]
    pub fn maximum_memory_bytes(&self) -> usize {
        self.maximum_memory_bytes
    }

    #[inline]
    pub fn low_watermark_bytes(&self) -> usize {
        self.maximum_memory_bytes - self.maximum_memory_bytes / 5
    }

    #[inline]
    pub fn entry_count(&self) -> usize {
        self.id_to_index.len()
    }

    #[inline]
    pub fn names(&self) -> &NamePool {
        &self.name_pool
    }

    #[inline]
    pub fn entry_at(&self, index: u32) -> &ProjectionEntry {
        &self.entries[index as usize]
    }

    #[inline]
    pub fn name_char_mask_at(&self, index: u32) -> u64 {
        self.name_char_masks
            .get(index as usize)
            .copied()
            .unwrap_or(0)
    }

    #[inline]
    pub fn begin_entry_cursor(&self) -> ProjectionEntryCursor {
        ProjectionEntryCursor::from_projection(self)
    }

    pub fn set_maximum_memory_bytes(&mut self, maximum_bytes: usize) -> bool {
        self.maximum_memory_bytes = if maximum_bytes == 0 {
            K_DEFAULT_MAXIMUM_MEMORY_BYTES
        } else {
            maximum_bytes
        };
        let saved = self.enforcing_memory_limit;
        self.enforcing_memory_limit = true;
        let evicted = self.enforce_memory_limit_to(self.maximum_memory_bytes);
        self.enforcing_memory_limit = saved;
        evicted
    }

    pub fn enforce_memory_limit_now(&mut self) -> bool {
        self.enforce_memory_limit()
    }

    pub fn set_bulk_scan_active(&mut self, active: bool) {
        // Callers repeat the current state, and rebuilding the filename index takes seconds.
        if active == self.bulk_scan_active && active != self.filename_index_valid {
            return;
        }
        if active {
            self.invalidate_filename_index();
            self.enforcing_memory_limit = false;
        } else {
            self.enforcing_memory_limit = true;
            self.rebuild_filename_index();
        }
        self.bulk_scan_active = active;
    }

    #[inline]
    pub fn needs_reload(&self, volume_row_id: VolumeRowId) -> bool {
        self.evicted_volumes.contains(&volume_row_id)
    }

    #[inline]
    pub fn is_memory_pressure_high(&self) -> bool {
        if self.maximum_memory_bytes == 0 {
            return false;
        }
        self.estimated_memory_bytes() >= self.low_watermark_bytes()
    }

    #[inline]
    pub fn compute_ascii_fold_char_mask(folded: &[u16]) -> u64 {
        let mut mask = 0u64;
        for &raw in folded {
            let ch = if raw >= u16::from(b'A') && raw <= u16::from(b'Z') {
                raw + (u16::from(b'a') - u16::from(b'A'))
            } else {
                raw
            };
            let bit: u32 = if ch >= u16::from(b'a') && ch <= u16::from(b'z') {
                u32::from(ch - u16::from(b'a'))
            } else if ch >= u16::from(b'0') && ch <= u16::from(b'9') {
                26 + u32::from(ch - u16::from(b'0'))
            } else if ch == u16::from(b'.') {
                36
            } else if ch == u16::from(b'-') {
                37
            } else if ch == u16::from(b'_') {
                38
            } else if ch == u16::from(b' ') {
                39
            } else if ch <= 0x7f {
                40 + ((u32::from(ch) * 31) % 23)
            } else {
                63
            };
            mask |= 1u64 << bit;
        }
        mask
    }

    pub fn estimated_memory_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<ProjectionEntry>()
            + self.free_list.capacity() * std::mem::size_of::<u32>()
            + self.id_to_index.memory_usage_bytes()
            + self.parent_to_children.memory_usage_bytes()
            + self.name_pool.memory_usage_bytes()
            + self.filename_exceptional_entries.capacity() * std::mem::size_of::<u32>()
            + self.name_char_masks.capacity() * std::mem::size_of::<u64>()
            + self.last_access_times.capacity() * std::mem::size_of::<AtomicU64>()
            + self.filename_trigram_postings.len()
                * (std::mem::size_of::<u64>() + std::mem::size_of::<Vec<u32>>())
            + self.filename_trigram_posting_capacity_slots * std::mem::size_of::<u32>()
            + self.filename_trigram_postings.capacity() * std::mem::size_of::<usize>()
    }

    pub fn get_memory_breakdown(&self) -> MemoryBreakdown {
        let mut result = MemoryBreakdown::default();

        result.entry_count = self.id_to_index.len();
        result.row_capacity = self.entries.capacity();
        result.row_bytes = result.row_capacity * std::mem::size_of::<ProjectionEntry>();
        result.row_live_bytes = result.entry_count * std::mem::size_of::<ProjectionEntry>();
        result.row_slack_bytes = result.row_bytes.saturating_sub(result.row_live_bytes);
        result.free_list_slots = self.free_list.capacity();
        result.free_list_bytes = result.free_list_slots * std::mem::size_of::<u32>();

        result.id_map_elements = self.id_to_index.len();
        result.id_map_buckets = self.id_to_index.bucket_count();
        result.id_map_key_bytes = self.id_to_index.key_capacity_bytes();
        result.id_map_value_bytes = self.id_to_index.value_capacity_bytes();
        result.id_map_state_bytes = self.id_to_index.state_capacity_bytes();
        result.id_map_bytes = self.id_to_index.memory_usage_bytes();

        result.child_map_elements = self.parent_to_children.element_count();
        result.child_map_buckets = self.parent_to_children.bucket_count();
        result.child_map_child_links = self.parent_to_children.live_child_link_count();
        result.child_map_key_bytes = self.parent_to_children.key_capacity_bytes();
        result.child_map_child_bytes = self.parent_to_children.child_capacity_bytes();
        result.child_map_state_bytes = self.parent_to_children.state_capacity_bytes();
        result.child_map_offset_bytes = self.parent_to_children.offset_capacity_bytes();
        result.child_map_count_bytes = self.parent_to_children.count_capacity_bytes();
        result.child_map_bytes = self.parent_to_children.memory_usage_bytes();

        result.unique_name_count = self.name_pool.unique_name_count();
        result.name_arena_chars = self.name_pool.arena_size_chars();
        result.name_arena_capacity_chars = self.name_pool.arena_capacity_chars();
        result.name_arena_bytes = self.name_pool.arena_capacity_bytes();
        result.name_arena_slack_bytes = result
            .name_arena_bytes
            .saturating_sub(result.name_arena_chars * std::mem::size_of::<u16>());
        result.name_table_slot_count = self.name_pool.table_slot_count();
        result.name_table_bytes = self.name_pool.table_slot_capacity_bytes();
        result.name_hash_bucket_count = self.name_pool.hash_bucket_count();
        result.name_hash_bucket_bytes = self.name_pool.hash_bucket_array_bytes();
        result.name_hash_node_count = if result.name_hash_bucket_count == 0 {
            0
        } else {
            self.name_pool.hash_bucket_element_count()
        };
        result.name_hash_approx_node_bytes = self.name_pool.hash_node_approx_bytes();
        result.name_hash_payload_bytes = self.name_pool.hash_bucket_payload_bytes();
        result.name_bytes = self.name_pool.memory_usage_bytes();

        result.filename_index_valid = self.filename_index_valid;
        result.filename_index_distinct_trigrams = self.filename_trigram_postings.len();
        for posting in self.filename_trigram_postings.values() {
            result.filename_index_posting_slots += posting.capacity();
            result.filename_index_posting_payload += posting.len();
        }
        result.filename_index_posting_bytes =
            result.filename_index_posting_slots * std::mem::size_of::<u32>();
        result.filename_index_posting_header_bytes =
            result.filename_index_distinct_trigrams * std::mem::size_of::<Vec<u32>>();
        result.filename_index_bucket_count = self.filename_trigram_postings.capacity();
        result.filename_index_bucket_bytes =
            result.filename_index_bucket_count * std::mem::size_of::<usize>();
        result.filename_index_approx_node_bytes = result.filename_index_distinct_trigrams
            * std::mem::size_of::<u64>()
            + result.filename_index_posting_header_bytes;
        result.filename_index_exceptional_count = self.filename_exceptional_entries.len();
        result.filename_index_exceptional_slots = self.filename_exceptional_entries.capacity();
        result.filename_index_exceptional_bytes =
            result.filename_index_exceptional_slots * std::mem::size_of::<u32>();
        result.filename_index_char_mask_slots = self.name_char_masks.capacity();
        result.filename_index_char_mask_bytes =
            result.filename_index_char_mask_slots * std::mem::size_of::<u64>();
        result.filename_index_bytes = result.filename_index_posting_bytes
            + result.filename_index_approx_node_bytes
            + result.filename_index_bucket_bytes
            + result.filename_index_exceptional_bytes
            + result.filename_index_char_mask_bytes;

        result.lru_slot_capacity = self.last_access_times.capacity();
        result.lru_slot_count = self.last_access_times.len();
        result.lru_tracked_count = self
            .last_access_times
            .iter()
            .filter(|t| t.load(Ordering::Relaxed) != 0)
            .count();
        result.lru_bytes = result.lru_slot_capacity * std::mem::size_of::<AtomicU64>();

        result.evicted_volume_count = self.evicted_volumes.len();
        result.evicted_volume_bucket_count = self.evicted_volumes.capacity();
        result.evicted_volume_bucket_bytes =
            result.evicted_volume_bucket_count * std::mem::size_of::<usize>();

        result.normalized_name_storage_bytes = 0;
        result.stored_path_bytes = 0;

        result.modeled_category_bytes = result.row_bytes
            + result.free_list_bytes
            + result.id_map_bytes
            + result.child_map_bytes
            + result.name_bytes
            + result.filename_index_bytes
            + result.lru_bytes;
        result.reported_total_bytes = result.modeled_category_bytes
            + result.evicted_volume_bucket_bytes
            + result.name_hash_payload_bytes;
        result
    }

    pub fn get_memory_diagnostics(&self) -> MemoryDiagnostics {
        MemoryDiagnostics {
            configured_maximum_bytes: self.maximum_memory_bytes,
            estimated_bytes: self.estimated_memory_bytes(),
            last_eviction_bytes_before: self.last_eviction_bytes_before,
            last_eviction_bytes_after: self.last_eviction_bytes_after,
            subtree_eviction_count: self.subtree_eviction_count,
            cold_reload_count: self.cold_reload_count,
            cold_reload_failed_count: self.cold_reload_failed_count,
        }
    }

    pub fn reserve(&mut self, expected_entry_count: usize) {
        if expected_entry_count > self.entries.len() {
            self.entries
                .reserve(expected_entry_count - self.entries.len());
        }
        if expected_entry_count > self.name_char_masks.len() {
            self.name_char_masks
                .reserve(expected_entry_count - self.name_char_masks.len());
        }
        if expected_entry_count > self.last_access_times.len() {
            self.last_access_times
                .reserve(expected_entry_count - self.last_access_times.len());
        }
        self.id_to_index.reserve(expected_entry_count);
        self.name_pool
            .reserve(expected_entry_count / 4 + 16, expected_entry_count * 12);
    }

    pub fn upsert(&mut self, volume_row_id: VolumeRowId, record: &EntryRecord) {
        let key = EntryKey::new(volume_row_id, record.id);
        if let Some(&index) = self.id_to_index.get(&key) {
            let idx = index as usize;
            let old_name_id = self.entries[idx].name_id;
            let name_id = self.name_pool.intern(&record.name);
            let name_changed = name_id != old_name_id;
            let prev_parent = self.entries[idx].parent_frn;
            if prev_parent != record.parent_id {
                if record.parent_id != record.id {
                    self.parent_to_children
                        .insert(EntryKey::new(volume_row_id, record.parent_id), index);
                }
                self.parent_to_children
                    .remove(&EntryKey::new(volume_row_id, prev_parent), index);
            }
            if name_changed && self.filename_index_valid {
                self.remove_filename_index_entry(index, old_name_id);
            }
            let entry = &mut self.entries[idx];
            entry.parent_frn = record.parent_id;
            entry.name_id = name_id;
            entry.size_bytes = record.size_bytes;
            entry.allocated_size_bytes = record.allocated_size_bytes;
            entry.allocated_size_known = record.allocated_size_known;
            entry.creation_time = record.creation_time;
            entry.last_modified_time = record.last_modified_time;
            entry.last_access_time = record.last_access_time;
            entry.attributes = record.attributes;
            if name_changed {
                entry.name_ascii_lower = is_ascii_lower(&record.name);
                entry.name_is_ascii = is_ascii(&record.name);
                if idx >= self.name_char_masks.len() {
                    self.name_char_masks.resize(idx + 1, 0);
                }
                self.name_char_masks[idx] = Self::compute_ascii_fold_char_mask(&record.name);
            }
            self.touch_index(index);
            if name_changed {
                self.add_filename_index_entry(index);
            }
            return;
        }

        let name_id = self.name_pool.intern(&record.name);
        let name_char_mask = Self::compute_ascii_fold_char_mask(&record.name);
        let entry = ProjectionEntry {
            volume_row_id,
            frn: record.id,
            parent_frn: record.parent_id,
            name_id,
            size_bytes: record.size_bytes,
            allocated_size_bytes: record.allocated_size_bytes,
            allocated_size_known: record.allocated_size_known,
            creation_time: record.creation_time,
            last_modified_time: record.last_modified_time,
            last_access_time: record.last_access_time,
            attributes: record.attributes,
            name_ascii_lower: is_ascii_lower(&record.name),
            name_is_ascii: is_ascii(&record.name),
        };

        let index = if let Some(reused) = self.free_list.pop() {
            self.entries[reused as usize] = entry;
            self.structural_mutation_counter += 1;
            reused
        } else {
            let idx = u32::try_from(self.entries.len()).expect("Projection entry count overflow");
            self.entries.push(entry);
            idx
        };

        let idx = index as usize;
        if idx >= self.last_access_times.len() {
            self.last_access_times
                .resize_with(idx + 1, || AtomicU64::new(0));
        } else {
            self.last_access_times[idx].store(0, Ordering::Relaxed);
        }
        if idx >= self.name_char_masks.len() {
            self.name_char_masks.resize(idx + 1, 0);
        }
        self.name_char_masks[idx] = name_char_mask;
        self.id_to_index.insert(key, index);
        if record.parent_id != record.id {
            self.parent_to_children
                .insert(EntryKey::new(volume_row_id, record.parent_id), index);
        }

        self.dense_iteration_order_valid = false;
        self.touch_index(index);
        self.add_filename_index_entry(index);
    }

    pub fn upsert_partial(
        &mut self,
        volume_row_id: VolumeRowId,
        record: &EntryRecord,
        fields: EntryFieldMask,
    ) {
        if fields == EntryFieldMask::ALL {
            self.upsert(volume_row_id, record);
            return;
        }
        let mut merged = EntryRecord {
            id: record.id,
            ..EntryRecord::default()
        };
        if let Some(existing) = self.find(volume_row_id, record.id).cloned() {
            merged.parent_id = existing.parent_frn;
            merged.name = self.name_pool.get(existing.name_id).to_vec();
            merged.size_bytes = existing.size_bytes;
            merged.allocated_size_bytes = existing.allocated_size_bytes;
            merged.allocated_size_known = existing.allocated_size_known;
            merged.creation_time = existing.creation_time;
            merged.last_modified_time = existing.last_modified_time;
            merged.last_access_time = existing.last_access_time;
            merged.attributes = existing.attributes;
        }

        if fields.has(EntryFieldMask::PARENT_ID) {
            merged.parent_id = record.parent_id;
        }
        if fields.has(EntryFieldMask::NAME) {
            merged.name = record.name.clone();
        }
        if fields.has(EntryFieldMask::SIZE_BYTES) {
            merged.size_bytes = record.size_bytes;
        }
        if fields.has(EntryFieldMask::ALLOCATED_SIZE_BYTES) {
            merged.allocated_size_bytes = record.allocated_size_bytes;
            merged.allocated_size_known = record.allocated_size_known;
        }
        if fields.has(EntryFieldMask::CREATION_TIME) {
            merged.creation_time = record.creation_time;
        }
        if fields.has(EntryFieldMask::LAST_MODIFIED_TIME) {
            merged.last_modified_time = record.last_modified_time;
        }
        if fields.has(EntryFieldMask::LAST_ACCESS_TIME) {
            merged.last_access_time = record.last_access_time;
        }
        if fields.has(EntryFieldMask::ATTRIBUTES) {
            merged.attributes = record.attributes;
        }

        self.upsert(volume_row_id, &merged);
    }

    pub fn remove(&mut self, volume_row_id: VolumeRowId, frn: FileId) {
        let key = EntryKey::new(volume_row_id, frn);
        let Some(&index) = self.id_to_index.get(&key) else {
            return;
        };
        self.dense_iteration_order_valid = false;
        self.structural_mutation_counter += 1;

        let idx = index as usize;
        if self.filename_index_valid {
            let old_name_id = self.entries[idx].name_id;
            self.remove_filename_index_entry(index, old_name_id);
        }
        let parent_frn = self.entries[idx].parent_frn;
        self.parent_to_children
            .remove(&EntryKey::new(volume_row_id, parent_frn), index);
        self.id_to_index.remove(&key);
        if idx < self.last_access_times.len() {
            self.last_access_times[idx].store(0, Ordering::Relaxed);
        }
        if idx < self.name_char_masks.len() {
            self.name_char_masks[idx] = 0;
        }
        self.free_list.push(index);
    }

    pub fn remove_batch(
        &mut self,
        volume_row_id: VolumeRowId,
        frns: &[FileId],
        keep_filename_index_current: bool,
    ) {
        if frns.is_empty() {
            return;
        }
        let was_valid = self.filename_index_valid;
        let bulk = frns.len() > K_PER_ENTRY_FILENAME_REMOVAL_THRESHOLD;
        if bulk && was_valid {
            self.invalidate_filename_index();
        }
        for &frn in frns {
            self.remove(volume_row_id, frn);
        }
        if bulk && was_valid && keep_filename_index_current {
            self.rebuild_filename_index();
        }
        if !keep_filename_index_current {
            self.invalidate_filename_index();
        }
    }

    pub fn remove_volume(&mut self, volume_row_id: VolumeRowId, keep_filename_index_current: bool) {
        let mut frns = Vec::new();
        self.id_to_index.for_each(|key, _| {
            if key.volume_row_id == volume_row_id {
                frns.push(key.frn);
            }
        });
        self.remove_batch(volume_row_id, &frns, keep_filename_index_current);
    }

    #[inline]
    pub fn find(&self, volume_row_id: VolumeRowId, frn: FileId) -> Option<&ProjectionEntry> {
        let key = EntryKey::new(volume_row_id, frn);
        let &index = self.id_to_index.get(&key)?;
        self.touch_index(index);
        Some(&self.entries[index as usize])
    }

    #[inline]
    pub fn child_indices(&self, volume_row_id: VolumeRowId, parent_frn: FileId) -> &[u32] {
        let key = EntryKey::new(volume_row_id, parent_frn);
        if let Some(&index) = self.id_to_index.get(&key) {
            self.touch_index(index);
        }
        self.parent_to_children.get(&key)
    }

    pub fn evict_volume(&mut self, volume_row_id: VolumeRowId) {
        self.evict_volume_without_index_rebuild(volume_row_id);
        self.try_rebuild_filename_index_after_eviction();
    }

    pub fn mark_volume_cold(&mut self, volume_row_id: VolumeRowId) {
        self.invalidate_filename_index();
        self.dense_iteration_order_valid = false;
        self.structural_mutation_counter += 1;
        self.evicted_volumes.insert(volume_row_id);
        self.remove_volume(volume_row_id, false);
        self.compact_storage();
    }

    pub fn get_folder_aggregate(
        &self,
        volume_row_id: VolumeRowId,
        parent_frn: FileId,
    ) -> Option<FolderAggregate> {
        self.get_folder_aggregate_with_stats(volume_row_id, parent_frn)
            .map(|(agg, _)| agg)
    }

    pub fn get_folder_aggregate_with_stats(
        &self,
        volume_row_id: VolumeRowId,
        parent_frn: FileId,
    ) -> Option<(
        FolderAggregate,
        crate::entry_record::FolderAggregateTraversalStats,
    )> {
        let _root = self.find(volume_row_id, parent_frn)?;
        let mut result = FolderAggregate::default();
        let mut stats = crate::entry_record::FolderAggregateTraversalStats::default();

        // Track only directories (not leaf files) in `visited_dirs`: each entry in
        // `Projection` has a unique `EntryKey` and single parent, so tracking only
        // directories preserves full cycle detection while reducing peak traversal state
        // by an order of magnitude on file-heavy trees.
        let mut stack = vec![(parent_frn, 0usize)];
        let mut visited_dirs: HashSet<FileId> = HashSet::new();
        visited_dirs.insert(parent_frn);
        stats.peak_visited_dirs = 1;
        stats.peak_frontier_dirs = 1;

        let mut overflowed = false;
        let mut cycle_or_depth_exceeded = false;

        while let Some((current, depth)) = stack.pop() {
            for &child_index in self.child_indices(volume_row_id, current) {
                let child = self.entry_at(child_index);
                if child.frn == current {
                    continue;
                }
                let is_dir = (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;
                if is_dir {
                    if !visited_dirs.insert(child.frn) {
                        cycle_or_depth_exceeded = true;
                        continue;
                    }
                } else if child.frn == parent_frn {
                    cycle_or_depth_exceeded = true;
                    continue;
                }
                result.item_count += 1;
                saturating_add_assign(
                    &mut result.total_size_bytes,
                    child.size_bytes,
                    &mut overflowed,
                );
                result.allocated_bytes_total_count += 1;
                if child.allocated_size_known {
                    saturating_add_assign(
                        &mut result.total_allocated_size_bytes,
                        child.allocated_size_bytes,
                        &mut overflowed,
                    );
                    result.allocated_bytes_known_count += 1;
                }
                if is_dir {
                    if depth + 1 >= K_MAX_PROJECTION_PATH_DEPTH {
                        cycle_or_depth_exceeded = true;
                    } else {
                        stack.push((child.frn, depth + 1));
                    }
                }
            }
            stats.peak_visited_dirs = stats.peak_visited_dirs.max(visited_dirs.len());
            stats.peak_frontier_dirs = stats.peak_frontier_dirs.max(stack.len());
        }

        result.truncated_or_overflowed = overflowed || cycle_or_depth_exceeded;
        result.complete = !result.truncated_or_overflowed
            && result.allocated_bytes_known_count == result.allocated_bytes_total_count;
        Some((result, stats))
    }

    pub fn reconstruct_path(
        &self,
        volume_row_id: VolumeRowId,
        frn: FileId,
    ) -> ReconstructPathResult {
        self.reconstruct_path_until(volume_row_id, frn, || false)
    }

    pub fn reconstruct_path_until(
        &self,
        volume_row_id: VolumeRowId,
        frn: FileId,
        mut cancelled: impl FnMut() -> bool,
    ) -> ReconstructPathResult {
        let mut result = ReconstructPathResult::default();
        let mut parts_reversed: Vec<NameId> = Vec::new();
        let mut visited: HashSet<EntryKey> = HashSet::new();

        let mut current = frn;
        for _depth in 0..K_MAX_PROJECTION_PATH_DEPTH {
            if cancelled() {
                break;
            }
            let current_key = EntryKey::new(volume_row_id, current);
            if !visited.insert(current_key) {
                break;
            }
            let Some(entry) = self.find(volume_row_id, current) else {
                break;
            };
            parts_reversed.push(entry.name_id);
            if entry.parent_frn == current {
                result.reached_root = true;
                break;
            }
            current = entry.parent_frn;
        }

        for &name_id in parts_reversed.iter().rev() {
            if cancelled() {
                result.reached_root = false;
                break;
            }
            if !result.path.is_empty() {
                result.path.push(u16::from(b'\\'));
            }
            result.path.extend_from_slice(self.name_pool.get(name_id));
        }
        result
    }

    pub fn filename_candidate_indices(
        &self,
        folded_needle: &[u16],
        maximum_candidates: usize,
    ) -> Option<Vec<u32>> {
        if !self.filename_index_valid || folded_needle.is_empty() || !is_ascii(folded_needle) {
            return None;
        }
        let needles = [folded_needle];
        self.filename_candidate_indices_multi(&needles, maximum_candidates)
    }

    pub fn filename_candidate_indices_multi(
        &self,
        folded_needles: &[&[u16]],
        maximum_candidates: usize,
    ) -> Option<Vec<u32>> {
        if !self.filename_index_valid || folded_needles.is_empty() {
            return None;
        }

        let mut trigrams = Vec::new();
        let mut short_char_mask = 0u64;
        let mut has_short_needle = false;

        for &needle in folded_needles {
            if needle.is_empty() || !is_ascii(needle) {
                continue;
            }
            if needle.len() >= 3 {
                trigrams.extend(unique_trigrams(needle));
            } else {
                short_char_mask |= Self::compute_ascii_fold_char_mask(needle);
                has_short_needle = true;
            }
        }
        if trigrams.is_empty() && !has_short_needle {
            return None;
        }

        let mut result: Vec<u32> = Vec::new();
        if !trigrams.is_empty() {
            trigrams.sort_unstable();
            trigrams.dedup();

            let mut postings: Vec<&Vec<u32>> = Vec::with_capacity(trigrams.len());
            let mut any_trigram_missing = false;
            for trigram in trigrams {
                match self.filename_trigram_postings.get(&trigram) {
                    Some(p) => postings.push(p),
                    None => {
                        any_trigram_missing = true;
                        break;
                    }
                }
            }
            if !any_trigram_missing && !postings.is_empty() {
                postings.sort_unstable_by_key(|p| p.len());
                if postings.len() == 1 {
                    let only_posting = postings[0];
                    if !has_short_needle {
                        if maximum_candidates != 0 && only_posting.len() > maximum_candidates {
                            return None;
                        }
                        result.clone_from(only_posting);
                    } else {
                        for &slot in only_posting {
                            let s = slot as usize;
                            if s < self.name_char_masks.len()
                                && (self.name_char_masks[s] & short_char_mask) == short_char_mask
                            {
                                result.push(slot);
                                if maximum_candidates != 0 && result.len() > maximum_candidates {
                                    return None;
                                }
                            }
                        }
                    }
                } else {
                    intersect_sorted(&mut result, postings[0], postings[1]);
                    let mut scratch = Vec::new();
                    for posting in &postings[2..] {
                        if result.is_empty() {
                            break;
                        }
                        scratch.clear();
                        intersect_sorted(&mut scratch, &result, posting);
                        std::mem::swap(&mut result, &mut scratch);
                    }
                    if has_short_needle && !result.is_empty() {
                        result.retain(|&slot| {
                            let s = slot as usize;
                            s < self.name_char_masks.len()
                                && (self.name_char_masks[s] & short_char_mask) == short_char_mask
                        });
                    }
                }
            }
            if maximum_candidates != 0 && result.len() > maximum_candidates {
                return None;
            }
        } else {
            for (slot, &mask) in self.name_char_masks.iter().enumerate() {
                if (mask & short_char_mask) == short_char_mask {
                    result.push(slot as u32);
                    if maximum_candidates != 0 && result.len() > maximum_candidates {
                        return None;
                    }
                }
            }
        }

        if !self.filename_exceptional_entries.is_empty() {
            let mut merged = Vec::new();
            let combined = result
                .len()
                .saturating_add(self.filename_exceptional_entries.len());
            let cap = if maximum_candidates == 0 {
                combined
            } else {
                maximum_candidates.saturating_add(1).min(combined)
            };
            merged.reserve(cap);
            union_sorted(&mut merged, &result, &self.filename_exceptional_entries);
            if maximum_candidates != 0 && merged.len() > maximum_candidates {
                return None;
            }
            return Some(merged);
        }
        Some(result)
    }

    pub fn reload_evicted_volume(&mut self, store: &Store, volume_row_id: VolumeRowId) -> bool {
        if !self.needs_reload(volume_row_id) {
            return true;
        }
        self.cold_reload_count += 1;
        let Some(metadata) = store.get_volume_metadata(volume_row_id) else {
            self.cold_reload_failed_count += 1;
            return false;
        };
        let rebuilt = self.rebuild_volume_from_store(store, volume_row_id, metadata.entry_count);
        let reloaded = rebuilt && !self.needs_reload(volume_row_id);
        if !reloaded {
            self.cold_reload_failed_count += 1;
        }
        reloaded
    }

    pub fn reload_all_evicted_volumes(&mut self, store: &Store) -> bool {
        let volume_ids: Vec<VolumeRowId> = self.evicted_volumes.iter().copied().collect();
        let mut all_reloaded = true;
        for volume_id in volume_ids {
            if !self.reload_evicted_volume(store, volume_id) {
                all_reloaded = false;
            }
        }
        all_reloaded
    }

    pub fn can_reload_volume_within_budget(&self, expected_entry_count: u64) -> bool {
        let low_watermark = self.low_watermark_bytes();
        let current_bytes = self.estimated_memory_bytes();
        if current_bytes >= low_watermark {
            return false;
        }
        if expected_entry_count == 0 {
            return true;
        }
        const K_MIN_BYTES_PER_ENTRY: usize = std::mem::size_of::<ProjectionEntry>()
            + std::mem::size_of::<u64>()
            + std::mem::size_of::<u64>()
            + std::mem::size_of::<EntryKey>()
            + std::mem::size_of::<u32>()
            + 16;
        let headroom = low_watermark - current_bytes;
        expected_entry_count <= (headroom / K_MIN_BYTES_PER_ENTRY) as u64
    }

    pub fn rebuild_volume_from_store(
        &mut self,
        store: &Store,
        volume_row_id: VolumeRowId,
        expected_entry_count: u64,
    ) -> bool {
        let saved_enforcing = self.enforcing_memory_limit;
        self.enforcing_memory_limit = false;
        self.evicted_volumes.insert(volume_row_id);

        let mut volume_present = false;
        self.id_to_index.for_each(|key, _| {
            if key.volume_row_id == volume_row_id {
                volume_present = true;
            }
        });
        if volume_present {
            self.remove_volume(volume_row_id, false);
            self.compact_storage();
        }
        self.dense_iteration_order_valid = false;
        self.invalidate_filename_index();

        let low_watermark = self.low_watermark_bytes();
        let entry_size = std::mem::size_of::<ProjectionEntry>().max(1);
        let reserve_cap_rows = (low_watermark / 2) / entry_size;
        let reserve_hint = (expected_entry_count as usize).min(reserve_cap_rows);
        self.reserve(self.entry_count().saturating_add(reserve_hint));

        const K_FIT_CHECK_INTERVAL_ROWS: usize = 4096;
        let mut streamed_rows = 0usize;
        let mut fit_violation = false;
        let streamed = store.for_each_entry_until(volume_row_id, |record| {
            self.upsert(volume_row_id, record);
            streamed_rows += 1;
            if streamed_rows.is_multiple_of(K_FIT_CHECK_INTERVAL_ROWS)
                && self.estimated_memory_bytes() > low_watermark
            {
                fit_violation = true;
                return false;
            }
            true
        });
        if streamed && !fit_violation && self.estimated_memory_bytes() > low_watermark {
            fit_violation = true;
        }
        if !streamed || fit_violation {
            self.invalidate_filename_index();
            self.remove_volume(volume_row_id, false);
            self.compact_storage();
            self.enforcing_memory_limit = saved_enforcing;
            self.enforce_memory_limit();
            return false;
        }

        self.compact_entries_for_iteration_order();
        if !self.bulk_scan_active {
            self.rebuild_filename_index();
        }
        self.shrink_bulk_rebuild_capacity();
        self.evicted_volumes.remove(&volume_row_id);

        self.enforcing_memory_limit = saved_enforcing;
        self.enforce_memory_limit();
        !self.needs_reload(volume_row_id)
    }

    #[inline]
    pub fn for_each_entry<F: FnMut(&EntryKey, &ProjectionEntry)>(&self, mut f: F) {
        self.id_to_index.for_each(|key, &index| {
            f(key, &self.entries[index as usize]);
        });
    }

    #[inline]
    pub fn for_each_entry_value<F: FnMut(&ProjectionEntry)>(&self, mut f: F) {
        if self.dense_iteration_order_valid {
            for entry in &self.entries {
                f(entry);
            }
        } else {
            self.id_to_index.for_each_value(|&index| {
                f(&self.entries[index as usize]);
            });
        }
    }

    #[inline]
    pub fn for_each_entry_value_until<F, C>(&self, mut f: F, mut cancelled: C) -> bool
    where
        F: FnMut(&ProjectionEntry),
        C: FnMut() -> bool,
    {
        if self.dense_iteration_order_valid {
            for entry in &self.entries {
                if cancelled() {
                    return false;
                }
                f(entry);
            }
        } else {
            let mut keep_going = true;
            self.id_to_index.for_each_value(|&index| {
                if !keep_going || cancelled() {
                    keep_going = false;
                    return;
                }
                f(&self.entries[index as usize]);
            });
            return keep_going;
        }
        true
    }

    #[inline]
    pub fn for_each_entry_until<F, C>(&self, mut f: F, mut cancelled: C) -> bool
    where
        F: FnMut(&EntryKey, &ProjectionEntry),
        C: FnMut() -> bool,
    {
        let mut keep_going = true;
        self.id_to_index.for_each(|key, &index| {
            if !keep_going || cancelled() {
                keep_going = false;
                return;
            }
            f(key, &self.entries[index as usize]);
        });
        keep_going
    }

    // --- Internal helpers ---

    fn touch_index(&self, index: u32) {
        let idx = index as usize;
        if idx >= self.last_access_times.len() {
            return;
        }
        let clock = self
            .access_clock
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let clock = if clock == 0 {
            for slot in &self.last_access_times {
                slot.store(0, Ordering::Relaxed);
            }
            1
        } else {
            clock
        };
        self.last_access_times[idx].store(clock, Ordering::Relaxed);
    }

    fn least_recently_used_entry(&self) -> Option<EntryKey> {
        let mut oldest: Option<EntryKey> = None;
        let mut oldest_dir: Option<EntryKey> = None;
        let mut root_fallback: Option<EntryKey> = None;
        let mut oldest_ts = u64::MAX;
        let mut oldest_dir_ts = u64::MAX;
        let mut root_ts = u64::MAX;

        self.id_to_index.for_each(|&key, &index| {
            let idx = index as usize;
            let entry = &self.entries[idx];
            let ts = self
                .last_access_times
                .get(idx)
                .map(|a| a.load(Ordering::Relaxed))
                .unwrap_or(0);
            if entry.parent_frn == entry.frn {
                if root_fallback.is_none() || ts < root_ts {
                    root_fallback = Some(key);
                    root_ts = ts;
                }
                return;
            }
            if (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0 {
                if oldest_dir.is_none() || ts < oldest_dir_ts {
                    oldest_dir = Some(key);
                    oldest_dir_ts = ts;
                }
                return;
            }
            if oldest.is_none() || ts < oldest_ts {
                oldest = Some(key);
                oldest_ts = ts;
            }
        });
        oldest_dir.or(oldest).or(root_fallback)
    }

    fn evict_subtree(&mut self, root_key: EntryKey) {
        if !self.id_to_index.contains_key(&root_key) {
            return;
        }
        let mut removal_order = Vec::new();
        let mut pending = vec![root_key];
        let mut visited = HashSet::new();

        while let Some(current) = pending.pop() {
            if !visited.insert(current) {
                continue;
            }
            let Some(&current_index) = self.id_to_index.get(&current) else {
                continue;
            };
            removal_order.push(current);
            let entry = &self.entries[current_index as usize];
            if (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) == 0 {
                continue;
            }
            for &child_index in self.parent_to_children.get(&current) {
                if (child_index as usize) < self.entries.len() {
                    let child = &self.entries[child_index as usize];
                    pending.push(EntryKey::new(child.volume_row_id, child.frn));
                }
            }
        }

        if removal_order.len() > K_PER_ENTRY_FILENAME_REMOVAL_THRESHOLD {
            self.invalidate_filename_index();
            self.dense_iteration_order_valid = false;
            self.structural_mutation_counter += 1;
            for key in removal_order {
                self.id_to_index.remove(&key);
            }
        } else {
            for key in removal_order.into_iter().rev() {
                self.remove(key.volume_row_id, key.frn);
            }
        }
        self.evicted_volumes.insert(root_key.volume_row_id);
        self.subtree_eviction_count += 1;
    }

    fn evict_volume_without_index_rebuild(&mut self, volume_row_id: VolumeRowId) {
        let mut keys = Vec::new();
        self.id_to_index.for_each(|&key, _| {
            if key.volume_row_id == volume_row_id {
                keys.push(key);
            }
        });
        if keys.is_empty() {
            return;
        }
        self.invalidate_filename_index();
        self.dense_iteration_order_valid = false;
        self.structural_mutation_counter += 1;
        for key in keys {
            self.id_to_index.remove(&key);
        }
        self.evicted_volumes.insert(volume_row_id);
        self.subtree_eviction_count += 1;
        self.compact_storage();
    }

    fn try_rebuild_filename_index_after_eviction(&mut self) {
        if self.bulk_scan_active {
            return;
        }
        if self.entries.is_empty() {
            self.filename_index_valid = true;
            return;
        }
        let low_watermark = self.low_watermark_bytes();
        if self.enforcing_memory_limit && self.estimated_memory_bytes() > low_watermark {
            return;
        }
        self.rebuild_filename_index();
        if self.enforcing_memory_limit && self.estimated_memory_bytes() > self.maximum_memory_bytes
        {
            self.invalidate_filename_index();
        }
    }

    fn compact_storage(&mut self) {
        self.invalidate_filename_index();
        self.free_list = Vec::new();
        self.parent_to_children = FlatChildrenMap::new();

        let live_count = self.id_to_index.len();
        let mut compacted = Vec::with_capacity(live_count);
        let mut compacted_access_times = Vec::with_capacity(live_count);
        let mut compacted_char_masks = Vec::with_capacity(live_count);

        self.id_to_index.for_each(|_, &old_index| {
            let idx = old_index as usize;
            compacted.push(self.entries[idx].clone());
            let ts = self
                .last_access_times
                .get(idx)
                .map(|a| a.load(Ordering::Relaxed))
                .unwrap_or(0);
            compacted_access_times.push(AtomicU64::new(ts));
            compacted_char_masks.push(self.name_char_masks.get(idx).copied().unwrap_or(0));
        });

        self.entries = compacted;
        self.last_access_times = compacted_access_times;
        self.name_char_masks = compacted_char_masks;
        self.id_to_index = FlatHashMap::new();

        let mut compacted_names = NamePool::new();
        for entry in &mut self.entries {
            entry.name_id = compacted_names.intern(self.name_pool.get(entry.name_id));
        }
        self.name_pool = compacted_names;

        self.id_to_index.reserve(self.entries.len());
        for (idx, entry) in self.entries.iter().enumerate() {
            let new_index = idx as u32;
            self.id_to_index
                .insert(EntryKey::new(entry.volume_row_id, entry.frn), new_index);
            if entry.parent_frn != entry.frn {
                self.parent_to_children.insert(
                    EntryKey::new(entry.volume_row_id, entry.parent_frn),
                    new_index,
                );
            }
        }
        self.parent_to_children.compact_values();
        self.dense_iteration_order_valid = true;
        self.structural_mutation_counter += 1;
    }

    fn enforce_memory_limit(&mut self) -> bool {
        let target = self.low_watermark_bytes();
        self.enforce_memory_limit_to(target)
    }

    fn enforce_memory_limit_to(&mut self, target_bytes: usize) -> bool {
        if !self.enforcing_memory_limit {
            return false;
        }
        let mut evicted_any = false;
        for _ in 0..K_MAX_ENFORCEMENT_PASSES {
            if self.estimated_memory_bytes() <= target_bytes {
                break;
            }
            let before = self.estimated_memory_bytes();
            if !self.enforce_memory_limit_once_to(target_bytes) {
                break;
            }
            evicted_any = true;
            if self.estimated_memory_bytes() >= before {
                break;
            }
        }
        while self.estimated_memory_bytes() > target_bytes {
            let Some(victim) = self.least_recently_used_entry() else {
                break;
            };
            let before = self.estimated_memory_bytes();
            self.evict_volume_without_index_rebuild(victim.volume_row_id);
            evicted_any = true;
            self.last_eviction_bytes_before = before;
            self.last_eviction_bytes_after = self.estimated_memory_bytes();
            if self.last_eviction_bytes_after >= before {
                break;
            }
        }
        if evicted_any {
            self.try_rebuild_filename_index_after_eviction();
        }
        evicted_any
    }

    fn enforce_memory_limit_once_to(&mut self, target_bytes: usize) -> bool {
        if !self.enforcing_memory_limit || self.estimated_memory_bytes() <= target_bytes {
            return false;
        }
        let Some(victim) = self.least_recently_used_entry() else {
            return false;
        };
        let bytes_before = self.estimated_memory_bytes();
        self.evict_subtree(victim);
        self.compact_storage();
        self.last_eviction_bytes_before = bytes_before;
        self.last_eviction_bytes_after = self.estimated_memory_bytes();
        true
    }

    fn compact_entries_for_iteration_order(&mut self) {
        if !self.free_list.is_empty() || self.entries.is_empty() {
            return;
        }
        let mut remap = vec![0u32; self.entries.len()];
        let mut reordered = Vec::with_capacity(self.entries.len());
        let mut reordered_access_times = Vec::with_capacity(self.entries.len());
        let mut reordered_char_masks = Vec::with_capacity(self.entries.len());

        self.id_to_index.for_each(|_, &old_index| {
            let old = old_index as usize;
            remap[old] = reordered.len() as u32;
            reordered.push(self.entries[old].clone());
            let ts = self
                .last_access_times
                .get(old)
                .map(|a| a.load(Ordering::Relaxed))
                .unwrap_or(0);
            reordered_access_times.push(AtomicU64::new(ts));
            reordered_char_masks.push(self.name_char_masks.get(old).copied().unwrap_or(0));
        });
        if reordered.len() != self.entries.len() {
            return;
        }

        self.id_to_index.remap_values(|old| remap[old as usize]);
        self.parent_to_children
            .remap_values(|old| remap[old as usize]);
        self.entries = reordered;
        self.last_access_times = reordered_access_times;
        self.name_char_masks = reordered_char_masks;
        self.dense_iteration_order_valid = true;
        self.structural_mutation_counter += 1;
    }

    fn invalidate_filename_index(&mut self) {
        self.filename_index_valid = false;
        self.filename_trigram_postings.clear();
        self.filename_trigram_posting_capacity_slots = 0;
        self.filename_exceptional_entries.clear();
    }

    fn add_filename_index_entry(&mut self, index: u32) {
        if !self.filename_index_valid {
            return;
        }
        let name = self.name_pool.get(self.entries[index as usize].name_id);
        if name_requires_candidate_side_set(name) {
            if self.filename_index_building {
                self.filename_exceptional_entries.push(index);
            } else {
                insert_sorted(&mut self.filename_exceptional_entries, index);
            }
        }
        let folded = fold_ascii_utf16(name);
        for trigram in unique_trigrams(&folded) {
            let posting = self.filename_trigram_postings.entry(trigram).or_default();
            let old_cap = posting.capacity();
            if self.filename_index_building {
                posting.push(index);
            } else {
                insert_sorted(posting, index);
            }
            let new_cap = posting.capacity();
            if new_cap != old_cap {
                self.filename_trigram_posting_capacity_slots = self
                    .filename_trigram_posting_capacity_slots
                    .saturating_sub(old_cap)
                    .saturating_add(new_cap);
            }
        }
    }

    fn remove_filename_index_entry(&mut self, index: u32, name_id: NameId) {
        if !self.filename_index_valid {
            return;
        }
        let name = self.name_pool.get(name_id);
        let exceptional = name_requires_candidate_side_set(name);
        let folded = fold_ascii_utf16(name);
        let trigrams = unique_trigrams(&folded);
        if exceptional {
            erase_sorted(&mut self.filename_exceptional_entries, index);
        }
        for trigram in trigrams {
            let mut remove_key = false;
            if let Some(posting) = self.filename_trigram_postings.get_mut(&trigram) {
                erase_sorted(posting, index);
                if posting.is_empty() {
                    remove_key = true;
                }
            }
            if remove_key && let Some(removed) = self.filename_trigram_postings.remove(&trigram) {
                self.filename_trigram_posting_capacity_slots = self
                    .filename_trigram_posting_capacity_slots
                    .saturating_sub(removed.capacity());
            }
        }
    }

    fn rebuild_filename_index(&mut self) {
        self.filename_trigram_postings.clear();
        self.filename_trigram_posting_capacity_slots = 0;
        self.filename_exceptional_entries.clear();
        self.filename_index_valid = true;
        self.filename_index_building = true;

        let mut indices = Vec::with_capacity(self.id_to_index.len());
        self.id_to_index.for_each_value(|&idx| indices.push(idx));
        for index in indices {
            self.add_filename_index_entry(index);
        }
        for posting in self.filename_trigram_postings.values_mut() {
            posting.sort_unstable();
            posting.dedup();
        }
        self.filename_exceptional_entries.sort_unstable();
        self.filename_exceptional_entries.dedup();
        self.filename_index_building = false;
    }

    fn shrink_bulk_rebuild_capacity(&mut self) {
        const K_MATERIAL_SLACK_BYTES: usize = 256 * 1024;
        let mut slack_bytes = self.name_pool.growth_slack_bytes();
        slack_bytes += self
            .parent_to_children
            .child_capacity_bytes()
            .saturating_sub(
                self.parent_to_children.child_link_count() * std::mem::size_of::<u32>(),
            );
        slack_bytes += (self.filename_exceptional_entries.capacity()
            - self.filename_exceptional_entries.len())
            * std::mem::size_of::<u32>();
        slack_bytes += (self.name_char_masks.capacity() - self.name_char_masks.len())
            * std::mem::size_of::<u64>();
        for posting in self.filename_trigram_postings.values() {
            slack_bytes += (posting.capacity() - posting.len()) * std::mem::size_of::<u32>();
        }
        if slack_bytes < K_MATERIAL_SLACK_BYTES {
            return;
        }
        self.name_pool.shrink_to_fit();
        self.parent_to_children.shrink_to_fit();
        self.filename_exceptional_entries.shrink_to_fit();
        self.name_char_masks.shrink_to_fit();
        let mut total_posting_cap = 0usize;
        for posting in self.filename_trigram_postings.values_mut() {
            posting.shrink_to_fit();
            total_posting_cap += posting.capacity();
        }
        self.filename_trigram_posting_capacity_slots = total_posting_cap;
    }
}

#[inline]
fn is_ascii_lower(name: &[u16]) -> bool {
    name.iter()
        .all(|&ch| ch <= 0x7f && !(ch >= u16::from(b'A') && ch <= u16::from(b'Z')))
}

#[inline]
fn is_ascii(name: &[u16]) -> bool {
    name.iter().all(|&ch| ch <= 0x7f)
}

#[inline]
fn fold_ascii_utf16(name: &[u16]) -> Vec<u16> {
    name.iter()
        .map(|&ch| {
            if ch >= u16::from(b'A') && ch <= u16::from(b'Z') {
                ch + (u16::from(b'a') - u16::from(b'A'))
            } else {
                ch
            }
        })
        .collect()
}

#[inline]
fn pack_trigram(value: &[u16], offset: usize) -> u64 {
    u64::from(value[offset])
        | (u64::from(value[offset + 1]) << 16)
        | (u64::from(value[offset + 2]) << 32)
}

fn unique_trigrams(value: &[u16]) -> Vec<u64> {
    if value.len() < 3 {
        return Vec::new();
    }
    let mut result = Vec::with_capacity(value.len() - 2);
    for idx in 0..=value.len() - 3 {
        result.push(pack_trigram(value, idx));
    }
    result.sort_unstable();
    result.dedup();
    result
}

#[inline]
fn insert_sorted(values: &mut Vec<u32>, value: u32) {
    if let Err(pos) = values.binary_search(&value) {
        values.insert(pos, value);
    }
}

#[inline]
fn erase_sorted(values: &mut Vec<u32>, value: u32) {
    if let Ok(pos) = values.binary_search(&value) {
        values.remove(pos);
    }
}

#[inline]
fn intersect_sorted(out: &mut Vec<u32>, left: &[u32], right: &[u32]) {
    let mut i = 0usize;
    let mut j = 0usize;
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
}

#[inline]
fn union_sorted(out: &mut Vec<u32>, left: &[u32], right: &[u32]) {
    let mut i = 0usize;
    let mut j = 0usize;
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => {
                out.push(left[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(right[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
    if i < left.len() {
        out.extend_from_slice(&left[i..]);
    }
    if j < right.len() {
        out.extend_from_slice(&right[j..]);
    }
}

#[inline]
fn saturating_add_assign(dest: &mut u64, value: u64, overflowed: &mut bool) {
    match dest.checked_add(value) {
        Some(sum) => *dest = sum,
        None => {
            *dest = u64::MAX;
            *overflowed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rec(id: u64, parent: u64, name: &str, size: u64) -> EntryRecord {
        EntryRecord {
            id: FileId::from_ntfs(id),
            parent_id: FileId::from_ntfs(parent),
            name: name.encode_utf16().collect(),
            size_bytes: size,
            allocated_size_bytes: size,
            allocated_size_known: true,
            ..EntryRecord::default()
        }
    }

    #[test]
    fn incremental_estimated_memory_bytes_matches_breakdown_exactly() {
        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        assert_eq!(
            proj.estimated_memory_bytes(),
            proj.get_memory_breakdown().modeled_category_bytes
        );

        for i in 1..=200u64 {
            proj.upsert(
                vol,
                &make_rec(i, 1, &format!("alpha_beta_{i:03}.rs"), i * 10),
            );
        }
        assert_eq!(
            proj.estimated_memory_bytes(),
            proj.get_memory_breakdown().modeled_category_bytes
        );

        // Same-name metadata update (should skip filename index churn and stay exact).
        for i in 1..=50u64 {
            proj.upsert(
                vol,
                &make_rec(i, 1, &format!("alpha_beta_{i:03}.rs"), i * 20),
            );
        }
        assert_eq!(
            proj.estimated_memory_bytes(),
            proj.get_memory_breakdown().modeled_category_bytes
        );

        // Rename updates.
        for i in 51..=100u64 {
            proj.upsert(vol, &make_rec(i, 1, &format!("gamma_delta_{i:03}.toml"), i));
        }
        assert_eq!(
            proj.estimated_memory_bytes(),
            proj.get_memory_breakdown().modeled_category_bytes
        );

        // Removals.
        for i in 1..=75u64 {
            proj.remove(vol, FileId::from_ntfs(i));
        }
        assert_eq!(
            proj.estimated_memory_bytes(),
            proj.get_memory_breakdown().modeled_category_bytes
        );

        // Bulk scan toggle + rebuild + shrink.
        proj.set_bulk_scan_active(true);
        assert_eq!(
            proj.estimated_memory_bytes(),
            proj.get_memory_breakdown().modeled_category_bytes
        );
        proj.set_bulk_scan_active(false);
        assert_eq!(
            proj.estimated_memory_bytes(),
            proj.get_memory_breakdown().modeled_category_bytes
        );
    }

    #[test]
    fn repeating_the_bulk_scan_state_keeps_the_filename_index() {
        let mut proj = Projection::new();
        proj.set_bulk_scan_active(false);
        assert!(proj.filename_index_valid);
        proj.set_bulk_scan_active(true);
        proj.set_bulk_scan_active(true);
        assert!(!proj.filename_index_valid);
        proj.set_bulk_scan_active(false);
        assert!(proj.filename_index_valid);

        // An index that was given up is rebuilt when a scan is reported over again.
        proj.invalidate_filename_index();
        proj.set_bulk_scan_active(false);
        assert!(proj.filename_index_valid);
    }
}
