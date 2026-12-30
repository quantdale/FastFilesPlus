//! Authoritative `IndexPipeline` owning `Store` + `Projection` with D4
//! commit-before-project invariant, non-blocking 3-path `SearchIndexed`,
//! snapshot exports, folder aggregates, store maintenance, and reconciliation.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ff_indexstore::compact_cache::{
    is_compact_cache_fresh_for_db, load_compact_cache, load_compact_cache_if_fresh,
    read_compact_cache_header, read_db_file_stamp, refresh_compact_cache_db_stamp,
    save_compact_cache, save_compact_cache_with_stamp,
};
use ff_indexstore::compact_index::{
    CompactBuildError, CompactBuildLimits, CompactSearchIndex, CompactStaging,
};
use ff_indexstore::entry_record::{EntryChange, EntryChangeKind, EntryFieldMask, EntryRecord};
use ff_indexstore::identity::{EntryKey, FileId, VolumeKey, VolumeRowId};
use ff_indexstore::projection::{
    FolderAggregate, MemoryBreakdown, MemoryDiagnostics, Projection, ProjectionEntry,
    ProjectionEntryCursor,
};
use ff_indexstore::read_session::{
    CandidatePlannerProbe, K_COLD_SEARCH_BATCH_ROWS, ReadSessionFaultPoint, StoreReadSession,
    StoreReadSessionOptions,
};
use ff_indexstore::reconciliation_seen::{
    K_DEFAULT_RECONCILIATION_SEEN_BUDGET_BYTES, K_ENTRY_KEY_BYTES, ReconciliationRemovalSpill,
    ReconciliationSeenSet, ReconciliationSpillHook,
};
use ff_indexstore::store::Store;
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::records::{
    K_USN_FIELD_ALLOCATED_SIZE_BYTES, K_USN_FIELD_ATTRIBUTES, K_USN_FIELD_CREATION_TIME,
    K_USN_FIELD_LAST_ACCESS_TIME, K_USN_FIELD_LAST_MODIFIED_TIME, K_USN_FIELD_MASK_ALL,
    K_USN_FIELD_NAME, K_USN_FIELD_PARENT_ID, K_USN_FIELD_SIZE_BYTES, MftRecordV1, MftRecordV2,
    UsnDeltaV1, UsnDeltaV2, UsnDeltaV3, upgrade_usn_delta_v1,
};
use ff_protocol::settings::{VolumeSetting, is_path_included};
use ff_protocol::snapshot_format::{
    DirectoryEnumerationStatus, PooledSnapshotDirectory, PooledSnapshotDirectoryBuilder,
    SnapshotDirectory, SnapshotDirectoryEntry,
};
use ff_protocol::storage_snapshot::{
    K_STORAGE_SNAPSHOT_MAX_BYTES, K_STORAGE_SNAPSHOT_MAX_NODES, StorageSnapshotNodeFlags,
    StorageSnapshotNodeWire, StorageSnapshotPayload, compute_storage_snapshot_byte_size,
};
use ff_protocol::ui_protocol::{
    IndexedSearchCandidate, IndexedSearchRequest, IndexedSearchResponse, IndexedSearchStatus,
    K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS, K_MAX_INDEXED_SEARCH_RESULT_COUNT,
    K_MAX_PATH_LENGTH_CHARS, is_indexed_search_scope_valid, is_indexed_search_sort_valid,
};
use ff_protocol::windows_path::{compare_windows_path_u16, windows_path_equal_u16};
use ff_search::needle::{compare_ordinal_u16, fold_ascii_u16};
use ff_search::path::same_volume;
use ff_search::query::{Candidate, CandidateView, FilterRegistry, Query, parse_query};
use ff_search::search::{
    SearchAccumulator, SearchDiagnostics, SearchRequest, SearchScope, SortField,
};
use parking_lot::{Condvar, Mutex};

use crate::compact_exclusions::excluded_records;
use crate::compact_overlay::{
    EntryIdentity, OverlayLog, OverlayRows, ResolvedOverlay, resolve_overlay,
};
use crate::volume_identity::resolve_drive_letter_for_volume_key;
use crate::win32_util::{normalize_path_u16, normalize_volume_prefix_u16};

const K_FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_ATTR_SPARSE_FILE: u32 = 0x0000_0200;
const K_ATTR_COMPRESSED: u32 = 0x0000_0800;
const K_ATTR_OFFLINE: u32 = 0x0000_1000;
const K_ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
const K_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const K_ATTR_CLOUD_MASK: u32 =
    K_ATTR_OFFLINE | K_ATTR_RECALL_ON_OPEN | K_ATTR_RECALL_ON_DATA_ACCESS;
const K_ATTR_SPARSE_OR_COMPRESSED_MASK: u32 = K_ATTR_SPARSE_FILE | K_ATTR_COMPRESSED;

const K_USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
const K_USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
const K_USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
const K_WAL_FORCE_CHECKPOINT_THRESHOLD_BYTES: u64 = 4000 * 4096;
const K_ERROR_NOT_ENOUGH_MEMORY: u32 = 8;

const K_HOT_CANDIDATE_CHUNK_ROWS: usize = 256;
const K_MAX_GENERATION_RESTARTS: usize = 3;
const K_MAX_DURABLE_FALLBACK_CONFIGURATION_RETRIES: usize = 2;
const K_MAXIMUM_FILENAME_INDEX_CANDIDATES: usize = 16 * 1024;
const K_ANALYZE_RECORD_THRESHOLD: u64 = 10_000;
/// Folders remembered as left out by a rule; when there are more, the earlier ones are forgotten.
const K_MAX_LEFT_OUT_FOLDERS: usize = 4_096;
const K_RECONCILIATION_ENUM_PAGE_ROWS: usize = 4_096;
const K_RECONCILIATION_REMOVAL_CHUNK_ROWS: usize = 5_000;

/// Default bounded top-of-tree snapshot directory count exported at rebuild/scan-complete.
pub const K_INITIAL_INDEXED_EXPORT_DIRECTORIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchPhase {
    WorkStarted,
    Matching,
    ColdStreaming,
    DurableFallback,
    GenerationValidation,
}

#[derive(Clone, Default)]
pub struct SearchTestHooks {
    pub on_phase: Option<Arc<dyn Fn(SearchPhase) + Send + Sync>>,
    pub force_canonical_cold_scan: bool,
    pub candidate_planner_probe: Option<Arc<dyn Fn(bool, usize) + Send + Sync>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecondaryPruningBoundary {
    MftRulePrune,
    UsnRulePrune,
    RebuildRulePrune,
    ReconciliationRemoval,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionAllocBoundary {
    MftBatch,
    UsnBatch,
}

pub type ReadSessionFaultCallback = Arc<dyn Fn(ReadSessionFaultPoint) -> bool + Send + Sync>;
pub type SecondaryPruningFaultInjector =
    Arc<dyn Fn(SecondaryPruningBoundary, VolumeRowId, &[EntryChange]) -> bool + Send + Sync>;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeWriteFaultBoundary {
    ApplyMftBatch,
    SetScanCursor,
    MarkScanComplete,
    SetJournalPosition,
    InvalidateForReconciliation,
    ReconciliationEnumIds,
    ReconciliationEnumPage { page_index: usize },
    ReconciliationRemoveChunk { chunk_index: usize },
    SetLastReconciliationTime,
}

pub type VolumeWriteFaultInjector =
    Arc<dyn Fn(VolumeWriteFaultBoundary, VolumeRowId) -> bool + Send + Sync>;
/// Test/diagnostic hook invoked OUTSIDE `IndexPipeline::state` lock immediately after
/// each reconciliation removal chunk commits (`volume_id`, `chunk_index`, `committed_total`).
pub type ReconciliationChunkCommittedHook = Arc<dyn Fn(VolumeRowId, usize, usize) + Send + Sync>;

/// Resource and contention diagnostics captured for the most recent reconciliation sweep
/// on a volume (B3–B4).
#[derive(Debug, Clone, Copy, Default)]
pub struct ReconciliationDiagnostics {
    pub seen_total_inserted: u64,
    pub seen_peak_resident_entries: usize,
    pub seen_peak_resident_bytes: usize,
    pub seen_spill_count: u64,
    pub seen_compaction_count: u64,
    pub seen_peak_spill_bytes: u64,
    pub seen_written_bytes: u64,
    pub seen_merge_read_bytes: u64,
    pub seen_peak_open_readers: usize,
    /// Time spent waiting for admitted spill work after discovery ended.
    pub evidence_wait_ms: f64,
    pub enum_pages: usize,
    pub enum_peak_page_ids: usize,
    pub enum_peak_page_bytes: usize,
    pub removal_staged_total: usize,
    pub removal_peak_resident_ids: usize,
    pub removal_peak_resident_bytes: usize,
    pub removal_peak_spill_bytes: u64,
    pub removal_chunks_committed: usize,
    pub committed_peak_chunk_ids: usize,
    pub committed_total_ids: usize,
    pub concurrent_mutations_fenced: usize,
    pub total_lock_hold_ms: f64,
    pub max_lock_hold_ms: f64,
    pub lock_acquisitions: usize,
    pub total_lock_wait_ms: f64,
    pub max_lock_wait_ms: f64,
}

/// Explicit outcome of `IndexPipeline::finish_reconciliation_pass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationPassOutcome {
    Completed,
    NotActive,
    Incomplete,
    EnumerationFailed,
    RemovalFailed { committed_removals: usize },
}

pub type ProjectionAllocFaultInjector =
    Arc<dyn Fn(ProjectionAllocBoundary, VolumeRowId) -> bool + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct SearchTimings {
    pub detailed_diagnostics: bool,
    pub projection_only: bool,
    pub sqlite_metadata_ms: f64,
    pub projection_traversal_ms: f64,
    pub query_parse_ms: f64,
    pub response_materialization_ms: f64,
    pub total_ms: f64,
    pub candidate_count: usize,
    pub projection_entries_visited: usize,
    pub projection_rows_examined: usize,
    pub name_pool_lookups: usize,
    pub empty_names_rejected: usize,
    pub name_views_constructed: usize,
    pub candidate_objects_materialized: usize,
    pub candidate_name_copies: usize,
    pub candidates_visited: usize,
    pub filename_index_candidate_count: usize,
    pub filename_index_used: bool,
    pub hot_rows_examined: usize,
    pub cold_rows_examined: usize,
    pub cold_volumes_searched: usize,
    pub store_stream_ms: f64,
    pub cold_search_used: bool,
    pub truncated: bool,
    pub cancelled: bool,
    pub search_generation: u64,
    pub query_visible_epoch: u64,
    pub dependency_set_epoch: u64,
    pub generation_restarts: usize,
    pub relevant_invalidations: usize,
    pub durable_fallback_attempts: usize,
    pub durable_fallback_rows_streamed: usize,
    pub durable_fallback_used: bool,
    pub durable_fallback_succeeded: bool,
    pub state_lock_wait_ms: f64,
    pub max_state_lock_hold_ms: f64,
    pub hot_lightweight_rows_captured: usize,
    pub hot_rows_rejected_before_materialization: usize,
    pub view_path_fallback_rows: usize,
    pub lightweight_capture_ms: f64,
    pub view_matching_ms: f64,
    pub survivor_materialization_ms: f64,
    pub view_path_used: bool,
    pub result_count: usize,
    pub peak_cold_live_records: usize,
    pub peak_cold_live_name_bytes: usize,
    pub durable_ancestor_sql_probes: u64,
    pub durable_ancestor_cache_hits: u64,
    pub durable_ancestor_cache_misses: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadPlaneDiagnostics {
    pub active_searches: usize,
    pub peak_searches: usize,
    pub active_durable_readers: usize,
    pub peak_durable_readers: usize,
    pub completed_searches: u64,
    pub cancelled_searches: u64,
    pub unavailable_searches: u64,
    pub reader_failures: u64,
    pub generation_restarts: u64,
    pub query_visible_epoch: u64,
    pub dependency_set_epoch: u64,
    pub query_visible_invalidations: u64,
    pub metadata_only_updates: u64,
    pub metadata_only_invalidations_avoided: u64,
    pub durable_fallbacks: u64,
    pub successful_durable_fallbacks: u64,
    pub failed_durable_fallbacks: u64,
    pub durable_fallback_rows_streamed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryMutationReason {
    EntryMutation,
    VolumeConfiguration,
    VolumeVisibility,
    Rebuild,
    Forget,
    ProjectionResidency,
    Lifecycle,
}

/// Seen evidence of one reconciliation pass.
///
/// The pipeline lock only admits work here. Sorting, spilling and merging run after that lock is
/// released, so a slow scratch volume delays the scan that produced the records and nothing else.
struct ReconciliationEvidence {
    seen: Mutex<Option<ReconciliationSeenSet>>,
    admitted: Mutex<usize>,
    idle: Condvar,
    failed: AtomicBool,
    cancelled: Arc<AtomicBool>,
}

impl ReconciliationEvidence {
    fn new(seen: ReconciliationSeenSet) -> Self {
        Self {
            cancelled: seen.cancel_flag(),
            seen: Mutex::new(Some(seen)),
            admitted: Mutex::new(0),
            idle: Condvar::new(),
            failed: AtomicBool::new(false),
        }
    }

    /// Waits for all admitted batches, then hands over the set. Returns `None` if any was lost.
    fn finish(&self) -> Option<ReconciliationSeenSet> {
        {
            let mut admitted = self.admitted.lock();
            while *admitted > 0 {
                self.idle.wait(&mut admitted);
            }
        }
        let seen = self.seen.lock().take();
        seen.filter(|_| !self.failed.load(Ordering::Acquire))
    }
}

/// One batch of observed IDs. It is admitted under the pipeline lock and delivered after its release.
/// Each applying thread holds at most one, so waiting evidence never exceeds the batches in flight.
struct AdmittedEvidence {
    evidence: Arc<ReconciliationEvidence>,
    ids: Vec<FileId>,
    delivered: bool,
}

impl AdmittedEvidence {
    fn deliver(mut self) {
        let mut seen = self.evidence.seen.lock();
        if !self.evidence.failed.load(Ordering::Acquire)
            && !self.evidence.cancelled.load(Ordering::Acquire)
            && let Some(set) = seen.as_mut()
        {
            self.delivered = self.ids.iter().all(|&id| set.insert(id));
        }
        if !self.delivered
            && let Some(set) = seen.as_mut()
        {
            set.clear();
        }
    }
}

impl Drop for AdmittedEvidence {
    fn drop(&mut self) {
        if !self.delivered {
            self.evidence.failed.store(true, Ordering::Release);
        }
        *self.evidence.admitted.lock() -= 1;
        self.evidence.idle.notify_all();
    }
}

/// Delivers a batch's evidence. Callers must have released the pipeline lock.
fn deliver_evidence(batch: Option<AdmittedEvidence>) {
    if let Some(batch) = batch {
        batch.deliver();
    }
}

struct ReconciliationPassState {
    pass_id: u64,
    config_epoch: u64,
    evidence: Arc<ReconciliationEvidence>,
    sweeping: bool,
    concurrent_seen: HashSet<FileId>,
    concurrent_seen_limit: usize,
    incomplete: bool,
}

impl ReconciliationPassState {
    fn new(pass_id: u64, config_epoch: u64, seen_set: ReconciliationSeenSet) -> Self {
        Self {
            pass_id,
            config_epoch,
            concurrent_seen_limit: seen_set.max_resident_entries(),
            evidence: Arc::new(ReconciliationEvidence::new(seen_set)),
            sweeping: false,
            concurrent_seen: HashSet::new(),
            incomplete: false,
        }
    }

    /// Records `id`, either as evidence to deliver after the lock is released or, once the sweep has
    /// started, as a concurrent change that must not be removed.
    fn record_seen(&mut self, id: FileId, batch: &mut Option<AdmittedEvidence>) {
        if self.incomplete {
            return;
        }
        if self.sweeping {
            if !self.concurrent_seen.contains(&id) {
                if self.concurrent_seen.len() >= self.concurrent_seen_limit {
                    self.incomplete = true;
                    self.concurrent_seen.clear();
                    return;
                }
                self.concurrent_seen.insert(id);
            }
            return;
        }
        batch
            .get_or_insert_with(|| {
                *self.evidence.admitted.lock() += 1;
                AdmittedEvidence {
                    evidence: Arc::clone(&self.evidence),
                    ids: Vec::new(),
                    delivered: false,
                }
            })
            .ids
            .push(id);
    }

    /// Marks the pass unusable and stops its spill work early. Scratch files are released by whoever
    /// drops the evidence last, which must not happen under the pipeline lock.
    fn abandon(&mut self) {
        self.incomplete = true;
        self.concurrent_seen.clear();
        self.evidence.cancelled.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
struct CompiledRule {
    path_u16: Vec<u16>,
    utf8_len: usize,
    include: bool,
}

#[derive(Clone)]
enum CachedDirRule {
    SubtreeUniform(bool),
    HasDescendantRules {
        self_included: bool,
        path_u16: Vec<u16>,
    },
}

#[derive(Clone)]
struct CompiledVolumeRules {
    enabled: bool,
    prefix_u16: Vec<u16>,
    rules: Vec<CompiledRule>,
    dir_cache: HashMap<FileId, CachedDirRule>,
}

impl CompiledVolumeRules {
    fn from_setting(setting: &VolumeSetting) -> Self {
        let mut prefix_u16: Vec<u16> = setting.key.encode_utf16().collect();
        if !prefix_u16.is_empty() && prefix_u16.last().copied() != Some(b'\\' as u16) {
            prefix_u16.push(b'\\' as u16);
        }
        let rules = setting
            .rules
            .iter()
            .filter_map(|r| {
                let trimmed = r.path.trim_end_matches(['\\', '/']);
                if trimmed.is_empty() {
                    return None;
                }
                Some(CompiledRule {
                    path_u16: trimmed.encode_utf16().collect(),
                    utf8_len: trimmed.len(),
                    include: r.include,
                })
            })
            .collect();
        Self {
            enabled: setting.enabled,
            prefix_u16,
            rules,
            dir_cache: HashMap::new(),
        }
    }

    fn eval_path(&self, canonical_u16: &[u16]) -> (bool, bool) {
        if !self.enabled {
            return (false, false);
        }
        let mut included = true;
        let mut longest_utf8 = 0usize;
        let mut has_descendant_rule = false;

        let base = if canonical_u16.last().copied() == Some(b'\\' as u16) {
            &canonical_u16[..canonical_u16.len() - 1]
        } else {
            canonical_u16
        };
        if base.is_empty() {
            has_descendant_rule = !self.rules.is_empty();
        }

        for rule in &self.rules {
            let rlen = rule.path_u16.len();
            if canonical_u16.len() >= rlen && rule.utf8_len >= longest_utf8 {
                let boundary = canonical_u16.len() == rlen
                    || canonical_u16[rlen] == b'\\' as u16
                    || canonical_u16[rlen] == b'/' as u16;
                if boundary && windows_path_equal_u16(&canonical_u16[..rlen], &rule.path_u16) {
                    longest_utf8 = rule.utf8_len;
                    included = rule.include;
                }
            }
            if !has_descendant_rule && rlen > base.len() {
                let next_ch = rule.path_u16[base.len()];
                if (next_ch == b'\\' as u16 || next_ch == b'/' as u16)
                    && windows_path_equal_u16(&rule.path_u16[..base.len()], base)
                {
                    has_descendant_rule = true;
                }
            }
        }
        (included, has_descendant_rule)
    }

    fn clear_cache(&mut self) {
        self.dir_cache.clear();
    }

    #[inline]
    fn is_record_included_fast(
        &mut self,
        projection: &Projection,
        volume_id: VolumeRowId,
        record: &EntryRecord,
        scratch: &mut Vec<u16>,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        if self.rules.is_empty() {
            return true;
        }
        if (record.attributes & K_FILE_ATTRIBUTE_DIRECTORY) == 0
            && record.parent_id != record.id
            && let Some(CachedDirRule::SubtreeUniform(inc)) = self.dir_cache.get(&record.parent_id)
        {
            return *inc;
        }
        self.is_entry_included(projection, volume_id, record.id, scratch)
    }

    fn is_entry_included(
        &mut self,
        projection: &Projection,
        volume_id: VolumeRowId,
        frn: FileId,
        scratch: &mut Vec<u16>,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        if self.rules.is_empty() {
            return true;
        }
        let Some(entry) = projection.find(volume_id, frn) else {
            return true;
        };
        let is_dir = (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;

        if entry.parent_frn == entry.frn {
            if let Some(cached) = self.dir_cache.get(&frn) {
                return match cached {
                    CachedDirRule::SubtreeUniform(inc) => *inc,
                    CachedDirRule::HasDescendantRules { self_included, .. } => *self_included,
                };
            }
            let root_path: &[u16] = if !self.prefix_u16.is_empty() {
                &self.prefix_u16
            } else {
                projection.names().get(entry.name_id)
            };
            let (inc, has_desc) = self.eval_path(root_path);
            let state = if has_desc {
                CachedDirRule::HasDescendantRules {
                    self_included: inc,
                    path_u16: root_path.to_vec(),
                }
            } else {
                CachedDirRule::SubtreeUniform(inc)
            };
            self.dir_cache.insert(frn, state);
            return inc;
        }

        if is_dir && let Some(cached) = self.dir_cache.get(&frn) {
            return match cached {
                CachedDirRule::SubtreeUniform(inc) => *inc,
                CachedDirRule::HasDescendantRules { self_included, .. } => *self_included,
            };
        }

        if let Some(parent_state) = self.dir_cache.get(&entry.parent_frn) {
            match parent_state {
                CachedDirRule::SubtreeUniform(inc) => {
                    let inc = *inc;
                    if is_dir {
                        self.dir_cache
                            .insert(frn, CachedDirRule::SubtreeUniform(inc));
                    }
                    return inc;
                }
                CachedDirRule::HasDescendantRules { path_u16, .. } => {
                    let name = projection.names().get(entry.name_id);
                    scratch.clear();
                    scratch.extend_from_slice(path_u16);
                    if !name.is_empty() {
                        if !scratch.is_empty() && scratch.last().copied() != Some(b'\\' as u16) {
                            scratch.push(b'\\' as u16);
                        }
                        scratch.extend_from_slice(name);
                    }
                    let (inc, has_desc) = self.eval_path(scratch);
                    if is_dir {
                        let state = if has_desc {
                            CachedDirRule::HasDescendantRules {
                                self_included: inc,
                                path_u16: scratch.clone(),
                            }
                        } else {
                            CachedDirRule::SubtreeUniform(inc)
                        };
                        self.dir_cache.insert(frn, state);
                    }
                    return inc;
                }
            }
        }

        // Cold path: walk ancestors upward until a cached dir or volume root is found.
        let max_depth = projection.entry_count().min(4096);
        let mut chain: Vec<(FileId, u32, bool)> = Vec::with_capacity(16);
        chain.push((frn, entry.name_id, is_dir));
        let mut cur_frn = entry.parent_frn;
        let mut cycle_guard: Option<HashSet<FileId>> = None;

        let anchor = loop {
            if let Some(cached) = self.dir_cache.get(&cur_frn) {
                break cached.clone();
            }
            if chain.len() > max_depth {
                return true;
            }
            let already_seen = if let Some(ref mut set) = cycle_guard {
                !set.insert(cur_frn)
            } else if chain.iter().any(|(id, _, _)| *id == cur_frn) {
                true
            } else {
                if chain.len() >= 32 {
                    let mut set = HashSet::with_capacity(64);
                    for &(id, _, _) in &chain {
                        set.insert(id);
                    }
                    set.insert(cur_frn);
                    cycle_guard = Some(set);
                }
                false
            };
            if already_seen {
                return true;
            }

            let Some(cur_entry) = projection.find(volume_id, cur_frn) else {
                // Missing ancestor -> `!reached_root` -> fail-open include without caching.
                return true;
            };
            if cur_entry.parent_frn == cur_entry.frn {
                let root_path: &[u16] = if !self.prefix_u16.is_empty() {
                    &self.prefix_u16
                } else {
                    projection.names().get(cur_entry.name_id)
                };
                let (inc, has_desc) = self.eval_path(root_path);
                let root_state = if has_desc {
                    CachedDirRule::HasDescendantRules {
                        self_included: inc,
                        path_u16: root_path.to_vec(),
                    }
                } else {
                    CachedDirRule::SubtreeUniform(inc)
                };
                self.dir_cache.insert(cur_frn, root_state.clone());
                break root_state;
            }
            let cur_is_dir = (cur_entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;
            chain.push((cur_frn, cur_entry.name_id, cur_is_dir));
            cur_frn = cur_entry.parent_frn;
        };

        let mut cur_state = anchor;
        let mut last_included = true;
        for &(node_frn, node_name_id, node_is_dir) in chain.iter().rev() {
            match cur_state {
                CachedDirRule::SubtreeUniform(inc) => {
                    last_included = inc;
                    if node_is_dir {
                        self.dir_cache
                            .insert(node_frn, CachedDirRule::SubtreeUniform(inc));
                    }
                }
                CachedDirRule::HasDescendantRules { ref path_u16, .. } => {
                    let name = projection.names().get(node_name_id);
                    scratch.clear();
                    scratch.extend_from_slice(path_u16);
                    if !name.is_empty() {
                        if !scratch.is_empty() && scratch.last().copied() != Some(b'\\' as u16) {
                            scratch.push(b'\\' as u16);
                        }
                        scratch.extend_from_slice(name);
                    }
                    let (inc, has_desc) = self.eval_path(scratch);
                    last_included = inc;
                    cur_state = if has_desc {
                        CachedDirRule::HasDescendantRules {
                            self_included: inc,
                            path_u16: scratch.clone(),
                        }
                    } else {
                        CachedDirRule::SubtreeUniform(inc)
                    };
                    if node_is_dir {
                        self.dir_cache.insert(node_frn, cur_state.clone());
                    }
                }
            }
        }
        last_included
    }
}

/// Separate disk-persistence outcome for `fastfiles.ffidx` saves.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactSaveOutcome {
    pub attempted: bool,
    pub saved: bool,
    pub skipped_superseded: bool,
}

/// Separate build, memory-publication, and disk-persistence outcome for
/// [`IndexPipeline::rebuild_compact_index_detailed`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactRebuildOutcome {
    pub built: bool,
    pub published: bool,
    pub superseded: bool,
    /// Entries changed during the build, and searches now use the new index together with those
    /// changes. Set along with `superseded`.
    pub published_with_changes: bool,
    pub covered_generation: u64,
    pub error: Option<CompactBuildError>,
    pub save: CompactSaveOutcome,
}

/// Final quiesced shutdown compact-cache readiness verdict.
pub enum ShutdownCompactSnapshot {
    /// Store was never open; leave any existing cache file untouched.
    StoreNotOpen,
    /// Store was open and this snapshot is proven to cover the final quiesced DB state.
    Settled(Arc<CompactSearchIndex>),
    /// Store was open, but final coverage is uncertain (rebuild failed, empty, or bypass active).
    Uncertain,
}

/// Action selected by [`CompactRefreshScheduler::decide`] for a tick.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CompactRefreshAction {
    None,
    Rebuild { persist_disk: bool },
    SaveOnly,
}

/// Timing and retry configuration for [`CompactRefreshScheduler`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CompactRefreshConfig {
    pub quiesce_delay: Duration,
    pub large_rebuild_cooldown: Duration,
    pub small_rebuild_cooldown: Duration,
    pub max_dirty_delay: Duration,
    pub disk_persist_interval: Duration,
    pub large_record_threshold: usize,
    pub save_retry_initial_delay: Duration,
    pub save_retry_max_delay: Duration,
    pub rebuild_retry_initial_delay: Duration,
    pub rebuild_retry_max_delay: Duration,
}

impl Default for CompactRefreshConfig {
    fn default() -> Self {
        Self {
            quiesce_delay: Duration::from_secs(3),
            large_rebuild_cooldown: Duration::from_secs(30),
            small_rebuild_cooldown: Duration::from_secs(2),
            max_dirty_delay: Duration::from_secs(60),
            disk_persist_interval: Duration::from_secs(10 * 60),
            large_record_threshold: 10_000,
            save_retry_initial_delay: Duration::from_secs(5),
            save_retry_max_delay: Duration::from_secs(5 * 60),
            rebuild_retry_initial_delay: Duration::from_secs(5),
            rebuild_retry_max_delay: Duration::from_secs(60),
        }
    }
}

/// Deterministic, fake-clock-testable scheduler for compact index rebuilds and bounded-retry
/// `.ffidx` disk persistence. Retains failed disk-save work independently of pending mutations
/// so a failed write never drops scheduled persistence, never retries every 250 ms, and never
/// rebuilds the in-memory index merely to retry saving.
#[derive(Clone, Debug)]
pub struct CompactRefreshScheduler {
    config: CompactRefreshConfig,
    was_scanning: bool,
    last_compact_refresh: Duration,
    last_disk_persist: Duration,
    last_seen_mutations: u64,
    mutations_quiet_since: Option<Duration>,
    dirty_since: Option<Duration>,
    disk_cache_dirty: bool,
    save_retry_failures: u32,
    next_save_retry_at: Option<Duration>,
    rebuild_retry_failures: u32,
    next_rebuild_retry_at: Option<Duration>,
    capacity_limit_blocked_mutations: Option<u64>,
}

impl CompactRefreshScheduler {
    #[must_use]
    pub fn new(now: Duration, config: CompactRefreshConfig) -> Self {
        Self {
            config,
            was_scanning: false,
            last_compact_refresh: now,
            last_disk_persist: now,
            last_seen_mutations: 0,
            mutations_quiet_since: None,
            dirty_since: None,
            disk_cache_dirty: false,
            save_retry_failures: 0,
            next_save_retry_at: None,
            rebuild_retry_failures: 0,
            next_rebuild_retry_at: None,
            capacity_limit_blocked_mutations: None,
        }
    }

    /// Marks disk persistence pending (e.g., if initial startup build succeeded in memory
    /// while disk write failed) and schedules a bounded retry if not already scheduled.
    pub fn mark_disk_save_failed(&mut self, now: Duration) {
        self.disk_cache_dirty = true;
        self.save_retry_failures = self.save_retry_failures.saturating_add(1);
        let delay = Self::bounded_backoff(
            self.config.save_retry_initial_delay,
            self.config.save_retry_max_delay,
            self.save_retry_failures,
        );
        self.next_save_retry_at = Some(now.saturating_add(delay));
    }

    #[must_use]
    pub fn is_disk_cache_dirty(&self) -> bool {
        self.disk_cache_dirty
    }

    #[must_use]
    pub fn next_save_retry_at(&self) -> Option<Duration> {
        self.next_save_retry_at
    }

    fn bounded_backoff(initial: Duration, max: Duration, failures: u32) -> Duration {
        let shift = failures.saturating_sub(1).min(16);
        let mult = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        initial.saturating_mul(mult).min(max)
    }

    #[must_use]
    pub fn decide(
        &mut self,
        now: Duration,
        scanning: bool,
        pending_mutations: u64,
        compact_record_count: usize,
        cache_file_exists: bool,
    ) -> CompactRefreshAction {
        let scan_just_finished = self.was_scanning && !scanning;
        self.was_scanning = scanning;

        if pending_mutations == 0 {
            self.dirty_since = None;
            self.mutations_quiet_since = None;
            self.last_seen_mutations = 0;
            self.capacity_limit_blocked_mutations = None;
        } else {
            self.dirty_since.get_or_insert(now);
            if pending_mutations != self.last_seen_mutations {
                self.last_seen_mutations = pending_mutations;
                self.mutations_quiet_since = Some(now);
                if self.capacity_limit_blocked_mutations != Some(pending_mutations) {
                    self.capacity_limit_blocked_mutations = None;
                }
            }
            if scanning {
                self.disk_cache_dirty = true;
            }
        }

        if scan_just_finished && (pending_mutations > 0 || self.disk_cache_dirty) {
            if pending_mutations > 0 {
                if self.capacity_limit_blocked_mutations == Some(pending_mutations) {
                    return CompactRefreshAction::None;
                }
                return CompactRefreshAction::Rebuild { persist_disk: true };
            }
            if self.next_save_retry_at.is_none_or(|retry| now >= retry) {
                return CompactRefreshAction::SaveOnly;
            }
            return CompactRefreshAction::None;
        }

        if !scanning && pending_mutations > 0 {
            if self.capacity_limit_blocked_mutations == Some(pending_mutations) {
                return CompactRefreshAction::None;
            }
            if self
                .next_rebuild_retry_at
                .is_some_and(|retry_at| now < retry_at)
            {
                return CompactRefreshAction::None;
            }
            let cooldown = if compact_record_count >= self.config.large_record_threshold {
                self.config.large_rebuild_cooldown
            } else {
                self.config.small_rebuild_cooldown
            };
            let quiet_ready = self
                .mutations_quiet_since
                .is_some_and(|t| now.saturating_sub(t) >= self.config.quiesce_delay);
            let max_delay_ready = self
                .dirty_since
                .is_some_and(|t| now.saturating_sub(t) >= self.config.max_dirty_delay);
            if now.saturating_sub(self.last_compact_refresh) >= cooldown
                && (quiet_ready || max_delay_ready)
            {
                let retry_allows_save = self.next_save_retry_at.is_none_or(|retry| now >= retry);
                let persist_due = now.saturating_sub(self.last_disk_persist)
                    >= self.config.disk_persist_interval
                    || !cache_file_exists
                    || (self.disk_cache_dirty && self.next_save_retry_at.is_some());
                return CompactRefreshAction::Rebuild {
                    persist_disk: persist_due && retry_allows_save,
                };
            }
            return CompactRefreshAction::None;
        }

        if !scanning && pending_mutations == 0 && self.disk_cache_dirty {
            let ready = if let Some(retry_at) = self.next_save_retry_at {
                now >= retry_at
            } else {
                now.saturating_sub(self.last_disk_persist) >= self.config.disk_persist_interval
                    || !cache_file_exists
            };
            if ready {
                return CompactRefreshAction::SaveOnly;
            }
        }

        CompactRefreshAction::None
    }

    pub fn record_rebuild_outcome(
        &mut self,
        now: Duration,
        persist_requested: bool,
        outcome: CompactRebuildOutcome,
    ) {
        if outcome.published {
            self.last_compact_refresh = now;
            self.rebuild_retry_failures = 0;
            self.next_rebuild_retry_at = None;
            self.capacity_limit_blocked_mutations = None;
            self.dirty_since = None;
            self.mutations_quiet_since = None;
            self.last_seen_mutations = 0;

            if persist_requested {
                if outcome.save.saved {
                    self.last_disk_persist = now;
                    self.disk_cache_dirty = false;
                    self.save_retry_failures = 0;
                    self.next_save_retry_at = None;
                } else if outcome.save.attempted {
                    self.mark_disk_save_failed(now);
                } else {
                    self.disk_cache_dirty = true;
                }
            } else {
                self.disk_cache_dirty = true;
            }
        } else if outcome.superseded {
            if persist_requested {
                self.disk_cache_dirty = true;
            }
            if outcome.published_with_changes {
                self.last_compact_refresh = now;
                self.rebuild_retry_failures = 0;
                self.next_rebuild_retry_at = None;
                self.dirty_since = Some(now);
            } else {
                // Changes that keep coming would defeat the next build as well.
                self.schedule_rebuild_retry(now);
            }
        } else if outcome
            .error
            .is_some_and(CompactBuildError::is_capacity_limit)
        {
            // Permanent compact format/capacity limit: do not spin retries until source
            // mutations change the dataset; live search continues serving accurate results.
            self.capacity_limit_blocked_mutations = Some(self.last_seen_mutations);
            self.next_rebuild_retry_at = None;
            if persist_requested {
                self.disk_cache_dirty = true;
            }
        } else {
            self.schedule_rebuild_retry(now);
            if persist_requested {
                self.disk_cache_dirty = true;
            }
        }
    }

    fn schedule_rebuild_retry(&mut self, now: Duration) {
        self.rebuild_retry_failures = self.rebuild_retry_failures.saturating_add(1);
        let delay = Self::bounded_backoff(
            self.config.rebuild_retry_initial_delay,
            self.config.rebuild_retry_max_delay,
            self.rebuild_retry_failures,
        );
        self.next_rebuild_retry_at = Some(now.saturating_add(delay));
    }

    pub fn record_save_outcome(&mut self, now: Duration, outcome: CompactSaveOutcome) {
        if outcome.saved {
            self.last_disk_persist = now;
            self.disk_cache_dirty = false;
            self.save_retry_failures = 0;
            self.next_save_retry_at = None;
        } else if outcome.attempted {
            self.mark_disk_save_failed(now);
        }
    }
}

#[doc(hidden)]
pub type CompactDiskSaveFaultHook = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

#[doc(hidden)]
pub type CompactStreamFaultHook = Arc<dyn Fn(VolumeRowId, usize) -> bool + Send + Sync>;

#[doc(hidden)]
#[derive(Clone, Default)]
pub struct CompactTestHooks {
    pub on_after_snapshot_acquired: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    pub on_before_publish: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    pub on_before_disk_save: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    pub fail_next_build: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub fail_disk_save: Option<CompactDiskSaveFaultHook>,
    pub stream_fault: Option<CompactStreamFaultHook>,
    pub build_limits: Option<CompactBuildLimits>,
}

struct PublishedCompactIndex {
    index: Arc<CompactSearchIndex>,
    /// Records the current rules keep out of searches. Replaced whenever a rule changes.
    excluded: Arc<[Range<u32>]>,
    covered_generation: u64,
    proven_fresh: bool,
    pre_open_loaded: bool,
}

#[derive(Default)]
struct CompactDiskSaveState {
    last_saved_by_path: HashMap<PathBuf, (u64, u64)>,
}

#[doc(hidden)]
pub type AggregateTraversalBatchHook = Arc<dyn Fn(VolumeRowId, FileId, usize) + Send + Sync>;

struct PipelineState {
    store: Store,
    projection: Projection,
    search_test_hooks: SearchTestHooks,
    compact_test_hooks: CompactTestHooks,
    read_session_fault_injector: Option<ReadSessionFaultCallback>,
    /// Volumes with a folder whose contents a rule kept out until it was moved.
    rescan_requests: HashSet<VolumeRowId>,
    /// Folders that journal records told of and a rule left out, so that one that is kept open since
    /// its creation can be told from a new one.
    left_out_folders: HashSet<(VolumeRowId, FileId)>,
    secondary_pruning_fault_injector: Option<SecondaryPruningFaultInjector>,
    projection_alloc_fault_injector: Option<ProjectionAllocFaultInjector>,
    volume_write_fault_injector: Option<VolumeWriteFaultInjector>,
    aggregate_batch_hook: Option<AggregateTraversalBatchHook>,
    cached_volume_prefixes: HashMap<VolumeRowId, Vec<u16>>,
    cached_volume_root_frns: HashMap<VolumeRowId, FileId>,
    managed_artifact_data_dirs: Vec<Vec<u16>>,
    managed_artifact_log_dirs: Vec<Vec<u16>>,
    volume_data_epochs: HashMap<VolumeRowId, u64>,
    volume_configuration_epochs: HashMap<VolumeRowId, u64>,
    /// Volumes whose stored scan rules are known to describe the rules that new rows come under.
    scan_rules_checked: HashSet<VolumeRowId>,
    volume_rules: HashMap<VolumeRowId, VolumeSetting>,
    compiled_volume_rules: HashMap<VolumeRowId, CompiledVolumeRules>,
    records_since_analyze: u64,
    projection_memory_warning_issued: bool,
    reconciliation_pass_seq: u64,
    reconciliation_seen: HashMap<VolumeRowId, ReconciliationPassState>,
    reconciliation_seen_budget_bytes: usize,
    reconciliation_spill_hook: Option<ReconciliationSpillHook>,
    reconciliation_chunk_committed_hook: Option<ReconciliationChunkCommittedHook>,
    last_reconciliation_diagnostics: HashMap<VolumeRowId, ReconciliationDiagnostics>,
    compact_overlay: OverlayLog,
    /// What was committed since the compact index being built took its snapshot.
    compact_build_log: OverlayLog,
}

struct PipelineCounters {
    query_visible_epoch: AtomicU64,
    dependency_set_epoch: AtomicU64,
    durable_configuration_set_epoch: AtomicU64,
    lifecycle_epoch: AtomicU64,
    maintenance_abort_generation: AtomicU64,
    shutdown_requested: AtomicBool,
    active_searches: AtomicUsize,
    peak_searches: AtomicUsize,
    active_durable_readers: AtomicUsize,
    peak_durable_readers: AtomicUsize,
    active_maintenance_ops: AtomicUsize,
    completed_searches: AtomicU64,
    cancelled_searches: AtomicU64,
    unavailable_searches: AtomicU64,
    reader_failures: AtomicU64,
    generation_restarts: AtomicU64,
    query_visible_invalidations: AtomicU64,
    metadata_only_updates: AtomicU64,
    metadata_only_invalidations_avoided: AtomicU64,
    durable_fallbacks: AtomicU64,
    successful_durable_fallbacks: AtomicU64,
    failed_durable_fallbacks: AtomicU64,
    durable_fallback_rows_streamed: AtomicU64,
}

impl Default for PipelineCounters {
    fn default() -> Self {
        Self {
            query_visible_epoch: AtomicU64::new(1),
            dependency_set_epoch: AtomicU64::new(1),
            durable_configuration_set_epoch: AtomicU64::new(1),
            lifecycle_epoch: AtomicU64::new(1),
            maintenance_abort_generation: AtomicU64::new(0),
            shutdown_requested: AtomicBool::new(false),
            active_searches: AtomicUsize::new(0),
            peak_searches: AtomicUsize::new(0),
            active_durable_readers: AtomicUsize::new(0),
            peak_durable_readers: AtomicUsize::new(0),
            active_maintenance_ops: AtomicUsize::new(0),
            completed_searches: AtomicU64::new(0),
            cancelled_searches: AtomicU64::new(0),
            unavailable_searches: AtomicU64::new(0),
            reader_failures: AtomicU64::new(0),
            generation_restarts: AtomicU64::new(0),
            query_visible_invalidations: AtomicU64::new(0),
            metadata_only_updates: AtomicU64::new(0),
            metadata_only_invalidations_avoided: AtomicU64::new(0),
            durable_fallbacks: AtomicU64::new(0),
            successful_durable_fallbacks: AtomicU64::new(0),
            failed_durable_fallbacks: AtomicU64::new(0),
            durable_fallback_rows_streamed: AtomicU64::new(0),
        }
    }
}

/// Authoritative engine index pipeline owning `Store` (SQLite WAL) and `Projection` (RAM),
/// plus an optional lock-free UFFS-inspired [`CompactSearchIndex`] accelerator.
pub struct IndexPipeline {
    state: Mutex<PipelineState>,
    counters: Arc<PipelineCounters>,
    compact_index: parking_lot::RwLock<Option<PublishedCompactIndex>>,
    compact_source_generation: AtomicU64,
    compact_mutations_since_build: AtomicU64,
    compact_bypass_active: AtomicBool,
    compact_disk_save_state: Mutex<CompactDiskSaveState>,
}

impl Default for IndexPipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl IndexPipeline {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(PipelineState {
                store: Store::new(),
                projection: Projection::new(),
                search_test_hooks: SearchTestHooks::default(),
                compact_test_hooks: CompactTestHooks::default(),
                read_session_fault_injector: None,
                rescan_requests: HashSet::new(),
                left_out_folders: HashSet::new(),
                secondary_pruning_fault_injector: None,
                projection_alloc_fault_injector: None,
                volume_write_fault_injector: None,
                aggregate_batch_hook: None,
                cached_volume_prefixes: HashMap::new(),
                cached_volume_root_frns: HashMap::new(),
                managed_artifact_data_dirs: Vec::new(),
                managed_artifact_log_dirs: Vec::new(),
                volume_data_epochs: HashMap::new(),
                volume_configuration_epochs: HashMap::new(),
                scan_rules_checked: HashSet::new(),
                volume_rules: HashMap::new(),
                compiled_volume_rules: HashMap::new(),
                records_since_analyze: 0,
                projection_memory_warning_issued: false,
                reconciliation_pass_seq: 0,
                reconciliation_seen: HashMap::new(),
                reconciliation_seen_budget_bytes: K_DEFAULT_RECONCILIATION_SEEN_BUDGET_BYTES,
                reconciliation_spill_hook: None,
                reconciliation_chunk_committed_hook: None,
                last_reconciliation_diagnostics: HashMap::new(),
                compact_overlay: OverlayLog::default(),
                compact_build_log: OverlayLog::default(),
            }),
            counters: Arc::new(PipelineCounters::default()),
            compact_index: parking_lot::RwLock::new(None),
            compact_source_generation: AtomicU64::new(1),
            compact_mutations_since_build: AtomicU64::new(0),
            compact_bypass_active: AtomicBool::new(false),
            compact_disk_save_state: Mutex::new(CompactDiskSaveState::default()),
        }
    }

    #[inline]
    fn note_compact_source_mutation_locked(&self, count: u64) {
        if count > 0 {
            self.compact_source_generation
                .fetch_add(1, Ordering::AcqRel);
            self.compact_mutations_since_build
                .fetch_add(count, Ordering::Release);
        }
    }

    /// Records a commit that changed only `changes`, so a search can bring the published compact
    /// index up to date without a rebuild. `count` is 0 for a commit that must not trigger one.
    ///
    /// Every commit to stored entries has to go through here, or advance the generation with
    /// [`Self::note_compact_source_mutation_locked`] when it reaches beyond single entries.
    fn note_compact_entry_changes_locked(
        &self,
        s: &mut PipelineState,
        volume_id: VolumeRowId,
        count: u64,
        changes: &[EntryChange],
    ) {
        let generation = self.compact_source_generation.load(Ordering::Acquire);
        let ids = changes.iter().map(|c| (volume_id, c.record.id));
        s.compact_build_log
            .record(generation, false, count > 0, ids.clone());
        s.compact_overlay.record(
            generation,
            self.compact_mutations_since_build.load(Ordering::Acquire) == 0,
            count > 0,
            ids,
        );
        self.note_compact_source_mutation_locked(count);
    }

    /// Sends searches to the read plane after a failed build, until the next good one.
    fn distrust_compact_index_locked(&self, s: &mut PipelineState) {
        if self.compact_mutations_since_build.load(Ordering::Acquire) == 0 {
            s.compact_overlay.clear();
            self.compact_mutations_since_build
                .store(1, Ordering::Release);
        }
    }

    #[inline]
    fn recompute_compact_bypass_locked(&self, s: &PipelineState) {
        let has_search_hooks = s.search_test_hooks.on_phase.is_some()
            || s.search_test_hooks.candidate_planner_probe.is_some()
            || s.search_test_hooks.force_canonical_cold_scan;
        self.compact_bypass_active
            .store(has_search_hooks, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn set_compact_test_hooks(&self, hooks: CompactTestHooks) {
        self.state.lock().compact_test_hooks = hooks;
    }

    #[must_use]
    pub fn compact_source_generation(&self) -> u64 {
        self.compact_source_generation.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn compact_published_generation(&self) -> Option<u64> {
        self.compact_index
            .read()
            .as_ref()
            .map(|p| p.covered_generation)
    }

    /// Loads a persisted binary `fastfiles.ffidx` compact search cache into RAM (~30–80 ms)
    /// so interactive searches run in 0.2–5 ms immediately at launch before SQLite opens.
    pub fn load_compact_cache(&self, cache_path: &Path) -> bool {
        let Some(loaded) = load_compact_cache(cache_path) else {
            return false;
        };
        if loaded.is_empty() {
            return false;
        }
        let s = self.state.lock();
        if s.store.is_open() {
            let live_digest = s.store.compute_compact_freshness_digest();
            if live_digest == 0 || loaded.source_entries_digest != live_digest {
                return false;
            }
        }
        let cur_gen = self.compact_source_generation.load(Ordering::Acquire);
        *self.compact_index.write() = Some(PublishedCompactIndex {
            excluded: excluded_records_locked(&s, &loaded),
            index: Arc::new(loaded),
            covered_generation: cur_gen,
            proven_fresh: true,
            pre_open_loaded: !s.store.is_open(),
        });
        self.compact_mutations_since_build
            .store(0, Ordering::Release);
        true
    }

    /// Loads `cache_path` ONLY when its 64-byte v4 header freshness stamp matches `db_path`
    /// (`size`, `mtime`, SQLite `file_change_counter`, clean WAL, and non-zero digest).
    /// Returns `false` if missing, corrupt, old-format, or stale so stale search results are
    /// never served.
    pub fn load_compact_cache_if_fresh(&self, cache_path: &Path, db_path: &Path) -> bool {
        let Some(loaded) = load_compact_cache_if_fresh(cache_path, db_path) else {
            return false;
        };
        if loaded.is_empty() {
            return false;
        }
        let s = self.state.lock();
        if s.store.is_open() {
            let live_digest = s.store.compute_compact_freshness_digest();
            if live_digest == 0 || loaded.source_entries_digest != live_digest {
                return false;
            }
        }
        let cur_gen = self.compact_source_generation.load(Ordering::Acquire);
        *self.compact_index.write() = Some(PublishedCompactIndex {
            excluded: excluded_records_locked(&s, &loaded),
            index: Arc::new(loaded),
            covered_generation: cur_gen,
            proven_fresh: true,
            pre_open_loaded: !s.store.is_open(),
        });
        self.compact_mutations_since_build
            .store(0, Ordering::Release);
        true
    }

    /// Verifies that the currently loaded [`CompactSearchIndex`] matches the open SQLite store's
    /// live freshness digest under canonical `state -> compact_index` lock order. Invalidates and
    /// drops the in-memory compact cache on mismatch.
    pub fn verify_compact_cache_matches_open_store(&self) -> bool {
        let s = self.state.lock();
        let mut guard = self.compact_index.write();
        if !s.store.is_open() || self.compact_bypass_active.load(Ordering::Acquire) {
            return false;
        }
        let live_digest = s.store.compute_compact_freshness_digest();
        if live_digest == 0 {
            *guard = None;
            return false;
        }
        if let Some(published) = guard.as_mut()
            && !published.index.is_empty()
            && published.index.source_entries_digest == live_digest
        {
            published.pre_open_loaded = false;
            published.proven_fresh = true;
            published.covered_generation = self.compact_source_generation.load(Ordering::Acquire);
            return true;
        }
        *guard = None;
        false
    }

    /// Rebuilds the lock-free [`CompactSearchIndex`] from live `Projection` (or directly from
    /// SQLite `Store` with low-RSS unmapping if any volume is cold / `Projection` is empty),
    /// publishes it generation-aware under `state -> compact_index` lock order, and optionally
    /// persists `cache_path` outside the critical section.
    pub fn rebuild_compact_index(&self, cache_path: Option<&Path>) -> bool {
        self.rebuild_compact_index_detailed(cache_path).published
    }

    /// Detailed variant of [`Self::rebuild_compact_index`] returning separate build,
    /// publication, supersession, and disk-save outcomes.
    pub fn rebuild_compact_index_detailed(
        &self,
        cache_path: Option<&Path>,
    ) -> CompactRebuildOutcome {
        self.rebuild_compact_index_inner(cache_path, false)
    }

    fn save_compact_index_generation(
        &self,
        arc: &Arc<CompactSearchIndex>,
        path: &Path,
        build_lifecycle: u64,
        build_gen: u64,
        fail_disk_save: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    ) -> CompactSaveOutcome {
        let mut disk_state = self.compact_disk_save_state.lock();
        if self.counters.lifecycle_epoch.load(Ordering::Acquire) != build_lifecycle
            || self.compact_source_generation.load(Ordering::Acquire) != build_gen
        {
            return CompactSaveOutcome {
                attempted: false,
                saved: false,
                skipped_superseded: true,
            };
        }
        if disk_state
            .last_saved_by_path
            .get(path)
            .is_some_and(|&(ep, g)| ep == build_lifecycle && g >= build_gen)
        {
            return CompactSaveOutcome {
                attempted: false,
                saved: false,
                skipped_superseded: true,
            };
        }
        let injected_fail = fail_disk_save.is_some_and(|f| f(path));
        let ok = !injected_fail && save_compact_cache(path, arc).is_ok();
        if ok {
            disk_state
                .last_saved_by_path
                .insert(path.to_path_buf(), (build_lifecycle, build_gen));
        }
        CompactSaveOutcome {
            attempted: true,
            saved: ok,
            skipped_superseded: false,
        }
    }

    fn rebuild_compact_index_inner(
        &self,
        cache_path: Option<&Path>,
        allow_during_shutdown: bool,
    ) -> CompactRebuildOutcome {
        if !allow_during_shutdown && self.counters.shutdown_requested.load(Ordering::Acquire) {
            return CompactRebuildOutcome::default();
        }
        if let Some(path) = cache_path
            && let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            self.add_managed_artifact_data_dir(parent);
        }
        // Resolve any missing volume drive prefixes outside the pipeline mutex first.
        let unresolved: Vec<(VolumeRowId, VolumeKey)> = {
            let s = self.state.lock();
            if !s.store.is_open() {
                return CompactRebuildOutcome::default();
            }
            s.store
                .get_all_volumes_without_entry_counts()
                .into_iter()
                .filter(|v| !s.cached_volume_prefixes.contains_key(&v.row_id))
                .map(|v| (v.row_id, v.key))
                .collect()
        };
        if !unresolved.is_empty() {
            let mut resolved = Vec::with_capacity(unresolved.len());
            for (row_id, key) in unresolved {
                if let Some(letter) = resolve_drive_letter_for_volume_key(&key) {
                    resolved.push((row_id, vec![letter, b':' as u16]));
                }
            }
            if !resolved.is_empty() {
                let mut s = self.state.lock();
                if s.store.is_open() {
                    for (row_id, prefix) in resolved {
                        s.cached_volume_prefixes.entry(row_id).or_insert(prefix);
                    }
                }
            }
        }

        enum ExtractedSource {
            HotStaging {
                staging: CompactStaging,
                entries_digest: u64,
            },
            ColdReadSession {
                session: StoreReadSession,
                vol_tuples: Vec<(VolumeRowId, VolumeKey, String, bool)>,
                source_db_size: u64,
                epoch: u64,
            },
            ColdInlineStaging {
                staging: CompactStaging,
                entries_digest: u64,
            },
        }

        // Phase 1 (brief critical section under `self.state`): capture generation, volume set,
        // and either pin a low-memory WAL `StoreReadSession` (cold on-disk builds) or extract
        // flat staging rows from `Projection` / in-memory `Store`. Never hold `self.state`
        // across cold SQLite streaming or CPU-heavy DFS/trigram/extension finalization.
        let (extracted, file_stamp, build_gen, build_lifecycle, hooks, limits, was_cold_build) = {
            let mut s = self.state.lock();
            if !s.store.is_open() {
                return CompactRebuildOutcome::default();
            }
            if s.compact_test_hooks
                .fail_next_build
                .as_ref()
                .is_some_and(|f| f())
            {
                return CompactRebuildOutcome::default();
            }
            let hooks = s.compact_test_hooks.clone();
            let limits = hooks.build_limits.unwrap_or_default();
            let build_gen = self.compact_source_generation.load(Ordering::Acquire);
            s.compact_build_log = OverlayLog::since(build_gen);
            let build_lifecycle = self.counters.lifecycle_epoch.load(Ordering::Acquire);
            let db_path = s.store.database_path_utf8().to_owned();
            if cache_path.is_some() {
                // Settle any pending WAL pages before reading the on-disk DB freshness stamp so
                // the saved `fastfiles.ffidx` header matches the settled DB even if the engine
                // later exits abruptly without running shutdown hooks.
                let _ = s.store.checkpoint_truncate();
            }
            let file_stamp = read_db_file_stamp(Path::new(&db_path));
            let source_db_size = file_stamp.map_or(0, |st| st.size_bytes);
            let epoch = self.counters.query_visible_epoch.load(Ordering::Acquire);
            let metas = s.store.get_all_volumes_without_entry_counts();
            let mut vol_tuples: Vec<(VolumeRowId, VolumeKey, String, bool)> =
                Vec::with_capacity(metas.len());
            let mut all_hot = true;
            for m in metas {
                if let Some(rule) = s.volume_rules.get(&m.row_id)
                    && !rule.enabled
                {
                    continue;
                }
                let prefix = s
                    .volume_rules
                    .get(&m.row_id)
                    .map(|r| normalize_volume_prefix_u16(&r.key))
                    .filter(|p| !p.is_empty())
                    .or_else(|| s.cached_volume_prefixes.get(&m.row_id).cloned())
                    .map(|u| String::from_utf16_lossy(&u))
                    .unwrap_or_default();
                if prefix.is_empty() {
                    continue;
                }
                if m.available && s.projection.needs_reload(m.row_id) {
                    all_hot = false;
                }
                vol_tuples.push((m.row_id, m.key, prefix, m.available));
            }
            if vol_tuples.is_empty() {
                return CompactRebuildOutcome::default();
            }

            if all_hot && s.projection.entry_count() > 0 {
                let entries_digest = s.store.compute_compact_freshness_digest();
                match CompactSearchIndex::try_extract_from_projection_with_limits(
                    &s.projection,
                    &vol_tuples,
                    source_db_size,
                    epoch,
                    limits,
                ) {
                    Ok(staging) => (
                        ExtractedSource::HotStaging {
                            staging,
                            entries_digest,
                        },
                        file_stamp,
                        build_gen,
                        build_lifecycle,
                        hooks,
                        limits,
                        false,
                    ),
                    Err(err) => {
                        self.distrust_compact_index_locked(&mut s);
                        return CompactRebuildOutcome {
                            built: false,
                            published: false,
                            superseded: false,
                            published_with_changes: false,
                            covered_generation: build_gen,
                            error: Some(err),
                            save: CompactSaveOutcome::default(),
                        };
                    }
                }
            } else {
                // On large cold-projection rebuilds, release any previous large CompactSearchIndex
                // before allocating the replacement so two ~180+ MiB indices never coexist in RAM
                // simultaneously. Concurrent searches fall back cleanly to WAL `StoreReadSession`.
                {
                    let mut compact_guard = self.compact_index.write();
                    if compact_guard
                        .as_ref()
                        .is_some_and(|existing| existing.index.record_count() >= 50_000)
                    {
                        *compact_guard = None;
                    }
                }
                // Release SQLite's 256 MiB mmap view and 64 MiB page cache BEFORE allocating the
                // compact index so cold-start peak RSS stays well below 160 MiB on 500k+ corpora.
                s.store.release_memory_for_cold_build();

                let is_memory_db = db_path.is_empty()
                    || db_path == ":memory:"
                    || db_path.starts_with("file::memory:");
                if !is_memory_db
                    && let Some(read_session) =
                        s.store
                            .open_read_session_with_options(StoreReadSessionOptions {
                                low_memory_mode: true,
                                ..Default::default()
                            })
                {
                    // `open_read_session_with_options` already pinned the WAL snapshot via
                    // `BEGIN; SELECT id FROM volumes LIMIT 1;` while holding `self.state`.
                    (
                        ExtractedSource::ColdReadSession {
                            session: read_session,
                            vol_tuples,
                            source_db_size,
                            epoch,
                        },
                        file_stamp,
                        build_gen,
                        build_lifecycle,
                        hooks,
                        limits,
                        true,
                    )
                } else {
                    let (entries_digest, counts_by_vol) =
                        s.store.compute_compact_freshness_digest_and_counts();
                    let extracted = if entries_digest == 0 {
                        Err(CompactBuildError::StoreReadFailed {
                            volume_row_id: VolumeRowId(0),
                        })
                    } else {
                        CompactSearchIndex::try_extract_from_store_with_limits(
                            &s.store,
                            &vol_tuples,
                            source_db_size,
                            epoch,
                            Some(&counts_by_vol),
                            hooks.stream_fault.as_deref(),
                            limits,
                        )
                    };
                    match extracted {
                        Ok(staging) => {
                            s.store.shrink_memory();
                            (
                                ExtractedSource::ColdInlineStaging {
                                    staging,
                                    entries_digest,
                                },
                                file_stamp,
                                build_gen,
                                build_lifecycle,
                                hooks,
                                limits,
                                true,
                            )
                        }
                        Err(err) => {
                            s.store.shrink_memory();
                            self.distrust_compact_index_locked(&mut s);
                            return CompactRebuildOutcome {
                                built: false,
                                published: false,
                                superseded: false,
                                published_with_changes: false,
                                covered_generation: build_gen,
                                error: Some(err),
                                save: CompactSaveOutcome::default(),
                            };
                        }
                    }
                }
            }
        };

        // Phase 2 (completely unlocked!): concurrent searches and MFT/USN commits progress freely
        // while cold SQLite streaming and DFS/trigram/extension materialization execute.
        if let Some(cb) = hooks.on_after_snapshot_acquired.as_ref() {
            cb(build_gen);
        }

        let (staging, entries_digest) = match extracted {
            ExtractedSource::HotStaging {
                staging,
                entries_digest,
            }
            | ExtractedSource::ColdInlineStaging {
                staging,
                entries_digest,
            } => (staging, entries_digest),
            ExtractedSource::ColdReadSession {
                mut session,
                vol_tuples,
                source_db_size,
                epoch,
            } => {
                let Some((entries_digest, counts_by_vol)) =
                    session.compute_compact_freshness_digest_and_counts()
                else {
                    drop(session);
                    self.distrust_compact_index_locked(&mut self.state.lock());
                    return CompactRebuildOutcome {
                        built: false,
                        published: false,
                        superseded: false,
                        published_with_changes: false,
                        covered_generation: build_gen,
                        error: Some(CompactBuildError::StoreReadFailed {
                            volume_row_id: VolumeRowId(0),
                        }),
                        save: CompactSaveOutcome::default(),
                    };
                };
                let extracted_res = CompactSearchIndex::try_extract_from_read_session_with_limits(
                    &mut session,
                    &vol_tuples,
                    source_db_size,
                    epoch,
                    &counts_by_vol,
                    hooks.stream_fault.as_deref(),
                    limits,
                );
                // Release the WAL read snapshot immediately before CPU-heavy finalization so we
                // never pin WAL checkpoints longer than necessary.
                drop(session);
                match extracted_res {
                    Ok(staging) => (staging, entries_digest),
                    Err(err) => {
                        self.distrust_compact_index_locked(&mut self.state.lock());
                        return CompactRebuildOutcome {
                            built: false,
                            published: false,
                            superseded: false,
                            published_with_changes: false,
                            covered_generation: build_gen,
                            error: Some(err),
                            save: CompactSaveOutcome::default(),
                        };
                    }
                }
            }
        };

        let mut built = staging.finalize();
        if let Some(st) = file_stamp {
            built.source_db_size = st.size_bytes;
            built.source_db_mtime_100ns = st.mtime_100ns;
            built.source_db_change_counter = st.change_counter;
        }
        built.source_entries_digest = entries_digest;

        if was_cold_build {
            let s = self.state.lock();
            if s.store.is_open() {
                s.store.shrink_memory();
            }
        }

        if built.is_empty() {
            return CompactRebuildOutcome::default();
        }
        let arc = Arc::new(built);

        if let Some(cb) = hooks.on_before_publish.as_ref() {
            cb(build_gen);
        }

        // Phase 3: Publish and acknowledge dirty state atomically under canonical
        // `state -> compact_index` lock order. Never allow an older generation to replace a
        // newer one or clear pending mutations committed after `build_gen` was captured.
        let (published, superseded, published_with_changes) = {
            let mut s = self.state.lock();
            let mut slot = self.compact_index.write();
            let cur_lifecycle = self.counters.lifecycle_epoch.load(Ordering::Acquire);
            let cur_gen = self.compact_source_generation.load(Ordering::Acquire);
            if cur_lifecycle != build_lifecycle
                || slot
                    .as_ref()
                    .is_some_and(|existing| existing.covered_generation >= build_gen)
            {
                (false, true, false)
            } else if cur_gen != build_gen
                && s.compact_build_log.base_generation(cur_gen) != Some(build_gen)
            {
                self.distrust_compact_index_locked(&mut s);
                (false, true, false)
            } else {
                *slot = Some(PublishedCompactIndex {
                    excluded: excluded_records_locked(&s, &arc),
                    index: Arc::clone(&arc),
                    covered_generation: build_gen,
                    proven_fresh: true,
                    pre_open_loaded: false,
                });
                if cur_gen == build_gen {
                    self.compact_mutations_since_build
                        .store(0, Ordering::Release);
                    (true, false, false)
                } else {
                    // Files change all the time on a busy drive. Dropping the build whenever one
                    // did would leave such a drive without an index for good.
                    s.compact_overlay = std::mem::take(&mut s.compact_build_log);
                    (false, true, true)
                }
            }
        };

        let mut save = CompactSaveOutcome::default();
        if published
            && let Some(path) = cache_path
            && (allow_during_shutdown || !self.counters.shutdown_requested.load(Ordering::Acquire))
        {
            if let Some(cb) = hooks.on_before_disk_save.as_ref() {
                cb(build_gen);
            }
            save = self.save_compact_index_generation(
                &arc,
                path,
                build_lifecycle,
                build_gen,
                hooks.fail_disk_save.as_deref(),
            );
        }

        CompactRebuildOutcome {
            built: true,
            published,
            superseded,
            published_with_changes,
            covered_generation: build_gen,
            error: None,
            save,
        }
    }

    /// Prepares a proven final compact snapshot AFTER all writers/producers have been stopped
    /// during shutdown and BEFORE [`Self::close`]. Never returns a stale snapshot when a late
    /// commit occurred or the final rebuild failed.
    #[must_use]
    pub fn prepare_settled_compact_snapshot_for_shutdown(&self) -> ShutdownCompactSnapshot {
        let (store_open, live_digest, already_current) = {
            let s = self.state.lock();
            if !s.store.is_open() {
                return ShutdownCompactSnapshot::StoreNotOpen;
            }
            if self.compact_bypass_active.load(Ordering::Acquire) {
                return ShutdownCompactSnapshot::Uncertain;
            }
            let live_digest = s.store.compute_compact_freshness_digest();
            let cur_gen = self.compact_source_generation.load(Ordering::Acquire);
            let existing = self.compact_index.read();
            let current_snap = existing.as_ref().and_then(|published| {
                if published.proven_fresh
                    && published.covered_generation == cur_gen
                    && self.compact_mutations_since_build.load(Ordering::Acquire) == 0
                    && live_digest != 0
                    && published.index.source_entries_digest == live_digest
                    && !published.index.is_empty()
                {
                    Some(Arc::clone(&published.index))
                } else {
                    None
                }
            });
            (true, live_digest, current_snap)
        };
        if !store_open {
            return ShutdownCompactSnapshot::StoreNotOpen;
        }
        if let Some(snap) = already_current {
            return ShutdownCompactSnapshot::Settled(snap);
        }
        if live_digest == 0 {
            return ShutdownCompactSnapshot::Uncertain;
        }

        let outcome = self.rebuild_compact_index_inner(None, true);
        if !outcome.published {
            return ShutdownCompactSnapshot::Uncertain;
        }

        let s = self.state.lock();
        if !s.store.is_open() || self.compact_bypass_active.load(Ordering::Acquire) {
            return ShutdownCompactSnapshot::Uncertain;
        }
        let final_digest = s.store.compute_compact_freshness_digest();
        let cur_gen = self.compact_source_generation.load(Ordering::Acquire);
        let guard = self.compact_index.read();
        match guard.as_ref() {
            Some(published)
                if published.proven_fresh
                    && published.covered_generation == cur_gen
                    && self.compact_mutations_since_build.load(Ordering::Acquire) == 0
                    && final_digest != 0
                    && published.index.source_entries_digest == final_digest
                    && !published.index.is_empty() =>
            {
                ShutdownCompactSnapshot::Settled(Arc::clone(&published.index))
            }
            _ => ShutdownCompactSnapshot::Uncertain,
        }
    }

    /// Returns a cloned `Arc` handle to the current in-memory [`CompactSearchIndex`], if any.
    #[must_use]
    pub fn compact_index_snapshot(&self) -> Option<Arc<CompactSearchIndex>> {
        self.compact_index
            .read()
            .as_ref()
            .map(|p| Arc::clone(&p.index))
    }

    /// Updates `cache_path`'s DB freshness stamp (or writes `cache_path` if missing/outdated)
    /// against a settled on-disk `db_path` after [`Self::close`].
    pub fn persist_compact_cache_settled(
        cache_path: &Path,
        db_path: &Path,
        compact: &CompactSearchIndex,
    ) -> bool {
        if compact.is_empty() || compact.source_entries_digest == 0 {
            return false;
        }
        let Some(stamp) = read_db_file_stamp(db_path) else {
            return false;
        };
        if stamp.wal_non_empty {
            return false;
        }
        if is_compact_cache_fresh_for_db(cache_path, db_path)
            && read_compact_cache_header(cache_path)
                .is_some_and(|hdr| hdr.source_entries_digest == compact.source_entries_digest)
        {
            return true;
        }
        if refresh_compact_cache_db_stamp(cache_path, db_path, compact.source_entries_digest)
            .unwrap_or(false)
        {
            return true;
        }
        save_compact_cache_with_stamp(
            cache_path,
            compact,
            stamp.size_bytes,
            stamp.mtime_100ns,
            stamp.change_counter,
            compact.source_entries_digest,
        )
        .is_ok()
    }

    /// Returns `true` if at least `min_mutations` index mutations occurred since the last
    /// [`Self::rebuild_compact_index`].
    #[must_use]
    pub fn compact_refresh_due(&self, min_mutations: u64) -> bool {
        self.compact_mutations_since_build.load(Ordering::Acquire) >= min_mutations
    }

    /// Returns the number of index mutations recorded since the last compact index build.
    #[must_use]
    pub fn compact_pending_mutations(&self) -> u64 {
        self.compact_mutations_since_build.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn compact_record_count(&self) -> usize {
        self.compact_index
            .read()
            .as_ref()
            .map_or(0, |p| p.index.record_count())
    }

    #[must_use]
    pub fn compact_source_db_size(&self) -> u64 {
        self.compact_index
            .read()
            .as_ref()
            .map_or(0, |p| p.index.source_db_size)
    }

    /// Persists the current in-memory [`CompactSearchIndex`] to `cache_path` if present and
    /// current, returning `true` iff disk replacement succeeded.
    pub fn save_compact_cache_now(&self, cache_path: &Path) -> bool {
        self.save_compact_cache_now_detailed(cache_path).saved
    }

    /// Detailed variant of [`Self::save_compact_cache_now`] that serializes saves outside
    /// `state`/`compact_index` and prevents older generations from replacing newer ones on disk.
    pub fn save_compact_cache_now_detailed(&self, cache_path: &Path) -> CompactSaveOutcome {
        let (idx, covered_gen, lifecycle, fail_disk_save) = {
            let s = self.state.lock();
            let guard = self.compact_index.read();
            let Some(published) = guard.as_ref() else {
                return CompactSaveOutcome::default();
            };
            if published.index.is_empty() || !published.proven_fresh {
                return CompactSaveOutcome::default();
            }
            let cur_gen = self.compact_source_generation.load(Ordering::Acquire);
            if published.covered_generation != cur_gen {
                return CompactSaveOutcome {
                    attempted: false,
                    saved: false,
                    skipped_superseded: true,
                };
            }
            (
                Arc::clone(&published.index),
                published.covered_generation,
                self.counters.lifecycle_epoch.load(Ordering::Acquire),
                s.compact_test_hooks.fail_disk_save.clone(),
            )
        };
        self.save_compact_index_generation(
            &idx,
            cache_path,
            lifecycle,
            covered_gen,
            fail_disk_save.as_deref(),
        )
    }

    pub fn open(&self, db_path_utf8: &str, out_integrity_failed: Option<&mut bool>) -> bool {
        self.counters
            .shutdown_requested
            .store(false, Ordering::Release);
        self.counters.lifecycle_epoch.fetch_add(1, Ordering::AcqRel);

        // Close any previously open store before opening the new one, then release
        // `self.state` while `Store::open_with_abort` runs so concurrent searches,
        // snapshots, and shutdown never block behind a multi-second `PRAGMA quick_check`.
        {
            let mut s = self.state.lock();
            if s.store.is_open() {
                s.store.close(true);
                *self.compact_index.write() = None;
                self.compact_source_generation
                    .fetch_add(1, Ordering::AcqRel);
                self.compact_mutations_since_build
                    .store(0, Ordering::Release);
            }
            s.records_since_analyze = 0;
            s.projection_memory_warning_issued = false;
        }

        let counters_for_abort = Arc::clone(&self.counters);
        let mut new_store = Store::new();
        let res = new_store.open_with_abort(
            db_path_utf8,
            Some(move || {
                counters_for_abort
                    .shutdown_requested
                    .load(Ordering::Acquire)
            }),
        );
        if let Some(flag) = out_integrity_failed {
            *flag = res.integrity_failed;
        }
        if !res.opened {
            return false;
        }

        let mut s = self.state.lock();
        if self.counters.shutdown_requested.load(Ordering::Acquire) {
            new_store.close(false);
            return false;
        }
        s.store = new_store;
        s.records_since_analyze = 0;
        s.projection_memory_warning_issued = false;
        s.projection = Projection::new();
        s.volume_data_epochs.clear();
        s.volume_configuration_epochs.clear();
        s.scan_rules_checked.clear();
        s.cached_volume_prefixes.clear();
        s.cached_volume_root_frns.clear();
        s.managed_artifact_data_dirs.clear();
        s.managed_artifact_log_dirs.clear();
        register_default_managed_artifact_dirs_locked(&mut s, db_path_utf8);
        for compiled in s.compiled_volume_rules.values_mut() {
            compiled.clear_cache();
        }
        let existing_volumes = s.store.get_all_volumes_without_entry_counts();
        {
            let mut compact_guard = self.compact_index.write();
            if let Some(published) = compact_guard.as_mut() {
                if published.pre_open_loaded {
                    let live_digest = s.store.compute_compact_freshness_digest();
                    if live_digest != 0
                        && published.index.source_entries_digest == live_digest
                        && !self.compact_bypass_active.load(Ordering::Acquire)
                    {
                        published.pre_open_loaded = false;
                        published.proven_fresh = true;
                        published.covered_generation =
                            self.compact_source_generation.load(Ordering::Acquire);
                    } else {
                        *compact_guard = None;
                    }
                } else {
                    *compact_guard = None;
                }
            }
        }
        advance_query_visible_epoch_locked(
            &mut s,
            &self.counters,
            VolumeRowId(0),
            QueryMutationReason::Lifecycle,
            true,
        );
        for meta in existing_volumes {
            s.projection.mark_volume_cold(meta.row_id);
            advance_query_visible_epoch_locked(
                &mut s,
                &self.counters,
                meta.row_id,
                QueryMutationReason::VolumeConfiguration,
                false,
            );
        }
        true
    }

    pub fn begin_shutdown(&self) {
        self.counters
            .shutdown_requested
            .store(true, Ordering::Release);
        self.counters
            .maintenance_abort_generation
            .fetch_add(1, Ordering::AcqRel);
        self.counters.lifecycle_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub fn notify_user_activity(&self) {
        self.counters
            .maintenance_abort_generation
            .fetch_add(1, Ordering::AcqRel);
    }

    /// Locks the state once store maintenance does not hold the database.
    ///
    /// `VACUUM` and `ANALYZE` write through a connection of their own, for much longer than a
    /// commit waits for the database. The commit would fail, and a failed journal batch costs a
    /// scan of the whole drive. Maintenance gets some time to finish and then has to stop.
    fn lock_state_for_write(&self) -> parking_lot::MutexGuard<'_, PipelineState> {
        const K_MAINTENANCE_GRACE: Duration = Duration::from_secs(10);
        const K_MAX_WAIT: Duration = Duration::from_secs(30);
        let started = Instant::now();
        let mut told_to_stop = false;
        loop {
            // Maintenance registers itself under this lock, so none starts while it is held.
            let state = self.state.lock();
            if self.counters.active_maintenance_ops.load(Ordering::Acquire) == 0
                || started.elapsed() >= K_MAX_WAIT
            {
                return state;
            }
            drop(state);
            if !told_to_stop && started.elapsed() >= K_MAINTENANCE_GRACE {
                told_to_stop = true;
                self.notify_user_activity();
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn try_emergency_close(&self) {
        self.begin_shutdown();
        let Some(mut s) = self.state.try_lock() else {
            return;
        };
        if !s.store.is_open() {
            return;
        }
        let truncate_wal = self.counters.active_durable_readers.load(Ordering::Acquire) == 0;
        s.store.close(truncate_wal);
    }

    pub fn close(&self) {
        self.begin_shutdown();
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.counters.active_maintenance_ops.load(Ordering::Acquire) > 0
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(1));
        }
        let mut s = self.state.lock();
        let truncate_wal = self.counters.active_durable_readers.load(Ordering::Acquire) == 0;
        s.store.close(truncate_wal);
        s.projection = Projection::new();
        *self.compact_index.write() = None;
        self.compact_source_generation
            .fetch_add(1, Ordering::AcqRel);
        self.compact_mutations_since_build
            .store(0, Ordering::Release);
        let mut retired = std::mem::take(&mut s.reconciliation_seen);
        for pass in retired.values_mut() {
            pass.abandon();
        }
        s.last_reconciliation_diagnostics.clear();
        s.volume_rules.clear();
        s.compiled_volume_rules.clear();
        self.recompute_compact_bypass_locked(&s);
        s.cached_volume_prefixes.clear();
        s.cached_volume_root_frns.clear();
        s.managed_artifact_data_dirs.clear();
        s.managed_artifact_log_dirs.clear();
        s.volume_data_epochs.clear();
        s.volume_configuration_epochs.clear();
        s.scan_rules_checked.clear();
        advance_query_visible_epoch_locked(
            &mut s,
            &self.counters,
            VolumeRowId(0),
            QueryMutationReason::Lifecycle,
            true,
        );
        s.records_since_analyze = 0;
        s.projection_memory_warning_issued = false;
        drop(s);
        drop(retired);
    }

    #[doc(hidden)]
    pub fn set_search_test_hooks(&self, hooks: SearchTestHooks) {
        let mut s = self.state.lock();
        s.search_test_hooks = hooks;
        self.recompute_compact_bypass_locked(&s);
    }

    #[doc(hidden)]
    pub fn set_read_session_fault_injector(&self, injector: Option<ReadSessionFaultCallback>) {
        self.state.lock().read_session_fault_injector = injector;
    }

    #[cfg(test)]
    pub fn request_rescan_for_testing(&self, volume_id: VolumeRowId) {
        request_rescan_locked(&mut self.state.lock(), volume_id);
    }

    /// Whether a folder came out of a place that a rule leaves out, so that only a scan can find
    /// what is in it. Asked once per move.
    pub fn take_rescan_request(&self, volume_id: VolumeRowId) -> bool {
        self.state.lock().rescan_requests.remove(&volume_id)
    }

    #[doc(hidden)]
    pub fn set_secondary_pruning_fault_injector(
        &self,
        injector: Option<SecondaryPruningFaultInjector>,
    ) {
        self.state.lock().secondary_pruning_fault_injector = injector;
    }

    #[doc(hidden)]
    pub fn set_projection_alloc_fault_injector(
        &self,
        injector: Option<ProjectionAllocFaultInjector>,
    ) {
        self.state.lock().projection_alloc_fault_injector = injector;
    }

    #[doc(hidden)]
    pub fn set_volume_write_fault_injector(&self, injector: Option<VolumeWriteFaultInjector>) {
        self.state.lock().volume_write_fault_injector = injector;
    }

    #[must_use]
    pub fn query_visible_epoch(&self) -> u64 {
        self.counters.query_visible_epoch.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn get_read_plane_diagnostics(&self) -> ReadPlaneDiagnostics {
        let c = &self.counters;
        ReadPlaneDiagnostics {
            active_searches: c.active_searches.load(Ordering::Relaxed),
            peak_searches: c.peak_searches.load(Ordering::Relaxed),
            active_durable_readers: c.active_durable_readers.load(Ordering::Relaxed),
            peak_durable_readers: c.peak_durable_readers.load(Ordering::Relaxed),
            completed_searches: c.completed_searches.load(Ordering::Relaxed),
            cancelled_searches: c.cancelled_searches.load(Ordering::Relaxed),
            unavailable_searches: c.unavailable_searches.load(Ordering::Relaxed),
            reader_failures: c.reader_failures.load(Ordering::Relaxed),
            generation_restarts: c.generation_restarts.load(Ordering::Relaxed),
            query_visible_epoch: c.query_visible_epoch.load(Ordering::Acquire),
            dependency_set_epoch: c.dependency_set_epoch.load(Ordering::Acquire),
            query_visible_invalidations: c.query_visible_invalidations.load(Ordering::Relaxed),
            metadata_only_updates: c.metadata_only_updates.load(Ordering::Relaxed),
            metadata_only_invalidations_avoided: c
                .metadata_only_invalidations_avoided
                .load(Ordering::Relaxed),
            durable_fallbacks: c.durable_fallbacks.load(Ordering::Relaxed),
            successful_durable_fallbacks: c.successful_durable_fallbacks.load(Ordering::Relaxed),
            failed_durable_fallbacks: c.failed_durable_fallbacks.load(Ordering::Relaxed),
            durable_fallback_rows_streamed: c
                .durable_fallback_rows_streamed
                .load(Ordering::Relaxed),
        }
    }

    #[must_use]
    pub fn get_checkpoint_diagnostics(&self) -> ff_indexstore::store::CheckpointDiagnostics {
        self.state.lock().store.checkpoint_diagnostics()
    }

    pub fn set_bulk_scan_active(&self, active: bool) {
        let mut s = self.state.lock();
        s.projection.set_bulk_scan_active(active);
        record_metadata_only_update(&self.counters);
    }

    pub fn run_store_maintenance(
        &self,
        user_idle: bool,
        vacuum_interval_hours: u64,
        vacuum_size_growth_percent: u64,
        should_abort: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) {
        struct MaintLease<'a>(&'a AtomicUsize);
        impl Drop for MaintLease<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }

        let start_activity_gen = self
            .counters
            .maintenance_abort_generation
            .load(Ordering::Acquire);

        let mut s = self.state.lock();
        if !s.store.is_open() || self.counters.shutdown_requested.load(Ordering::Acquire) {
            return;
        }
        s.store.checkpoint_passive();
        s.store
            .checkpoint_if_wal_exceeds(K_WAL_FORCE_CHECKPOINT_THRESHOLD_BYTES);

        let db_path = s.store.database_path_utf8().to_owned();
        let is_in_memory =
            db_path.is_empty() || db_path == ":memory:" || db_path.starts_with("file::memory:");
        let now_epoch_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let maint_epoch = self.counters.lifecycle_epoch.load(Ordering::Acquire);

        let make_abort_pred = || {
            let counters = Arc::clone(&self.counters);
            let ext = should_abort.clone();
            move || -> bool {
                counters.shutdown_requested.load(Ordering::Acquire)
                    || counters.lifecycle_epoch.load(Ordering::Acquire) != maint_epoch
                    || counters
                        .maintenance_abort_generation
                        .load(Ordering::Acquire)
                        != start_activity_gen
                    || ext.as_ref().is_some_and(|f| f())
            }
        };

        if is_in_memory {
            let check_aborted = || {
                self.counters.shutdown_requested.load(Ordering::Acquire)
                    || self.counters.lifecycle_epoch.load(Ordering::Acquire) != maint_epoch
                    || self
                        .counters
                        .maintenance_abort_generation
                        .load(Ordering::Acquire)
                        != start_activity_gen
                    || should_abort.as_ref().is_some_and(|f| f())
            };
            if s.records_since_analyze >= K_ANALYZE_RECORD_THRESHOLD
                && !check_aborted()
                && s.store.analyze(Some(make_abort_pred()))
            {
                s.records_since_analyze = 0;
            }
            if user_idle && !check_aborted() {
                let _ = s.store.optimize(Some(make_abort_pred()));
                if !check_aborted() {
                    s.store.vacuum_if_due(
                        true,
                        now_epoch_seconds,
                        vacuum_interval_hours,
                        vacuum_size_growth_percent,
                        Some(make_abort_pred()),
                    );
                }
            }
            record_metadata_only_update(&self.counters);
            return;
        }

        let should_analyze = s.records_since_analyze >= K_ANALYZE_RECORD_THRESHOLD;
        let mut last_vacuum_time = s.store.last_vacuum_time_seconds();
        let mut last_vacuum_size = s.store.last_vacuum_size_bytes();

        self.counters
            .active_maintenance_ops
            .fetch_add(1, Ordering::AcqRel);
        let _lease = MaintLease(&self.counters.active_maintenance_ops);

        let check_aborted = || {
            self.counters.shutdown_requested.load(Ordering::Acquire)
                || self.counters.lifecycle_epoch.load(Ordering::Acquire) != maint_epoch
                || self
                    .counters
                    .maintenance_abort_generation
                    .load(Ordering::Acquire)
                    != start_activity_gen
                || should_abort.as_ref().is_some_and(|f| f())
        };

        let (analyzed_ok, vacuumed_ok) = parking_lot::MutexGuard::unlocked(&mut s, || {
            // Monitor abort conditions asynchronously during SQLite calls by checking before/after;
            // also check abort inside `should_abort`.
            let mut analyzed = false;
            if should_analyze && !check_aborted() {
                analyzed = Store::analyze_database_file(&db_path, Some(make_abort_pred()));
            }
            let mut vacuumed = false;
            if user_idle && !check_aborted() {
                let _ = Store::optimize_database_file(&db_path, Some(make_abort_pred()));
                if !check_aborted() {
                    vacuumed = Store::vacuum_database_file_if_due(
                        &db_path,
                        now_epoch_seconds,
                        vacuum_interval_hours,
                        vacuum_size_growth_percent,
                        &mut last_vacuum_time,
                        &mut last_vacuum_size,
                        Some(make_abort_pred()),
                    );
                }
            }
            (analyzed, vacuumed)
        });

        if !s.store.is_open()
            || self.counters.lifecycle_epoch.load(Ordering::Acquire) != maint_epoch
        {
            return;
        }
        if analyzed_ok && !check_aborted() {
            s.records_since_analyze = 0;
        }
        if vacuumed_ok {
            s.store
                .note_vacuum_completed(last_vacuum_time, last_vacuum_size);
        }
        record_metadata_only_update(&self.counters);
    }

    pub fn rebuild_all(&self, mut on_volume_rebuilt: impl FnMut(VolumeRowId)) {
        let volume_ids = {
            let mut s = self.state.lock();
            let volumes = s.store.get_all_volumes();
            if !volumes.is_empty() {
                advance_residency_epochs_for_structural_change_locked(&mut s, &self.counters);
            }
            let mut rebuilt_ids = Vec::new();
            for meta in volumes {
                if self.counters.shutdown_requested.load(Ordering::Acquire) {
                    break;
                }
                let PipelineState {
                    ref store,
                    ref mut projection,
                    ref mut compiled_volume_rules,
                    ref secondary_pruning_fault_injector,
                    ..
                } = *s;
                let mut rebuild_ok =
                    projection.rebuild_volume_from_store(store, meta.row_id, meta.entry_count);
                if rebuild_ok && let Some(compiled) = compiled_volume_rules.get_mut(&meta.row_id) {
                    compiled.clear_cache();
                    let mut rule_excluded = Vec::new();
                    let mut scratch = Vec::with_capacity(256);
                    let read_ok = store.for_each_entry(meta.row_id, |rec| {
                        if !compiled.is_entry_included(
                            projection,
                            meta.row_id,
                            rec.id,
                            &mut scratch,
                        ) {
                            rule_excluded.push(EntryChange::remove(rec.id));
                        }
                    });
                    if !read_ok {
                        rebuild_ok = false;
                    } else if !rule_excluded.is_empty() {
                        let injected = secondary_pruning_fault_injector.as_ref().is_some_and(|f| {
                            f(
                                SecondaryPruningBoundary::RebuildRulePrune,
                                meta.row_id,
                                &rule_excluded,
                            )
                        });
                        let secondary_ok =
                            !injected && store.apply_batch(meta.row_id, &rule_excluded);
                        if secondary_ok {
                            let excluded_ids: Vec<FileId> =
                                rule_excluded.iter().map(|c| c.record.id).collect();
                            projection.remove_batch(meta.row_id, &excluded_ids, true);
                        } else {
                            rebuild_ok = false;
                        }
                    }
                }
                if rebuild_ok {
                    rebuilt_ids.push(meta.row_id);
                } else {
                    s.projection.mark_volume_cold(meta.row_id);
                }
            }
            // Pruning above may have removed rows that the overlay was not told about.
            s.compact_overlay.clear();
            maybe_report_projection_memory_pressure_locked(&mut s);
            for &vol_id in &rebuilt_ids {
                advance_query_visible_epoch_locked(
                    &mut s,
                    &self.counters,
                    vol_id,
                    QueryMutationReason::Rebuild,
                    false,
                );
            }
            rebuilt_ids
        };

        for id in volume_ids {
            on_volume_rebuilt(id);
        }
    }

    #[must_use]
    pub fn resolve_volume(&self, key: &VolumeKey) -> VolumeRowId {
        let mut s = self.state.lock();
        let mut found = s.store.get_or_create_volume(key);
        if found.is_none() {
            // A new drive needs a row, which cannot be written during store maintenance.
            drop(s);
            s = self.lock_state_for_write();
            found = s.store.get_or_create_volume(key);
        }
        let Some((id, created)) = found else {
            return VolumeRowId(0);
        };
        if created {
            if s.projection.entry_count() == 0 && self.compact_index.read().is_some() {
                s.projection.mark_volume_cold(id);
            }
            advance_query_visible_epoch_locked(
                &mut s,
                &self.counters,
                id,
                QueryMutationReason::VolumeConfiguration,
                true,
            );
        }
        id
    }

    #[must_use]
    pub fn get_volume_metadata(
        &self,
        id: VolumeRowId,
    ) -> Option<ff_indexstore::store::VolumeMetadata> {
        self.state.lock().store.get_volume_metadata(id)
    }

    #[must_use]
    pub fn get_all_volumes(&self) -> Vec<ff_indexstore::store::VolumeMetadata> {
        self.state.lock().store.get_all_volumes()
    }

    #[must_use]
    pub fn get_all_volumes_metadata(&self) -> Vec<ff_indexstore::store::VolumeMetadata> {
        self.state
            .lock()
            .store
            .get_all_volumes_without_entry_counts()
    }

    #[must_use]
    pub fn volume_rule_drive_letter(&self, volume_id: VolumeRowId) -> Option<u16> {
        let s = self.state.lock();
        let setting = s.volume_rules.get(&volume_id)?;
        let bytes = setting.key.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            Some(u16::from(bytes[0].to_ascii_uppercase()))
        } else {
            None
        }
    }

    #[must_use]
    pub fn is_volume_indexing_enabled(&self, volume_id: VolumeRowId) -> bool {
        let s = self.state.lock();
        s.store.is_open() && s.volume_rules.get(&volume_id).is_none_or(|r| r.enabled)
    }

    /// Whether the user's rules keep something in the folder's tree out of the index, which then
    /// can neither list the folder nor add up its size.
    #[must_use]
    pub fn index_may_omit_entries(&self, volume_id: VolumeRowId, folder: &[u16]) -> bool {
        let s = self.state.lock();
        s.compiled_volume_rules
            .get(&volume_id)
            .filter(|rules| !rules.rules.is_empty())
            .is_some_and(|rules| {
                let (included, has_rule_below) = rules.eval_path(&normalize_path_u16(folder));
                !included || has_rule_below
            })
    }

    #[must_use]
    pub fn volume_snapshot_epoch(&self, volume_id: VolumeRowId) -> (u64, u64) {
        let s = self.state.lock();
        let lifecycle = self.counters.lifecycle_epoch.load(Ordering::Acquire);
        let data_epoch = s.volume_data_epochs.get(&volume_id).copied().unwrap_or(0);
        let cfg_epoch = s
            .volume_configuration_epochs
            .get(&volume_id)
            .copied()
            .unwrap_or(0);
        (lifecycle, data_epoch.max(cfg_epoch))
    }

    #[must_use]
    pub fn has_indexed_entries(&self) -> bool {
        let s = self.state.lock();
        if s.projection.entry_count() > 0 {
            return true;
        }
        if !s.store.is_open() {
            return false;
        }
        for meta in s.store.get_all_volumes_without_entry_counts() {
            if s.store.count_entries_up_to(meta.row_id, 1) > 0 {
                return true;
            }
        }
        false
    }

    /// Applies the user's setting for a volume.
    ///
    /// The published compact index survives a rule change: it holds entries whatever the rules
    /// say, and [`PublishedCompactIndex::excluded`] leaves them out of searches.
    pub fn set_volume_rules(&self, volume_id: VolumeRowId, setting: VolumeSetting) {
        let mut s = self.state.lock();
        if let Some(prev) = s.volume_rules.get(&volume_id)
            && *prev == setting
        {
            return;
        }
        let had_setting = s.volume_rules.contains_key(&volume_id);
        let compiled = CompiledVolumeRules::from_setting(&setting.without_system_folder_rules());
        let normalized_prefix = normalize_volume_prefix_u16(&setting.key);
        let normalized_prefix_str = String::from_utf16_lossy(&normalized_prefix);
        let setting_enabled = setting.enabled;
        s.volume_rules.insert(volume_id, setting);
        s.compiled_volume_rules.insert(volume_id, compiled);
        s.scan_rules_checked.remove(&volume_id);
        s.compact_overlay.rules_changed();

        let cur_gen = self.compact_source_generation.load(Ordering::Acquire);
        let overlay_base_gen = s.compact_overlay.base_generation(cur_gen);
        let (has_compact, already_covered_by_compact) = {
            let mut guard = self.compact_index.write();
            if let Some(published) = guard.as_mut() {
                published.excluded = excluded_records_locked(&s, &published.index);
            }
            // The index has to hold the volume under this drive letter, or not at all when the
            // volume is turned off.
            let covered = guard.as_ref().is_some_and(|published| {
                let held = published
                    .index
                    .volumes
                    .iter()
                    .find(|v| v.row_id == volume_id);
                published.proven_fresh
                    && (published.covered_generation == cur_gen
                        || overlay_base_gen == Some(published.covered_generation))
                    && if setting_enabled {
                        !normalized_prefix_str.is_empty()
                            && held.is_some_and(|v| {
                                v.prefix.eq_ignore_ascii_case(&normalized_prefix_str)
                            })
                    } else {
                        held.is_none()
                    }
            });
            (guard.is_some(), covered)
        };
        if !already_covered_by_compact {
            self.compact_source_generation
                .fetch_add(1, Ordering::AcqRel);
            if had_setting || has_compact {
                self.compact_mutations_since_build
                    .fetch_add(1, Ordering::Release);
            }
        }

        advance_query_visible_epoch_locked(
            &mut s,
            &self.counters,
            volume_id,
            QueryMutationReason::VolumeConfiguration,
            true,
        );
    }

    pub fn apply_mft_batch(&self, volume_id: VolumeRowId, records: &[MftRecordV1]) -> bool {
        let changes: Vec<EntryChange> = records
            .iter()
            .map(|r| EntryChange::upsert(mft_v1_to_entry_record(r)))
            .collect();
        self.apply_mft_batch_changes(volume_id, &changes)
    }

    pub fn apply_mft_batch_v2(&self, volume_id: VolumeRowId, records: &[MftRecordV2]) -> bool {
        let changes: Vec<EntryChange> = records
            .iter()
            .map(|r| EntryChange::upsert(mft_v2_to_entry_record(r)))
            .collect();
        self.apply_mft_batch_changes(volume_id, &changes)
    }

    fn apply_mft_batch_changes(&self, volume_id: VolumeRowId, changes: &[EntryChange]) -> bool {
        let mut evidence = None;
        let applied = self.apply_mft_batch_locked(
            &mut self.lock_state_for_write(),
            volume_id,
            changes,
            &mut evidence,
        );
        deliver_evidence(evidence);
        applied
    }

    fn apply_mft_batch_locked(
        &self,
        s: &mut PipelineState,
        volume_id: VolumeRowId,
        changes: &[EntryChange],
        evidence: &mut Option<AdmittedEvidence>,
    ) -> bool {
        if s.volume_write_fault_injector
            .as_ref()
            .is_some_and(|f| f(VolumeWriteFaultBoundary::ApplyMftBatch, volume_id))
            || !note_rules_of_new_rows_locked(s, volume_id)
        {
            return false;
        }
        let Some(stats) = s.store.apply_batch_detailed(volume_id, changes) else {
            return false;
        };
        let effective_changes = stats.effective_changes();
        if effective_changes > 0 {
            self.note_compact_entry_changes_locked(s, volume_id, effective_changes as u64, changes);
            note_bulk_insert_for_planner_stats_locked(
                s,
                stats.inserted + stats.renamed + stats.metadata_changed,
            );
        }

        let has_rules = s.volume_rules.contains_key(&volume_id);
        let has_custom_path_rules = s
            .compiled_volume_rules
            .get(&volume_id)
            .is_some_and(|c| c.enabled && !c.rules.is_empty());
        let skip_projection_for_cold =
            s.projection.needs_reload(volume_id) && !has_custom_path_rules;

        let injected_alloc = s
            .projection_alloc_fault_injector
            .as_ref()
            .is_some_and(|f| f(ProjectionAllocBoundary::MftBatch, volume_id));
        if injected_alloc {
            return degrade_volume_cold_locked(
                s,
                &self.counters,
                volume_id,
                effective_changes > 0,
                has_rules,
            );
        }

        if !skip_projection_for_cold && effective_changes > 0 {
            for change in changes {
                s.projection.upsert(volume_id, &change.record);
            }
            maybe_report_projection_memory_pressure_locked(s);
        }

        let mut rule_excluded = Vec::new();
        {
            let PipelineState {
                ref projection,
                ref mut reconciliation_seen,
                ref mut compiled_volume_rules,
                ..
            } = *s;
            let mut reconciling = reconciliation_seen.get_mut(&volume_id);
            if let Some(compiled) = compiled_volume_rules.get_mut(&volume_id) {
                if !compiled.dir_cache.is_empty()
                    && changes
                        .iter()
                        .any(|c| compiled.dir_cache.contains_key(&c.record.id))
                {
                    compiled.clear_cache();
                }
                let mut scratch = Vec::with_capacity(256);
                let mut last_uniform_parent: Option<(FileId, bool)> = None;
                for change in changes {
                    let included = if !compiled.enabled {
                        false
                    } else if compiled.rules.is_empty() {
                        true
                    } else if (change.record.attributes & K_FILE_ATTRIBUTE_DIRECTORY) == 0
                        && change.record.parent_id != change.record.id
                    {
                        if let Some((cached_parent, cached_inc)) = last_uniform_parent
                            && cached_parent == change.record.parent_id
                        {
                            cached_inc
                        } else if let Some(CachedDirRule::SubtreeUniform(inc)) =
                            compiled.dir_cache.get(&change.record.parent_id)
                        {
                            let inc = *inc;
                            last_uniform_parent = Some((change.record.parent_id, inc));
                            inc
                        } else {
                            compiled.is_record_included_fast(
                                projection,
                                volume_id,
                                &change.record,
                                &mut scratch,
                            )
                        }
                    } else {
                        compiled.is_record_included_fast(
                            projection,
                            volume_id,
                            &change.record,
                            &mut scratch,
                        )
                    };
                    if let Some(rec) = reconciling.as_deref_mut()
                        && !rec.incomplete
                        && included
                    {
                        rec.record_seen(change.record.id, evidence);
                    }
                    if !included {
                        rule_excluded.push(EntryChange::remove(change.record.id));
                    }
                }
            } else if let Some(rec) = reconciling
                && !rec.incomplete
            {
                for change in changes {
                    rec.record_seen(change.record.id, evidence);
                }
            }
        }

        let mut prune_effective = 0usize;
        if !rule_excluded.is_empty() {
            let injected_prune = s
                .secondary_pruning_fault_injector
                .as_ref()
                .is_some_and(|f| {
                    f(
                        SecondaryPruningBoundary::MftRulePrune,
                        volume_id,
                        &rule_excluded,
                    )
                });
            let secondary_stats = if injected_prune {
                None
            } else {
                s.store.apply_batch_detailed(volume_id, &rule_excluded)
            };
            if let Some(p_stats) = secondary_stats {
                prune_effective = p_stats.effective_changes();
                if prune_effective > 0 {
                    self.note_compact_entry_changes_locked(
                        s,
                        volume_id,
                        prune_effective as u64,
                        &rule_excluded,
                    );
                }
                if !skip_projection_for_cold && prune_effective > 0 {
                    let excluded_ids: Vec<FileId> =
                        rule_excluded.iter().map(|c| c.record.id).collect();
                    s.projection.remove_batch(volume_id, &excluded_ids, true);
                }
            } else {
                if effective_changes > 0 {
                    advance_query_visible_epoch_locked(
                        s,
                        &self.counters,
                        volume_id,
                        QueryMutationReason::EntryMutation,
                        false,
                    );
                }
                if !skip_projection_for_cold {
                    if s.projection.enforce_memory_limit_now() {
                        advance_residency_epochs_for_structural_change_locked(s, &self.counters);
                    }
                    maybe_report_projection_memory_pressure_locked(s);
                }
                return false;
            }
        }

        if !skip_projection_for_cold && (effective_changes > 0 || prune_effective > 0) {
            if s.projection.enforce_memory_limit_now() {
                advance_residency_epochs_for_structural_change_locked(s, &self.counters);
            }
            maybe_report_projection_memory_pressure_locked(s);
        }
        if effective_changes > 0 || prune_effective > 0 {
            advance_query_visible_epoch_locked(
                s,
                &self.counters,
                volume_id,
                QueryMutationReason::EntryMutation,
                false,
            );
        } else {
            record_metadata_only_update(&self.counters);
        }
        true
    }

    pub fn apply_usn_batch(&self, volume_id: VolumeRowId, records: &[UsnDeltaV1]) -> bool {
        let upgraded: Vec<UsnDeltaV2> = records.iter().map(upgrade_usn_delta_v1).collect();
        self.apply_usn_batch_v2(volume_id, &upgraded)
    }

    pub fn apply_usn_batch_v2(&self, volume_id: VolumeRowId, records: &[UsnDeltaV2]) -> bool {
        let mut changes = Vec::with_capacity(records.len());
        let mut renamed_dirs = HashMap::new();
        // What is new has no contents that could have been left out.
        let mut created = HashSet::new();
        for record in records {
            if (record.fixed.reason & K_USN_REASON_FILE_DELETE) != 0 {
                changes.push(EntryChange::remove(FileId::from_ntfs(
                    record.fixed.file_reference_number,
                )));
            } else {
                let Some(fields) = to_entry_field_mask(record.fixed.field_mask) else {
                    return false;
                };
                let entry = usn_v2_to_entry_record(record);
                if (record.fixed.reason & K_USN_REASON_RENAME_NEW_NAME) != 0
                    && !created.contains(&entry.id)
                    && (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0
                {
                    // One record can tell of both, for a folder that is new or one kept open since.
                    let created = (record.fixed.reason & K_USN_REASON_FILE_CREATE) != 0;
                    *renamed_dirs.entry(entry.id).or_insert(false) |= created;
                } else if (record.fixed.reason & K_USN_REASON_FILE_CREATE) != 0 {
                    created.insert(entry.id);
                }
                changes.push(EntryChange::upsert_partial(entry, fields));
            }
        }
        self.apply_usn_batch_changes(volume_id, &changes, &renamed_dirs)
    }

    pub fn apply_usn_batch_v3(&self, volume_id: VolumeRowId, records: &[UsnDeltaV3]) -> bool {
        let mut changes = Vec::with_capacity(records.len());
        let mut renamed_dirs = HashMap::new();
        // What is new has no contents that could have been left out.
        let mut created = HashSet::new();
        for record in records {
            if (record.fixed.reason & K_USN_REASON_FILE_DELETE) != 0 {
                changes.push(EntryChange::remove(FileId::from_ntfs(
                    record.fixed.file_reference_number,
                )));
            } else {
                let Some(fields) = to_entry_field_mask(record.fixed.field_mask) else {
                    return false;
                };
                let entry = usn_v3_to_entry_record(record);
                if (record.fixed.reason & K_USN_REASON_RENAME_NEW_NAME) != 0
                    && !created.contains(&entry.id)
                    && (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0
                {
                    // One record can tell of both, for a folder that is new or one kept open since.
                    let created = (record.fixed.reason & K_USN_REASON_FILE_CREATE) != 0;
                    *renamed_dirs.entry(entry.id).or_insert(false) |= created;
                } else if (record.fixed.reason & K_USN_REASON_FILE_CREATE) != 0 {
                    created.insert(entry.id);
                }
                changes.push(EntryChange::upsert_partial(entry, fields));
            }
        }
        self.apply_usn_batch_changes(volume_id, &changes, &renamed_dirs)
    }

    fn apply_usn_batch_changes(
        &self,
        volume_id: VolumeRowId,
        changes: &[EntryChange],
        renamed_dirs: &HashMap<FileId, bool>,
    ) -> bool {
        let mut evidence = None;
        let applied = self.apply_usn_batch_locked(
            &mut self.lock_state_for_write(),
            volume_id,
            changes,
            renamed_dirs,
            &mut evidence,
        );
        deliver_evidence(evidence);
        applied
    }

    fn apply_usn_batch_locked(
        &self,
        s: &mut PipelineState,
        volume_id: VolumeRowId,
        changes: &[EntryChange],
        renamed_dirs: &HashMap<FileId, bool>,
        evidence: &mut Option<AdmittedEvidence>,
    ) -> bool {
        if !note_rules_of_new_rows_locked(s, volume_id) {
            return false;
        }
        let mut non_internal_mutations = 0usize;
        let has_rules = s.volume_rules.contains_key(&volume_id);
        let has_custom_path_rules = s
            .compiled_volume_rules
            .get(&volume_id)
            .is_some_and(|c| c.enabled && !c.rules.is_empty());
        // Rows of an excluded folder can remain, but without the way up to the drive's root.
        let mut unindexed_moved_dirs = Vec::new();
        if has_custom_path_rules {
            unindexed_moved_dirs.extend(
                renamed_dirs
                    .iter()
                    .filter(|&(&dir, &created)| {
                        (!created
                            || s.left_out_folders.contains(&(volume_id, dir))
                            || s.store.find_entry(volume_id, dir).is_some())
                            && !is_stored_folder_included(s, volume_id, dir)
                    })
                    .map(|(&dir, _)| dir),
            );
        }

        // Evaluate owned-artifact exclusion BEFORE applying the batch so moves/renames
        // into managed directories and removals of previously indexed entries are classified
        // against pre-mutation ownership (including earlier mutations in the same batch).
        let mut batch_overlay: HashMap<FileId, Option<(FileId, Vec<u16>)>> = HashMap::new();
        for c in changes {
            if !should_suppress_compact_invalidation_for_change(s, &batch_overlay, volume_id, c) {
                non_internal_mutations += 1;
            }
            match c.kind {
                EntryChangeKind::Upsert => {
                    batch_overlay.insert(
                        c.record.id,
                        Some((c.record.parent_id, c.record.name.clone())),
                    );
                }
                EntryChangeKind::Remove => {
                    batch_overlay.insert(c.record.id, None);
                }
            }
        }

        let Some(usn_stats) = s.store.apply_batch_detailed(volume_id, changes) else {
            return false;
        };
        let usn_effective = usn_stats.effective_changes();
        // Ignore self-induced USN churn ONLY from proven managed engine locations so
        // persisting `fastfiles.ffidx`, checkpointing `fastfiles.db`, or rotating
        // `diagnostics.log` never triggers a rebuild loop while user files with identical
        // basenames elsewhere always invalidate compact search results.
        if usn_effective > 0 {
            self.note_compact_entry_changes_locked(
                s,
                volume_id,
                non_internal_mutations.min(usn_effective) as u64,
                changes,
            );
        }
        let upsert_count = usn_stats.inserted + usn_stats.renamed + usn_stats.metadata_changed;
        if upsert_count > 0 {
            note_bulk_insert_for_planner_stats_locked(s, upsert_count);
        }

        let skip_projection_for_cold =
            s.projection.needs_reload(volume_id) && !has_custom_path_rules;

        let injected_alloc = s
            .projection_alloc_fault_injector
            .as_ref()
            .is_some_and(|f| f(ProjectionAllocBoundary::UsnBatch, volume_id));
        if injected_alloc {
            return degrade_volume_cold_locked(
                s,
                &self.counters,
                volume_id,
                !changes.is_empty(),
                has_rules,
            );
        }

        if !skip_projection_for_cold {
            for change in changes {
                match change.kind {
                    EntryChangeKind::Upsert => {
                        s.projection
                            .upsert_partial(volume_id, &change.record, change.fields);
                    }
                    EntryChangeKind::Remove => {
                        s.projection.remove(volume_id, change.record.id);
                    }
                }
            }
        }

        let mut rule_excluded = Vec::new();
        {
            let PipelineState {
                ref projection,
                ref mut reconciliation_seen,
                ref mut compiled_volume_rules,
                ref mut left_out_folders,
                ..
            } = *s;
            let mut reconciling = reconciliation_seen.get_mut(&volume_id);
            if let Some(compiled) = compiled_volume_rules.get_mut(&volume_id) {
                if !compiled.dir_cache.is_empty()
                    && changes.iter().any(|c| {
                        c.kind == EntryChangeKind::Remove
                            || (c.record.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0
                            || compiled.dir_cache.contains_key(&c.record.id)
                    })
                {
                    compiled.clear_cache();
                }
                let mut excluded_frns = HashSet::new();
                let mut scratch = Vec::with_capacity(256);
                for change in changes {
                    let folder = (volume_id, change.record.id);
                    if change.kind != EntryChangeKind::Upsert {
                        left_out_folders.remove(&folder);
                        continue;
                    }
                    let included = if !compiled.enabled {
                        false
                    } else if compiled.rules.is_empty() {
                        true
                    } else {
                        compiled.is_entry_included(
                            projection,
                            volume_id,
                            change.record.id,
                            &mut scratch,
                        )
                    };
                    if included {
                        left_out_folders.remove(&folder);
                        if let Some(rec) = reconciling.as_deref_mut()
                            && !rec.incomplete
                        {
                            rec.record_seen(change.record.id, evidence);
                        }
                    } else {
                        if (change.record.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0 {
                            remember_left_out_folder(left_out_folders, folder);
                        }
                        let mut stack = Vec::new();
                        if excluded_frns.insert(change.record.id) {
                            rule_excluded.push(EntryChange::remove(change.record.id));
                            stack.push((change.record.id, 0usize));
                        }
                        if !skip_projection_for_cold {
                            while let Some((cur_frn, depth)) = stack.pop() {
                                if depth >= 4096 {
                                    continue;
                                }
                                for &child_idx in projection.child_indices(volume_id, cur_frn) {
                                    let child = projection.entry_at(child_idx);
                                    if child.frn == cur_frn || !excluded_frns.insert(child.frn) {
                                        continue;
                                    }
                                    rule_excluded.push(EntryChange::remove(child.frn));
                                    if (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0 {
                                        let folder = (volume_id, child.frn);
                                        remember_left_out_folder(left_out_folders, folder);
                                    }
                                    stack.push((child.frn, depth + 1));
                                }
                            }
                        }
                    }
                }
            } else if let Some(rec) = reconciling
                && !rec.incomplete
            {
                for change in changes {
                    if change.kind == EntryChangeKind::Upsert {
                        rec.record_seen(change.record.id, evidence);
                    }
                }
            }
        }

        let mut prune_effective = 0usize;
        if !rule_excluded.is_empty() {
            let injected_prune = s
                .secondary_pruning_fault_injector
                .as_ref()
                .is_some_and(|f| {
                    f(
                        SecondaryPruningBoundary::UsnRulePrune,
                        volume_id,
                        &rule_excluded,
                    )
                });
            let secondary_stats = if injected_prune {
                None
            } else {
                s.store.apply_batch_detailed(volume_id, &rule_excluded)
            };
            if let Some(p_stats) = secondary_stats {
                prune_effective = p_stats.effective_changes();
                if prune_effective > 0 {
                    self.note_compact_entry_changes_locked(
                        s,
                        volume_id,
                        prune_effective as u64,
                        &rule_excluded,
                    );
                }
                if !skip_projection_for_cold && prune_effective > 0 {
                    let excluded_ids: Vec<FileId> =
                        rule_excluded.iter().map(|c| c.record.id).collect();
                    s.projection.remove_batch(volume_id, &excluded_ids, true);
                }
            } else {
                if usn_effective > 0 {
                    advance_query_visible_epoch_locked(
                        s,
                        &self.counters,
                        volume_id,
                        QueryMutationReason::EntryMutation,
                        false,
                    );
                }
                if !skip_projection_for_cold {
                    if s.projection.enforce_memory_limit_now() {
                        advance_residency_epochs_for_structural_change_locked(s, &self.counters);
                    }
                    maybe_report_projection_memory_pressure_locked(s);
                }
                return false;
            }
        }

        if !skip_projection_for_cold && (usn_effective > 0 || prune_effective > 0) {
            if s.projection.enforce_memory_limit_now() {
                advance_residency_epochs_for_structural_change_locked(s, &self.counters);
            }
            maybe_report_projection_memory_pressure_locked(s);
        }
        if usn_effective > 0 || prune_effective > 0 {
            advance_query_visible_epoch_locked(
                s,
                &self.counters,
                volume_id,
                QueryMutationReason::EntryMutation,
                false,
            );
        } else {
            record_metadata_only_update(&self.counters);
        }
        if unindexed_moved_dirs
            .iter()
            .any(|&dir| is_stored_folder_included(s, volume_id, dir))
        {
            request_rescan_locked(s, volume_id);
        }
        true
    }

    pub fn set_volume_available(
        &self,
        id: VolumeRowId,
        available: bool,
        now_timestamp: u64,
    ) -> bool {
        let mut s = self.lock_state_for_write();
        let Some(visibility_changed) = s.store.set_volume_available(id, available, now_timestamp)
        else {
            return false;
        };
        if visibility_changed {
            self.note_compact_source_mutation_locked(1);
            s.cached_volume_prefixes.remove(&id);
            advance_query_visible_epoch_locked(
                &mut s,
                &self.counters,
                id,
                QueryMutationReason::VolumeVisibility,
                true,
            );
        } else {
            record_metadata_only_update(&self.counters);
        }
        true
    }

    pub fn set_scan_cursor(&self, id: VolumeRowId, cursor: &[u8]) -> bool {
        let s = self.lock_state_for_write();
        if s.volume_write_fault_injector
            .as_ref()
            .is_some_and(|f| f(VolumeWriteFaultBoundary::SetScanCursor, id))
        {
            return false;
        }
        let ok = s.store.set_scan_cursor(id, cursor);
        if ok {
            record_metadata_only_update(&self.counters);
        }
        ok
    }

    pub fn mark_scan_complete(&self, id: VolumeRowId) -> bool {
        let s = self.lock_state_for_write();
        if s.volume_write_fault_injector
            .as_ref()
            .is_some_and(|f| f(VolumeWriteFaultBoundary::MarkScanComplete, id))
        {
            return false;
        }
        let ok = s.store.mark_scan_complete(id);
        if ok {
            record_metadata_only_update(&self.counters);
        }
        ok
    }

    pub fn set_journal_position(&self, id: VolumeRowId, journal_id: u64, resume_usn: u64) -> bool {
        let s = self.lock_state_for_write();
        if s.volume_write_fault_injector
            .as_ref()
            .is_some_and(|f| f(VolumeWriteFaultBoundary::SetJournalPosition, id))
        {
            return false;
        }
        let ok = s.store.set_journal_position(id, journal_id, resume_usn);
        if ok {
            record_metadata_only_update(&self.counters);
        }
        ok
    }

    pub fn invalidate_volume_for_reconciliation(&self, id: VolumeRowId) -> bool {
        let s = self.lock_state_for_write();
        if s.volume_write_fault_injector
            .as_ref()
            .is_some_and(|f| f(VolumeWriteFaultBoundary::InvalidateForReconciliation, id))
        {
            return false;
        }
        let ok = s.store.invalidate_volume_for_reconciliation(id);
        if ok {
            record_metadata_only_update(&self.counters);
        }
        ok
    }

    /// The rules, as [`scan_rules_text`] writes them, that the volume was last scanned with.
    #[must_use]
    pub fn scanned_rules(&self, id: VolumeRowId) -> Option<String> {
        self.state.lock().store.scanned_rules(id)
    }

    /// Records the rules in force when a scan began, once its result is stored. Files that they
    /// left out are missing from the index until a full scan with others.
    pub fn set_scanned_rules(&self, id: VolumeRowId, rules: &str) -> bool {
        let mut s = self.lock_state_for_write();
        s.scan_rules_checked.remove(&id);
        s.store.set_scanned_rules(id, rules)
    }

    pub fn complete_reconciliation_metadata(
        &self,
        id: VolumeRowId,
        now_timestamp: u64,
        journal_baseline: Option<(u64, u64)>,
    ) -> bool {
        let s = self.lock_state_for_write();
        if let Some(f) = s.volume_write_fault_injector.as_ref()
            && (f(VolumeWriteFaultBoundary::SetLastReconciliationTime, id)
                || f(VolumeWriteFaultBoundary::MarkScanComplete, id)
                || (journal_baseline.is_some()
                    && f(VolumeWriteFaultBoundary::SetJournalPosition, id)))
        {
            return false;
        }
        let ok = s
            .store
            .complete_reconciliation_metadata(id, now_timestamp, journal_baseline);
        if ok {
            record_metadata_only_update(&self.counters);
        }
        ok
    }

    /// Explicitly configures the managed engine data/cache and log directories used to
    /// distinguish self-induced engine artifact USN writes from user files with identical names.
    pub fn set_managed_artifact_dirs(&self, data_dirs: &[PathBuf], log_dirs: &[PathBuf]) {
        let mut s = self.state.lock();
        s.managed_artifact_data_dirs.clear();
        s.managed_artifact_log_dirs.clear();
        for dir in data_dirs {
            push_unique_managed_dir(&mut s.managed_artifact_data_dirs, dir);
        }
        for dir in log_dirs {
            push_unique_managed_dir(&mut s.managed_artifact_log_dirs, dir);
        }
    }

    pub fn add_managed_artifact_data_dir(&self, dir: &Path) {
        let mut s = self.state.lock();
        push_unique_managed_dir(&mut s.managed_artifact_data_dirs, dir);
    }

    pub fn add_managed_artifact_log_dir(&self, dir: &Path) {
        let mut s = self.state.lock();
        push_unique_managed_dir(&mut s.managed_artifact_log_dirs, dir);
    }

    /// Whether `path` is one of the engine's own data or log directories.
    #[must_use]
    pub fn is_managed_artifact_dir(&self, path: &[u16]) -> bool {
        use std::os::windows::ffi::OsStringExt;
        let path = std::ffi::OsString::from_wide(path);
        let Some(dir) = normalize_windows_dir_u16(Path::new(&path)) else {
            return false;
        };
        let s = self.state.lock();
        s.managed_artifact_data_dirs.contains(&dir) || s.managed_artifact_log_dirs.contains(&dir)
    }

    pub fn set_last_reconciliation_time(&self, id: VolumeRowId, now_timestamp: u64) -> bool {
        let s = self.lock_state_for_write();
        if s.volume_write_fault_injector
            .as_ref()
            .is_some_and(|f| f(VolumeWriteFaultBoundary::SetLastReconciliationTime, id))
        {
            return false;
        }
        let ok = s.store.set_last_reconciliation_time(id, now_timestamp);
        if ok {
            record_metadata_only_update(&self.counters);
        }
        ok
    }

    pub fn forget_volume(&self, id: VolumeRowId) -> bool {
        let mut s = self.lock_state_for_write();
        if !s.store.forget_volume(id) {
            return false;
        }
        self.note_compact_source_mutation_locked(1);
        let retired = retire_reconciliation_pass(&mut s, id);
        s.last_reconciliation_diagnostics.remove(&id);
        s.cached_volume_root_frns.remove(&id);
        s.volume_rules.remove(&id);
        s.compiled_volume_rules.remove(&id);
        self.recompute_compact_bypass_locked(&s);
        s.projection.remove_volume(id, true);
        advance_query_visible_epoch_locked(
            &mut s,
            &self.counters,
            id,
            QueryMutationReason::Forget,
            true,
        );
        drop(s);
        drop(retired);
        true
    }

    /// Configures the per-volume resident tracking budget (in bytes) for reconciliation
    /// seen-sets before spilling sorted runs to temporary storage.
    pub fn set_reconciliation_seen_budget_bytes(&self, budget_bytes: usize) {
        self.state.lock().reconciliation_seen_budget_bytes = budget_bytes;
    }

    /// Installs a test hook that can pause or fail spill work of passes started afterwards.
    #[doc(hidden)]
    pub fn set_reconciliation_spill_hook(&self, hook: Option<ReconciliationSpillHook>) {
        self.state.lock().reconciliation_spill_hook = hook;
    }

    /// Installs an optional hook invoked outside `IndexPipeline::state` lock after each
    /// reconciliation removal chunk commits.
    pub fn set_reconciliation_chunk_committed_hook(
        &self,
        hook: Option<ReconciliationChunkCommittedHook>,
    ) {
        self.state.lock().reconciliation_chunk_committed_hook = hook;
    }

    /// Returns resource and lock-hold diagnostics from the most recent reconciliation
    /// pass on `id`, if one has run.
    #[must_use]
    pub fn last_reconciliation_diagnostics(
        &self,
        id: VolumeRowId,
    ) -> Option<ReconciliationDiagnostics> {
        self.state
            .lock()
            .last_reconciliation_diagnostics
            .get(&id)
            .copied()
    }

    pub fn begin_reconciliation_pass(&self, id: VolumeRowId) {
        let _ = self.begin_crawl_reconciliation_pass(id);
    }

    /// Starts a generation- and configuration-fenced reconciliation pass for `id`, returning
    /// its unique `pass_id`. Concurrent inserts on `id` are automatically tracked while
    /// obsolete passes or mid-pass configuration changes are rejected before pruning.
    pub fn begin_crawl_reconciliation_pass(&self, id: VolumeRowId) -> u64 {
        let mut s = self.state.lock();
        s.reconciliation_pass_seq = s.reconciliation_pass_seq.wrapping_add(1).max(1);
        let pass_id = s.reconciliation_pass_seq;
        let config_epoch = s.volume_configuration_epochs.get(&id).copied().unwrap_or(0);
        let spill_dir = resolve_reconciliation_spill_dir(s.store.database_path_utf8());
        let mut seen_set =
            ReconciliationSeenSet::new(spill_dir, s.reconciliation_seen_budget_bytes);
        seen_set.set_spill_hook(s.reconciliation_spill_hook.clone());
        let retired = retire_reconciliation_pass(&mut s, id);
        s.reconciliation_seen.insert(
            id,
            ReconciliationPassState::new(pass_id, config_epoch, seen_set),
        );
        record_metadata_only_update(&self.counters);
        drop(s);
        drop(retired);
        pass_id
    }

    #[must_use]
    pub fn is_reconciliation_pass_active(&self, id: VolumeRowId) -> bool {
        self.state.lock().reconciliation_seen.contains_key(&id)
    }

    pub fn abort_reconciliation_pass(&self, id: VolumeRowId) {
        let mut s = self.state.lock();
        let retired = retire_reconciliation_pass(&mut s, id);
        if retired.is_some() {
            record_metadata_only_update(&self.counters);
        }
        drop(s);
        drop(retired);
    }

    pub fn abort_crawl_reconciliation_pass(&self, id: VolumeRowId, pass_id: u64) {
        let mut s = self.state.lock();
        if s.reconciliation_seen
            .get(&id)
            .is_some_and(|p| p.pass_id == pass_id)
        {
            let retired = retire_reconciliation_pass(&mut s, id);
            record_metadata_only_update(&self.counters);
            drop(s);
            drop(retired);
        }
    }

    /// Lists the indexed direct children of `dir` as `(id, is_directory)`.
    #[must_use]
    pub fn indexed_children(&self, id: VolumeRowId, dir: FileId) -> Option<Vec<(FileId, bool)>> {
        let is_dir = |attributes: u32| (attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;
        let mut reader = {
            let s = self.state.lock();
            if !s.store.is_open() {
                return None;
            }
            if !s.projection.needs_reload(id) {
                let children = s.projection.child_indices(id, dir).iter();
                return Some(
                    children
                        .map(|&index| s.projection.entry_at(index))
                        .map(|child| (child.frn, is_dir(child.attributes)))
                        .collect(),
                );
            }
            s.store
                .open_read_session_with_options(make_read_session_options(&s, None))?
        };
        let _lease = CounterLease::new(
            &self.counters.active_durable_readers,
            &self.counters.peak_durable_readers,
        );
        let mut children = Vec::new();
        reader
            .for_each_direct_child_until(id, dir, |child| {
                children.push((child.id, is_dir(child.attributes)));
                true
            })
            .then_some(children)
    }

    /// Counts everything indexed below `dirs` as seen by crawl pass `pass_id`, so that finishing the
    /// pass keeps it. A crawl calls this for directories it could not read. Returns `false`, and the
    /// pass must then be aborted, when the rows could not all be listed.
    #[must_use]
    pub fn retain_subtrees_in_crawl_pass(
        &self,
        id: VolumeRowId,
        pass_id: u64,
        dirs: &[FileId],
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        const K_CHUNK: usize = 4096;
        if dirs.is_empty() {
            return true;
        }
        let reader = {
            let s = self.state.lock();
            if !s.store.is_open() {
                return false;
            }
            s.store
                .open_read_session_with_options(make_read_session_options(&s, None))
        };
        let Some(mut reader) = reader else {
            return false;
        };
        let _lease = CounterLease::new(
            &self.counters.active_durable_readers,
            &self.counters.peak_durable_readers,
        );
        let record = |ids: &mut Vec<FileId>| -> bool {
            let mut evidence = None;
            {
                let mut s = self.state.lock();
                let Some(pass) = s
                    .reconciliation_seen
                    .get_mut(&id)
                    .filter(|pass| pass.pass_id == pass_id)
                else {
                    return false;
                };
                for frn in ids.drain(..) {
                    pass.record_seen(frn, &mut evidence);
                }
            }
            deliver_evidence(evidence);
            true
        };
        let mut queued: HashSet<FileId> = dirs.iter().copied().collect();
        let mut pending: Vec<FileId> = queued.iter().copied().collect();
        let mut ids = Vec::with_capacity(K_CHUNK);
        while let Some(dir) = pending.pop() {
            let mut stopped = false;
            let listed = reader.for_each_direct_child_until(id, dir, |child| {
                ids.push(child.id);
                if (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0 && queued.insert(child.id) {
                    pending.push(child.id);
                }
                stopped = ids.len() >= K_CHUNK && (cancelled() || !record(&mut ids));
                !stopped
            });
            if !listed || stopped || cancelled() {
                return false;
            }
        }
        record(&mut ids)
    }

    #[must_use]
    pub fn finish_reconciliation_pass(&self, id: VolumeRowId) -> ReconciliationPassOutcome {
        self.finish_reconciliation_pass_inner(id, None)
    }

    #[must_use]
    pub fn finish_crawl_reconciliation_pass(
        &self,
        id: VolumeRowId,
        pass_id: u64,
    ) -> ReconciliationPassOutcome {
        self.finish_reconciliation_pass_inner(id, Some(pass_id))
    }

    /// Confirms that sweep `pass_id` may still act on `id`. An obsolete sweep is unregistered.
    fn check_sweep_locked(
        &self,
        s: &mut PipelineState,
        id: VolumeRowId,
        pass_id: u64,
        config_epoch: u64,
        lifecycle_epoch: u64,
    ) -> Result<(), ReconciliationPassOutcome> {
        let Some(pass) = s
            .reconciliation_seen
            .get(&id)
            .filter(|pass| pass.pass_id == pass_id)
        else {
            return Err(ReconciliationPassOutcome::NotActive);
        };
        let current_config_epoch = s.volume_configuration_epochs.get(&id).copied().unwrap_or(0);
        if s.store.is_open()
            && self.counters.lifecycle_epoch.load(Ordering::Acquire) == lifecycle_epoch
            && pass.config_epoch == config_epoch
            && current_config_epoch == config_epoch
            && !pass.incomplete
        {
            return Ok(());
        }
        s.reconciliation_seen.remove(&id);
        record_metadata_only_update(&self.counters);
        Err(ReconciliationPassOutcome::Incomplete)
    }

    fn finish_reconciliation_pass_inner(
        &self,
        id: VolumeRowId,
        expected_pass_id: Option<u64>,
    ) -> ReconciliationPassOutcome {
        let mut diag = ReconciliationDiagnostics::default();
        let record_lock_hold = |d: &mut ReconciliationDiagnostics, held_start: Instant| {
            let ms = held_start.elapsed().as_secs_f64() * 1000.0;
            d.total_lock_hold_ms += ms;
            if ms > d.max_lock_hold_ms {
                d.max_lock_hold_ms = ms;
            }
            d.lock_acquisitions += 1;
        };

        let record_lock_wait = |d: &mut ReconciliationDiagnostics, wait_start: Instant| {
            let ms = wait_start.elapsed().as_secs_f64() * 1000.0;
            d.total_lock_wait_ms += ms;
            d.max_lock_wait_ms = d.max_lock_wait_ms.max(ms);
        };

        // --- Phase 0: Validate & freeze discovery seen-set under brief lock ---
        // Declared first: failed passes leave the map under the lock, but this reference keeps their
        // scratch files alive until the lock is released.
        let mut evidence: Option<Arc<ReconciliationEvidence>> = None;
        let (pass_id, config_epoch, start_lifecycle_epoch, spill_dir) = {
            let mut s = self.lock_state_for_write();
            evidence.clone_from(
                &s.reconciliation_seen
                    .get(&id)
                    .map(|pass| Arc::clone(&pass.evidence)),
            );
            let lock_t0 = Instant::now();
            if !s.store.is_open() {
                s.reconciliation_seen.remove(&id);
                record_lock_hold(&mut diag, lock_t0);
                return ReconciliationPassOutcome::Incomplete;
            }
            let Some(pass) = s.reconciliation_seen.get(&id) else {
                record_lock_hold(&mut diag, lock_t0);
                return ReconciliationPassOutcome::NotActive;
            };
            if let Some(expected) = expected_pass_id
                && pass.pass_id != expected
            {
                record_lock_hold(&mut diag, lock_t0);
                return ReconciliationPassOutcome::NotActive;
            }
            if pass.sweeping {
                record_lock_hold(&mut diag, lock_t0);
                return ReconciliationPassOutcome::NotActive;
            }
            let current_config_epoch = s.volume_configuration_epochs.get(&id).copied().unwrap_or(0);
            if pass.config_epoch != current_config_epoch || pass.incomplete {
                s.reconciliation_seen.remove(&id);
                record_metadata_only_update(&self.counters);
                record_lock_hold(&mut diag, lock_t0);
                s.last_reconciliation_diagnostics.insert(id, diag);
                return ReconciliationPassOutcome::Incomplete;
            }
            let pass_id = pass.pass_id;
            let config_epoch = pass.config_epoch;
            let start_lifecycle_epoch = self.counters.lifecycle_epoch.load(Ordering::Acquire);
            let spill_dir = resolve_reconciliation_spill_dir(s.store.database_path_utf8());
            let pass_mut = s.reconciliation_seen.get_mut(&id).expect("checked above");
            pass_mut.sweeping = true;
            record_lock_hold(&mut diag, lock_t0);
            (pass_id, config_epoch, start_lifecycle_epoch, spill_dir)
        };

        // No removal may start until every batch admitted before the freeze has been recorded.
        let wait_t0 = Instant::now();
        let seen_set = evidence.as_ref().and_then(|e| e.finish());
        diag.evidence_wait_ms = wait_t0.elapsed().as_secs_f64() * 1000.0;
        let Some(seen_set) = seen_set else {
            let mut s = self.lock_state_for_write();
            let lock_t0 = Instant::now();
            if s.reconciliation_seen
                .get(&id)
                .is_some_and(|p| p.pass_id == pass_id)
            {
                s.reconciliation_seen.remove(&id);
            }
            record_metadata_only_update(&self.counters);
            record_lock_hold(&mut diag, lock_t0);
            s.last_reconciliation_diagnostics.insert(id, diag);
            return ReconciliationPassOutcome::Incomplete;
        };

        // Sort resident run / open spill merge readers OUTSIDE `self.lock_state_for_write()`.
        let Ok(mut seen_cursor) = seen_set.into_sorted_cursor() else {
            let mut s = self.lock_state_for_write();
            let lock_t0 = Instant::now();
            if s.reconciliation_seen
                .get(&id)
                .is_some_and(|p| p.pass_id == pass_id)
            {
                s.reconciliation_seen.remove(&id);
            }
            record_metadata_only_update(&self.counters);
            record_lock_hold(&mut diag, lock_t0);
            s.last_reconciliation_diagnostics.insert(id, diag);
            return ReconciliationPassOutcome::EnumerationFailed;
        };
        let seen_metrics = seen_cursor.metrics();
        diag.seen_total_inserted = seen_metrics.total_inserted;
        diag.seen_peak_resident_entries = seen_metrics.peak_resident_entries;
        diag.seen_peak_resident_bytes = seen_metrics.peak_resident_bytes;
        diag.seen_spill_count = seen_metrics.spill_count;
        diag.seen_compaction_count = seen_metrics.compaction_count;
        diag.seen_peak_spill_bytes = seen_metrics.peak_spill_bytes;
        diag.seen_written_bytes = seen_metrics.written_bytes;
        diag.seen_merge_read_bytes = seen_metrics.merge_read_bytes;
        diag.seen_peak_open_readers = seen_metrics.peak_open_readers;

        // --- Phase A: Bounded keyset-paginated enumeration (complete BEFORE any deletion) ---
        let mut removal_spill =
            ReconciliationRemovalSpill::new(spill_dir, K_RECONCILIATION_REMOVAL_CHUNK_ROWS);
        let mut page_ids: Vec<FileId> = Vec::with_capacity(K_RECONCILIATION_ENUM_PAGE_ROWS);
        let mut page_seen: Vec<bool> = Vec::with_capacity(K_RECONCILIATION_ENUM_PAGE_ROWS);
        let mut page_removals: Vec<FileId> = Vec::new();
        let mut rule_scratch: Vec<u16> = Vec::with_capacity(256);
        let mut cursor_after: Option<FileId> = None;
        let mut page_index = 0usize;

        loop {
            page_removals.clear();
            // Step 1: read one page of indexed IDs under the lock.
            let has_more = {
                let wait_t0 = Instant::now();
                let mut s = self.lock_state_for_write();
                record_lock_wait(&mut diag, wait_t0);
                let lock_t0 = Instant::now();
                let res = self
                    .check_sweep_locked(&mut s, id, pass_id, config_epoch, start_lifecycle_epoch)
                    .and_then(|()| {
                        let injected = s.volume_write_fault_injector.as_ref().is_some_and(|f| {
                            f(VolumeWriteFaultBoundary::ReconciliationEnumIds, id)
                                || f(
                                    VolumeWriteFaultBoundary::ReconciliationEnumPage { page_index },
                                    id,
                                )
                        });
                        let (has_more, enum_ok) = if injected {
                            (false, false)
                        } else {
                            s.store.list_entry_ids_page_into(
                                id,
                                cursor_after,
                                K_RECONCILIATION_ENUM_PAGE_ROWS,
                                &mut page_ids,
                            )
                        };
                        if enum_ok {
                            Ok(has_more)
                        } else {
                            s.reconciliation_seen.remove(&id);
                            record_metadata_only_update(&self.counters);
                            Err(ReconciliationPassOutcome::EnumerationFailed)
                        }
                    });
                record_lock_hold(&mut diag, lock_t0);
                match res {
                    Ok(has_more) => has_more,
                    Err(outcome) => {
                        s.last_reconciliation_diagnostics.insert(id, diag);
                        return outcome;
                    }
                }
            };
            diag.enum_pages += 1;
            if page_ids.len() > diag.enum_peak_page_ids {
                diag.enum_peak_page_ids = page_ids.len();
                diag.enum_peak_page_bytes = page_ids.len().saturating_mul(K_ENTRY_KEY_BYTES);
            }
            cursor_after = page_ids.last().copied();

            // Step 2: match the page against the seen evidence, which may read scratch files, without
            // the lock.
            page_seen.clear();
            let mut evidence_readable = true;
            for &existing_id in &page_ids {
                match seen_cursor.contains_ordered(existing_id) {
                    Ok(seen) => page_seen.push(seen),
                    Err(_) => {
                        evidence_readable = false;
                        break;
                    }
                }
            }

            // Step 3: apply rules and changes made since the freeze. An ID written after step 1 is in
            // `concurrent_seen`, which is also checked again right before each removal.
            {
                let wait_t0 = Instant::now();
                let mut s = self.lock_state_for_write();
                record_lock_wait(&mut diag, wait_t0);
                let lock_t0 = Instant::now();
                let mut res = self.check_sweep_locked(
                    &mut s,
                    id,
                    pass_id,
                    config_epoch,
                    start_lifecycle_epoch,
                );
                if res.is_ok() && !evidence_readable {
                    s.reconciliation_seen.remove(&id);
                    record_metadata_only_update(&self.counters);
                    res = Err(ReconciliationPassOutcome::EnumerationFailed);
                }
                if let Err(outcome) = res {
                    record_lock_hold(&mut diag, lock_t0);
                    s.last_reconciliation_diagnostics.insert(id, diag);
                    return outcome;
                }
                let PipelineState {
                    ref projection,
                    ref reconciliation_seen,
                    ref mut compiled_volume_rules,
                    ..
                } = *s;
                let pass_ref = reconciliation_seen.get(&id).expect("checked above");
                let mut compiled_opt = compiled_volume_rules.get_mut(&id);
                for (&existing_id, &seen_in_discovery) in page_ids.iter().zip(&page_seen) {
                    let seen_concurrently = pass_ref.concurrent_seen.contains(&existing_id);
                    if !seen_in_discovery && seen_concurrently {
                        diag.concurrent_mutations_fenced += 1;
                    }
                    let not_seen = !seen_in_discovery && !seen_concurrently;
                    let excluded = compiled_opt.as_deref_mut().is_some_and(|compiled| {
                        !compiled.is_entry_included(projection, id, existing_id, &mut rule_scratch)
                    });
                    if not_seen || excluded {
                        page_removals.push(existing_id);
                    }
                }
                record_lock_hold(&mut diag, lock_t0);
            }

            // Stage removals into bounded queue (spilling to disk if needed) OUTSIDE lock.
            for &rm_id in &page_removals {
                if removal_spill.push(rm_id).is_err() {
                    let mut s = self.lock_state_for_write();
                    let lock_t0 = Instant::now();
                    if s.reconciliation_seen
                        .get(&id)
                        .is_some_and(|p| p.pass_id == pass_id)
                    {
                        s.reconciliation_seen.remove(&id);
                    }
                    record_metadata_only_update(&self.counters);
                    record_lock_hold(&mut diag, lock_t0);
                    s.last_reconciliation_diagnostics.insert(id, diag);
                    return ReconciliationPassOutcome::EnumerationFailed;
                }
            }

            if !has_more {
                break;
            }
            page_index += 1;
            thread::yield_now();
        }

        // Release discovery seen-set memory and unlink its spill file before starting removals.
        drop(seen_cursor);
        page_ids.clear();
        page_ids.shrink_to_fit();
        page_removals.clear();
        page_removals.shrink_to_fit();

        diag.removal_staged_total = removal_spill.total_staged();
        diag.removal_peak_resident_ids = removal_spill.peak_resident_ids();
        diag.removal_peak_resident_bytes = removal_spill.peak_resident_bytes();
        diag.removal_peak_spill_bytes = removal_spill.peak_spill_bytes();

        // Fast path: unchanged volume (0 removals staged).
        if removal_spill.is_empty() {
            let mut s = self.lock_state_for_write();
            let lock_t0 = Instant::now();
            let outcome = if !s.store.is_open()
                || self.counters.lifecycle_epoch.load(Ordering::Acquire) != start_lifecycle_epoch
            {
                if s.reconciliation_seen
                    .get(&id)
                    .is_some_and(|p| p.pass_id == pass_id)
                {
                    s.reconciliation_seen.remove(&id);
                }
                ReconciliationPassOutcome::Incomplete
            } else if let Some(pass) = s.reconciliation_seen.get(&id) {
                let current_config_epoch =
                    s.volume_configuration_epochs.get(&id).copied().unwrap_or(0);
                if pass.pass_id != pass_id {
                    ReconciliationPassOutcome::NotActive
                } else if pass.config_epoch != current_config_epoch || pass.incomplete {
                    s.reconciliation_seen.remove(&id);
                    record_metadata_only_update(&self.counters);
                    ReconciliationPassOutcome::Incomplete
                } else {
                    s.reconciliation_seen.remove(&id);
                    record_metadata_only_update(&self.counters);
                    ReconciliationPassOutcome::Completed
                }
            } else {
                ReconciliationPassOutcome::NotActive
            };
            record_lock_hold(&mut diag, lock_t0);
            s.last_reconciliation_diagnostics.insert(id, diag);
            return outcome;
        }

        // --- Phase B: Bounded, fenced chunked removal with per-chunk visibility ---
        if removal_spill.finish_staging().is_err() {
            let mut s = self.lock_state_for_write();
            let lock_t0 = Instant::now();
            if s.reconciliation_seen
                .get(&id)
                .is_some_and(|p| p.pass_id == pass_id)
            {
                s.reconciliation_seen.remove(&id);
            }
            record_metadata_only_update(&self.counters);
            record_lock_hold(&mut diag, lock_t0);
            s.last_reconciliation_diagnostics.insert(id, diag);
            return ReconciliationPassOutcome::RemovalFailed {
                committed_removals: 0,
            };
        }

        let mut chunk_ids: Vec<FileId> = Vec::with_capacity(
            removal_spill
                .total_staged()
                .min(K_RECONCILIATION_REMOVAL_CHUNK_ROWS),
        );
        let mut chunk_changes: Vec<EntryChange> = Vec::with_capacity(chunk_ids.capacity());
        let mut chunk_index = 0usize;
        let mut committed_removals = 0usize;

        loop {
            match removal_spill.next_chunk(&mut chunk_ids, K_RECONCILIATION_REMOVAL_CHUNK_ROWS) {
                Ok(true) => {}
                Ok(false) => break,
                Err(_) => {
                    let mut s = self.lock_state_for_write();
                    let lock_t0 = Instant::now();
                    if s.reconciliation_seen
                        .get(&id)
                        .is_some_and(|p| p.pass_id == pass_id)
                    {
                        s.reconciliation_seen.remove(&id);
                    }
                    record_lock_hold(&mut diag, lock_t0);
                    s.last_reconciliation_diagnostics.insert(id, diag);
                    return ReconciliationPassOutcome::RemovalFailed { committed_removals };
                }
            }

            let committed_hook = {
                let wait_t0 = Instant::now();
                let mut s = self.lock_state_for_write();
                record_lock_wait(&mut diag, wait_t0);
                let lock_t0 = Instant::now();

                if !s.store.is_open()
                    || self.counters.lifecycle_epoch.load(Ordering::Acquire)
                        != start_lifecycle_epoch
                {
                    if s.reconciliation_seen
                        .get(&id)
                        .is_some_and(|p| p.pass_id == pass_id)
                    {
                        s.reconciliation_seen.remove(&id);
                    }
                    record_lock_hold(&mut diag, lock_t0);
                    s.last_reconciliation_diagnostics.insert(id, diag);
                    return ReconciliationPassOutcome::Incomplete;
                }
                let Some(pass) = s.reconciliation_seen.get(&id) else {
                    record_lock_hold(&mut diag, lock_t0);
                    s.last_reconciliation_diagnostics.insert(id, diag);
                    return ReconciliationPassOutcome::NotActive;
                };
                if pass.pass_id != pass_id {
                    record_lock_hold(&mut diag, lock_t0);
                    s.last_reconciliation_diagnostics.insert(id, diag);
                    return ReconciliationPassOutcome::NotActive;
                }
                let current_config_epoch =
                    s.volume_configuration_epochs.get(&id).copied().unwrap_or(0);
                if pass.config_epoch != current_config_epoch || pass.incomplete {
                    s.reconciliation_seen.remove(&id);
                    record_lock_hold(&mut diag, lock_t0);
                    s.last_reconciliation_diagnostics.insert(id, diag);
                    return ReconciliationPassOutcome::Incomplete;
                }

                // Fence newer concurrent mutations: never delete any entry inserted/updated
                // after discovery froze.
                let before_filter = chunk_ids.len();
                chunk_ids.retain(|fid| !pass.concurrent_seen.contains(fid));
                diag.concurrent_mutations_fenced += before_filter.saturating_sub(chunk_ids.len());

                if chunk_ids.is_empty() {
                    record_lock_hold(&mut diag, lock_t0);
                    None
                } else {
                    chunk_changes.clear();
                    for &fid in &chunk_ids {
                        chunk_changes.push(EntryChange::remove(fid));
                    }

                    let secondary_fault =
                        s.secondary_pruning_fault_injector
                            .as_ref()
                            .is_some_and(|f| {
                                f(
                                    SecondaryPruningBoundary::ReconciliationRemoval,
                                    id,
                                    &chunk_changes,
                                )
                            });
                    let chunk_fault = s.volume_write_fault_injector.as_ref().is_some_and(|f| {
                        f(
                            VolumeWriteFaultBoundary::ReconciliationRemoveChunk { chunk_index },
                            id,
                        )
                    });
                    if secondary_fault || chunk_fault {
                        s.reconciliation_seen.remove(&id);
                        record_lock_hold(&mut diag, lock_t0);
                        s.last_reconciliation_diagnostics.insert(id, diag);
                        return ReconciliationPassOutcome::RemovalFailed { committed_removals };
                    }

                    // Invalidate compact eligibility NO LATER THAN the first visible commit so
                    // no concurrent compact query can observe stale rows after SQLite COMMIT.
                    self.note_compact_entry_changes_locked(&mut s, id, 1, &chunk_changes);

                    let Some(chunk_stats) = s.store.apply_batch_detailed(id, &chunk_changes) else {
                        s.reconciliation_seen.remove(&id);
                        record_lock_hold(&mut diag, lock_t0);
                        s.last_reconciliation_diagnostics.insert(id, diag);
                        return ReconciliationPassOutcome::RemovalFailed { committed_removals };
                    };

                    let effective = chunk_stats.effective_changes();
                    if effective > 1 {
                        self.note_compact_entry_changes_locked(
                            &mut s,
                            id,
                            (effective - 1) as u64,
                            &[],
                        );
                    }
                    let chunk_committed = chunk_stats.removed;
                    committed_removals += chunk_committed;
                    diag.removal_chunks_committed += 1;
                    diag.committed_total_ids = committed_removals;
                    if chunk_ids.len() > diag.committed_peak_chunk_ids {
                        diag.committed_peak_chunk_ids = chunk_ids.len();
                    }

                    // Synchronize projection and query-visible epoch for THIS committed chunk
                    // before releasing the pipeline lock.
                    s.projection.remove_batch(id, &chunk_ids, true);
                    if effective > 0 {
                        advance_query_visible_epoch_locked(
                            &mut s,
                            &self.counters,
                            id,
                            QueryMutationReason::EntryMutation,
                            false,
                        );
                    }
                    s.store
                        .checkpoint_if_wal_exceeds(K_WAL_FORCE_CHECKPOINT_THRESHOLD_BYTES);

                    let hook = s.reconciliation_chunk_committed_hook.clone();
                    record_lock_hold(&mut diag, lock_t0);
                    Some((hook, chunk_index, committed_removals))
                }
            };

            if let Some((hook_opt, committed_idx, total_committed)) = committed_hook {
                if let Some(hook) = hook_opt {
                    hook(id, committed_idx, total_committed);
                }
                chunk_index += 1;
            }
            thread::yield_now();
        }

        // Finalize pass cleanly under brief lock.
        let mut s = self.lock_state_for_write();
        let lock_t0 = Instant::now();
        let outcome = if !s.store.is_open()
            || self.counters.lifecycle_epoch.load(Ordering::Acquire) != start_lifecycle_epoch
        {
            if s.reconciliation_seen
                .get(&id)
                .is_some_and(|p| p.pass_id == pass_id)
            {
                s.reconciliation_seen.remove(&id);
            }
            ReconciliationPassOutcome::Incomplete
        } else if let Some(pass) = s.reconciliation_seen.get(&id) {
            let current_config_epoch = s.volume_configuration_epochs.get(&id).copied().unwrap_or(0);
            if pass.pass_id != pass_id {
                ReconciliationPassOutcome::NotActive
            } else if pass.config_epoch != current_config_epoch || pass.incomplete {
                s.reconciliation_seen.remove(&id);
                ReconciliationPassOutcome::Incomplete
            } else {
                s.reconciliation_seen.remove(&id);
                ReconciliationPassOutcome::Completed
            }
        } else {
            ReconciliationPassOutcome::NotActive
        };
        record_lock_hold(&mut diag, lock_t0);
        s.last_reconciliation_diagnostics.insert(id, diag);
        outcome
    }

    #[must_use]
    pub fn export_directory_snapshot(
        &self,
        id: VolumeRowId,
        root_path_prefix: &[u16],
    ) -> BTreeMap<Vec<u16>, SnapshotDirectory> {
        to_owning_snapshot_map(&self.export_directory_snapshot_bounded_pooled(
            id,
            root_path_prefix,
            usize::MAX,
        ))
    }

    #[must_use]
    pub fn export_directory_snapshot_bounded(
        &self,
        id: VolumeRowId,
        root_path_prefix: &[u16],
        max_directories: usize,
    ) -> BTreeMap<Vec<u16>, SnapshotDirectory> {
        to_owning_snapshot_map(&self.export_directory_snapshot_bounded_pooled(
            id,
            root_path_prefix,
            max_directories,
        ))
    }

    #[must_use]
    pub fn export_directory_snapshot_bounded_pooled(
        &self,
        id: VolumeRowId,
        root_path_prefix: &[u16],
        max_directories: usize,
    ) -> BTreeMap<Vec<u16>, PooledSnapshotDirectory> {
        if max_directories == 0 {
            return BTreeMap::new();
        }

        #[derive(Clone, PartialEq, Eq)]
        struct DepthPathKey {
            depth: usize,
            path: Vec<u16>,
        }
        impl Ord for DepthPathKey {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                self.depth
                    .cmp(&other.depth)
                    .then_with(|| self.path.cmp(&other.path))
            }
        }
        impl PartialOrd for DepthPathKey {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        let has_compact_index = self.compact_index.read().is_some();
        let mut s = self.state.lock();
        if s.projection.needs_reload(id) {
            let low_watermark = s.projection.low_watermark_bytes();
            let current_bytes = s.projection.estimated_memory_bytes();
            const K_MIN_BYTES_PER_ENTRY: usize = size_of::<ProjectionEntry>()
                + size_of::<u64>()
                + size_of::<EntryKey>()
                + size_of::<u32>()
                + 16;
            // Loading a volume holds `state` until every row is in memory, which takes seconds for
            // a whole drive. That is only worth it when it is not much more than what is exported.
            const K_MAX_ROWS_LOADED_PER_DIRECTORY: u64 = 64;
            let max_extra_rows = if current_bytes < low_watermark {
                ((low_watermark - current_bytes) / K_MIN_BYTES_PER_ENTRY) as u64
            } else {
                0
            }
            .min((max_directories as u64).saturating_mul(K_MAX_ROWS_LOADED_PER_DIRECTORY));

            let mut reloaded = false;
            // When `CompactSearchIndex` is already the active hot search structure in RAM,
            // serve bounded directory snapshots from the cold WAL `StoreReadSession` without
            // re-materializing a duplicate ~170 MiB `Projection` into RAM.
            if !has_compact_index && max_extra_rows > 0 {
                let entry_count = s.store.count_entries_up_to(id, max_extra_rows + 1);
                if entry_count <= max_extra_rows
                    && s.projection.can_reload_volume_within_budget(entry_count)
                {
                    let PipelineState {
                        ref store,
                        ref mut projection,
                        ..
                    } = *s;
                    reloaded = projection.reload_evicted_volume(store, id);
                    advance_residency_epochs_for_structural_change_locked(&mut s, &self.counters);
                }
            }

            if !reloaded {
                let opts = make_read_session_options(&s, None);
                let Some(mut reader) = s.store.open_read_session_with_options(opts) else {
                    return BTreeMap::new();
                };
                let snap_epoch = self.counters.lifecycle_epoch.load(Ordering::Acquire);
                let _lease = CounterLease::new(
                    &self.counters.active_durable_readers,
                    &self.counters.peak_durable_readers,
                );
                drop(s);

                if self.counters.lifecycle_epoch.load(Ordering::Acquire) != snap_epoch {
                    return BTreeMap::new();
                }

                let mut frontier: BTreeMap<DepthPathKey, (FileId, FileId)> = BTreeMap::new();
                let mut visited_dirs: HashSet<FileId> = HashSet::new();
                if !reader.for_each_root_directory(id, |root| {
                    let key = DepthPathKey {
                        depth: 0,
                        path: root_path_prefix.to_vec(),
                    };
                    let insert = frontier.len() < max_directories
                        || frontier
                            .last_key_value()
                            .is_some_and(|(last_k, _)| key < *last_k);
                    if insert {
                        frontier.insert(key, (root.id, root.parent_id));
                        if frontier.len() > max_directories {
                            let _ = frontier.pop_last();
                        }
                    }
                    true
                }) {
                    return BTreeMap::new();
                }

                let mut cold_result: BTreeMap<Vec<u16>, PooledSnapshotDirectory> = BTreeMap::new();
                while let Some((first_key, (dir_frn, dir_parent_frn))) = frontier.pop_first() {
                    if self.counters.lifecycle_epoch.load(Ordering::Acquire) != snap_epoch {
                        return BTreeMap::new();
                    }
                    if cold_result.len() >= max_directories {
                        break;
                    }
                    if !visited_dirs.insert(dir_frn) {
                        continue;
                    }

                    let mut builder = PooledSnapshotDirectoryBuilder::new();
                    builder.set_status(DirectoryEnumerationStatus::Success);
                    builder.set_identity(
                        id.0,
                        dir_frn.low,
                        dir_frn.high,
                        dir_parent_frn.low,
                        dir_parent_frn.high,
                    );
                    let remaining_budget = max_directories - cold_result.len();
                    let frontier_cap = remaining_budget.saturating_sub(1);

                    if !reader.for_each_direct_child_until(id, dir_frn, |child| {
                        if child.id == dir_frn {
                            return true;
                        }
                        let is_dir = (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;
                        let _ = builder.add_entry(
                            &child.name,
                            is_dir,
                            child.size_bytes,
                            child.allocated_size_bytes,
                            child.allocated_size_known,
                            child.attributes,
                            child.creation_time,
                            child.last_modified_time,
                            id.0,
                            child.id.low,
                            child.id.high,
                            child.parent_id.low,
                            child.parent_id.high,
                        );
                        if is_dir
                            && frontier_cap > 0
                            && child.id != dir_frn
                            && !visited_dirs.contains(&child.id)
                            && !child.name.is_empty()
                        {
                            let mut child_path =
                                Vec::with_capacity(first_key.path.len() + 1 + child.name.len());
                            child_path.extend_from_slice(&first_key.path);
                            child_path.push(b'\\' as u16);
                            child_path.extend_from_slice(&child.name);
                            let child_key = DepthPathKey {
                                depth: first_key.depth + 1,
                                path: child_path,
                            };
                            let should_add = frontier.len() < frontier_cap
                                || frontier
                                    .last_key_value()
                                    .is_some_and(|(last_k, _)| child_key < *last_k);
                            if should_add {
                                frontier.insert(child_key, (child.id, child.parent_id));
                                if frontier.len() > frontier_cap {
                                    let _ = frontier.pop_last();
                                }
                            }
                        }
                        true
                    }) {
                        return BTreeMap::new();
                    }

                    cold_result.insert(first_key.path, builder.build());
                }
                return cold_result;
            }
        }

        let Some(root_frn) = find_volume_root_frn_locked(&mut s, id) else {
            return BTreeMap::new();
        };
        let Some(root_entry) = s.projection.find(id, root_frn) else {
            return BTreeMap::new();
        };
        let root_parent_frn = root_entry.parent_frn;

        let mut frontier: BTreeMap<DepthPathKey, (FileId, FileId)> = BTreeMap::new();
        frontier.insert(
            DepthPathKey {
                depth: 0,
                path: root_path_prefix.to_vec(),
            },
            (root_frn, root_parent_frn),
        );
        let mut visited_dirs: HashSet<FileId> = HashSet::with_capacity(max_directories.min(4096));
        let mut result: BTreeMap<Vec<u16>, PooledSnapshotDirectory> = BTreeMap::new();

        while let Some((first_key, (dir_frn, dir_parent_frn))) = frontier.pop_first() {
            if result.len() >= max_directories {
                break;
            }
            if !visited_dirs.insert(dir_frn) {
                continue;
            }

            let children = s.projection.child_indices(id, dir_frn);
            let mut builder = PooledSnapshotDirectoryBuilder::with_capacity(
                children.len(),
                children.len().saturating_mul(18),
            );
            builder.set_status(DirectoryEnumerationStatus::Success);
            builder.set_identity(
                id.0,
                dir_frn.low,
                dir_frn.high,
                dir_parent_frn.low,
                dir_parent_frn.high,
            );
            let remaining_budget = max_directories - result.len();
            let frontier_cap = remaining_budget.saturating_sub(1);

            for &child_index in children {
                let child = s.projection.entry_at(child_index);
                if child.frn == dir_frn {
                    continue;
                }
                let child_name = s.projection.names().get(child.name_id);
                let is_dir = (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;
                let _ = builder.add_entry(
                    child_name,
                    is_dir,
                    child.size_bytes,
                    child.allocated_size_bytes,
                    child.allocated_size_known,
                    child.attributes,
                    child.creation_time,
                    child.last_modified_time,
                    child.volume_row_id.0,
                    child.frn.low,
                    child.frn.high,
                    child.parent_frn.low,
                    child.parent_frn.high,
                );
                if is_dir
                    && frontier_cap > 0
                    && !visited_dirs.contains(&child.frn)
                    && !child_name.is_empty()
                {
                    let mut child_path =
                        Vec::with_capacity(first_key.path.len() + 1 + child_name.len());
                    child_path.extend_from_slice(&first_key.path);
                    child_path.push(b'\\' as u16);
                    child_path.extend_from_slice(child_name);
                    let child_key = DepthPathKey {
                        depth: first_key.depth + 1,
                        path: child_path,
                    };
                    let should_add = frontier.len() < frontier_cap
                        || frontier
                            .last_key_value()
                            .is_some_and(|(last_k, _)| child_key < *last_k);
                    if should_add {
                        frontier.insert(child_key, (child.frn, child.parent_frn));
                        if frontier.len() > frontier_cap {
                            let _ = frontier.pop_last();
                        }
                    }
                }
            }
            result.insert(first_key.path, builder.build());
        }
        result
    }

    #[must_use]
    pub fn export_single_directory_snapshot(
        &self,
        id: VolumeRowId,
        root_path_prefix: &[u16],
        scope_path: &[u16],
    ) -> Option<SnapshotDirectory> {
        let mut s = self.state.lock();
        if !s.store.is_open() || s.volume_rules.get(&id).is_some_and(|r| !r.enabled) {
            return None;
        }
        if !s.projection.needs_reload(id) {
            let root_match = find_subtree_root_locked(&mut s, id, root_path_prefix, scope_path)?;
            let dir_entry = s.projection.find(id, root_match.frn)?.clone();
            if (dir_entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) == 0 {
                return None;
            }
            let mut entries = Vec::new();
            for &child_index in s.projection.child_indices(id, dir_entry.frn) {
                let child = s.projection.entry_at(child_index);
                entries.push(SnapshotDirectoryEntry {
                    name: s.projection.names().get(child.name_id).to_vec(),
                    is_directory: (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0,
                    size_bytes: child.size_bytes,
                    allocated_size_bytes: child.allocated_size_bytes,
                    allocated_size_known: child.allocated_size_known,
                    attributes: child.attributes,
                    creation_time: child.creation_time,
                    last_modified_time: child.last_modified_time,
                    volume_row_id: child.volume_row_id.0,
                    file_id_low: child.frn.low,
                    file_id_high: child.frn.high,
                    parent_id_low: child.parent_frn.low,
                    parent_id_high: child.parent_frn.high,
                });
            }
            return Some(SnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                entries,
                volume_row_id: dir_entry.volume_row_id.0,
                directory_id_low: dir_entry.frn.low,
                directory_id_high: dir_entry.frn.high,
                parent_id_low: dir_entry.parent_frn.low,
                parent_id_high: dir_entry.parent_frn.high,
            });
        }

        // Cold volume fallback: walk scope_path segments via independent WAL StoreReadSession.
        let snap_epoch = self.counters.lifecycle_epoch.load(Ordering::Acquire);
        let opts = make_read_session_options(&s, None);
        let mut reader = s.store.open_read_session_with_options(opts)?;
        let _lease = CounterLease::new(
            &self.counters.active_durable_readers,
            &self.counters.peak_durable_readers,
        );
        drop(s);

        if self.counters.lifecycle_epoch.load(Ordering::Acquire) != snap_epoch {
            return None;
        }
        let mut normalized: Vec<u16> = scope_path
            .iter()
            .map(|&ch| if ch == b'/' as u16 { b'\\' as u16 } else { ch })
            .collect();
        if normalized.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]) {
            normalized.drain(0..4);
        }
        while normalized.len() > 2 && normalized.last() == Some(&(b'\\' as u16)) {
            normalized.pop();
        }
        if normalized.len() < 2
            || normalized[1] != b':' as u16
            || root_path_prefix.len() < 2
            || crate::win32_util::uppercase_ascii_u16(normalized[0])
                != crate::win32_util::uppercase_ascii_u16(root_path_prefix[0])
        {
            return None;
        }

        let mut current_dir: Option<(FileId, FileId)> = None;
        let _ = reader.for_each_root_directory(id, |root| {
            current_dir = Some((root.id, root.parent_id));
            false
        });
        let (mut cur_frn, mut cur_parent_frn) = current_dir?;

        let tail = if normalized.len() > 2 {
            let mut slice = &normalized[2..];
            while slice.first() == Some(&(b'\\' as u16)) {
                slice = &slice[1..];
            }
            slice
        } else {
            &[]
        };

        for seg in tail.split(|&ch| ch == b'\\' as u16) {
            if seg.is_empty() {
                continue;
            }
            let mut next_match: Option<(FileId, FileId)> = None;
            let _ = reader.for_each_direct_child_until(id, cur_frn, |child| {
                if child.id != cur_frn
                    && (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0
                    && compare_ordinal_u16(&child.name, seg) == std::cmp::Ordering::Equal
                {
                    next_match = Some((child.id, child.parent_id));
                    return false;
                }
                true
            });
            let (nf, np) = next_match?;
            cur_frn = nf;
            cur_parent_frn = np;
        }

        let mut entries = Vec::new();
        if !reader.for_each_direct_child_until(id, cur_frn, |child| {
            if child.id != cur_frn {
                entries.push(SnapshotDirectoryEntry {
                    name: child.name.clone(),
                    is_directory: (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0,
                    size_bytes: child.size_bytes,
                    allocated_size_bytes: child.allocated_size_bytes,
                    allocated_size_known: child.allocated_size_known,
                    attributes: child.attributes,
                    creation_time: child.creation_time,
                    last_modified_time: child.last_modified_time,
                    volume_row_id: id.0,
                    file_id_low: child.id.low,
                    file_id_high: child.id.high,
                    parent_id_low: child.parent_id.low,
                    parent_id_high: child.parent_id.high,
                });
            }
            true
        }) {
            return None;
        }
        Some(SnapshotDirectory {
            status: DirectoryEnumerationStatus::Success,
            entries,
            volume_row_id: id.0,
            directory_id_low: cur_frn.low,
            directory_id_high: cur_frn.high,
            parent_id_low: cur_parent_frn.low,
            parent_id_high: cur_parent_frn.high,
        })
    }

    #[must_use]
    pub fn export_storage_snapshot(&self, scope_path: &[u16]) -> Option<StorageSnapshotPayload> {
        if scope_path.is_empty() {
            return None;
        }
        let mut normalized_scope = scope_path
            .iter()
            .map(|&ch| if ch == b'/' as u16 { b'\\' as u16 } else { ch })
            .collect::<Vec<u16>>();
        if normalized_scope.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]) {
            normalized_scope.drain(0..4);
        }
        if normalized_scope.len() < 2 || normalized_scope[1] != b':' as u16 {
            return None;
        }
        let first_ch = char::from_u32(u32::from(normalized_scope[0]))?;
        if !first_ch.is_ascii_alphabetic() {
            return None;
        }
        let target_prefix: Vec<u16> =
            vec![u16::from(first_ch.to_ascii_uppercase() as u8), b':' as u16];

        // Pre-pass outside lock for drive letter resolution.
        {
            let unresolved: Vec<(VolumeRowId, VolumeKey)> = {
                let s = self.state.lock();
                if !s.store.is_open() {
                    return None;
                }
                s.store
                    .get_all_volumes_without_entry_counts()
                    .into_iter()
                    .filter(|meta| {
                        if let Some(rule) = s.volume_rules.get(&meta.row_id) {
                            if !rule.enabled {
                                return false;
                            }
                            if !normalize_volume_prefix_u16(&rule.key).is_empty() {
                                return false;
                            }
                        }
                        !s.cached_volume_prefixes.contains_key(&meta.row_id)
                    })
                    .map(|m| (m.row_id, m.key))
                    .collect()
            };
            if !unresolved.is_empty() {
                let mut resolved = Vec::with_capacity(unresolved.len());
                for (row_id, key) in unresolved {
                    if let Some(letter) = resolve_drive_letter_for_volume_key(&key) {
                        resolved.push((row_id, vec![letter, b':' as u16]));
                    }
                }
                if !resolved.is_empty() {
                    let mut s = self.state.lock();
                    if s.store.is_open() {
                        for (row_id, prefix) in resolved {
                            s.cached_volume_prefixes.entry(row_id).or_insert(prefix);
                        }
                    }
                }
            }
        }

        let mut s = self.state.lock();
        if !s.store.is_open() {
            return None;
        }
        let all_vols = s.store.get_all_volumes_without_entry_counts();
        let mut target_volume_id = VolumeRowId(0);
        let mut compiled_rules_opt: Option<CompiledVolumeRules> = None;

        for meta in all_vols {
            // Another drive may have the letter of one that was unplugged.
            if !meta.available {
                continue;
            }
            let mut prefix = Vec::new();
            if let Some(rule) = s.volume_rules.get(&meta.row_id) {
                if !rule.enabled {
                    continue;
                }
                prefix = normalize_volume_prefix_u16(&rule.key);
            }
            if prefix.is_empty()
                && let Some(cached) = s.cached_volume_prefixes.get(&meta.row_id)
            {
                prefix = cached.clone();
            }
            if prefix == target_prefix {
                target_volume_id = meta.row_id;
                if let Some(rule) = s.volume_rules.get(&meta.row_id)
                    && !rule.rules.is_empty()
                {
                    compiled_rules_opt = Some(CompiledVolumeRules::from_setting(
                        &rule.without_system_folder_rules(),
                    ));
                }
                break;
            }
        }

        if target_volume_id == VolumeRowId(0) || s.projection.needs_reload(target_volume_id) {
            return None;
        }

        let root_match =
            find_subtree_root_locked(&mut s, target_volume_id, &target_prefix, scope_path)?;
        let root_entry = s.projection.find(target_volume_id, root_match.frn)?.clone();
        if (root_entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) == 0
            || s.projection
                .child_indices(target_volume_id, root_match.frn)
                .is_empty()
        {
            return None;
        }

        let root_display_name = if root_match.is_volume_root {
            root_match.canonical_path.clone()
        } else {
            s.projection.names().get(root_entry.name_id).to_vec()
        };
        if root_display_name.is_empty() || root_display_name.len() > usize::from(u16::MAX) {
            return None;
        }

        let mut current_bytes = compute_storage_snapshot_byte_size(
            root_match.canonical_path.len(),
            1,
            root_display_name.len(),
        )?;

        let mut payload = StorageSnapshotPayload {
            root_path: root_match.canonical_path.clone(),
            is_partial: false,
            nodes: Vec::with_capacity(4096),
            name_pool: Vec::with_capacity(65536),
        };

        let mut root_flags = StorageSnapshotNodeFlags::DIR.bits();
        if (root_entry.attributes & K_ATTR_CLOUD_MASK) != 0 {
            root_flags |= StorageSnapshotNodeFlags::CLOUD_PLACEHOLDER.bits();
        }
        if (root_entry.attributes & K_ATTR_SPARSE_OR_COMPRESSED_MASK) != 0 {
            root_flags |= StorageSnapshotNodeFlags::SPARSE_OR_COMPRESSED.bits();
        }

        payload.name_pool.extend_from_slice(&root_display_name);
        payload.nodes.push(StorageSnapshotNodeWire {
            parent_idx: u32::MAX,
            name_offset: 0,
            name_len: root_display_name.len() as u16,
            flags: root_flags,
            reserved: 0,
            logical_bytes: 0,
            allocated_bytes: 0,
            modified_time: root_entry.last_modified_time,
        });

        struct BfsDir {
            frn: FileId,
            node_idx: u32,
            dir_path: Vec<u16>,
            check_rules: bool,
            depth: usize,
        }
        let (root_included, root_has_desc) = compiled_rules_opt
            .as_ref()
            .map_or((true, false), |compiled| {
                compiled.eval_path(&root_match.canonical_path)
            });
        if !root_included && !root_has_desc {
            return None;
        }
        let root_check_rules = root_has_desc;
        let mut queue = VecDeque::new();
        queue.push_back(BfsDir {
            frn: root_match.frn,
            node_idx: 0,
            dir_path: if root_check_rules {
                root_match.canonical_path
            } else {
                Vec::new()
            },
            check_rules: root_check_rules,
            depth: 0,
        });
        let mut visited = HashSet::with_capacity(4096);
        visited.insert(root_match.frn);

        const K_MAX_EXPORT_DEPTH: usize = 4096;
        let mut cap_reached = false;
        let mut child_path_scratch = Vec::with_capacity(256);
        while let Some(current) = queue.pop_front() {
            if cap_reached {
                break;
            }
            for &child_slot in s.projection.child_indices(target_volume_id, current.frn) {
                let child = s.projection.entry_at(child_slot);
                if child.frn == current.frn || !visited.insert(child.frn) {
                    continue;
                }
                let raw_name = s.projection.names().get(child.name_id);
                if raw_name.is_empty() || raw_name.len() > usize::from(u16::MAX) {
                    continue;
                }

                let mut child_has_desc_rules = false;
                if current.check_rules
                    && let Some(ref compiled) = compiled_rules_opt
                {
                    child_path_scratch.clear();
                    child_path_scratch.extend_from_slice(&current.dir_path);
                    if !child_path_scratch.is_empty()
                        && child_path_scratch.last().copied() != Some(b'\\' as u16)
                    {
                        child_path_scratch.push(b'\\' as u16);
                    }
                    child_path_scratch.extend_from_slice(raw_name);
                    let (included, has_desc) = compiled.eval_path(&child_path_scratch);
                    if !included {
                        continue;
                    }
                    child_has_desc_rules = has_desc;
                }

                let add_bytes = (StorageSnapshotNodeWire::WIRE_SIZE as u64)
                    .saturating_add((raw_name.len() as u64) * 2);
                let next_pool_chars = (payload.name_pool.len() as u64) + (raw_name.len() as u64);
                if payload.nodes.len() >= K_STORAGE_SNAPSHOT_MAX_NODES as usize
                    || add_bytes > K_STORAGE_SNAPSHOT_MAX_BYTES - current_bytes
                    || next_pool_chars > u64::from(u32::MAX)
                {
                    payload.is_partial = true;
                    cap_reached = true;
                    break;
                }

                let is_dir = (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;
                let mut flags = 0u8;
                if is_dir {
                    flags |= StorageSnapshotNodeFlags::DIR.bits();
                }
                if (child.attributes & K_ATTR_CLOUD_MASK) != 0 {
                    flags |= StorageSnapshotNodeFlags::CLOUD_PLACEHOLDER.bits();
                }
                if child.allocated_size_known {
                    flags |= StorageSnapshotNodeFlags::ALLOCATED_KNOWN.bits();
                }
                if (child.attributes & K_ATTR_SPARSE_OR_COMPRESSED_MASK) != 0 {
                    flags |= StorageSnapshotNodeFlags::SPARSE_OR_COMPRESSED.bits();
                }

                let name_offset = payload.name_pool.len() as u32;
                payload.name_pool.extend_from_slice(raw_name);

                let child_node_idx = payload.nodes.len() as u32;
                payload.nodes.push(StorageSnapshotNodeWire {
                    parent_idx: current.node_idx,
                    name_offset,
                    name_len: raw_name.len() as u16,
                    flags,
                    reserved: 0,
                    logical_bytes: if is_dir { 0 } else { child.size_bytes },
                    allocated_bytes: if !is_dir && child.allocated_size_known {
                        child.allocated_size_bytes
                    } else {
                        0
                    },
                    modified_time: child.last_modified_time,
                });
                current_bytes += add_bytes;

                if is_dir {
                    if current.depth + 1 < K_MAX_EXPORT_DEPTH {
                        queue.push_back(BfsDir {
                            frn: child.frn,
                            node_idx: child_node_idx,
                            dir_path: if child_has_desc_rules {
                                child_path_scratch.clone()
                            } else {
                                Vec::new()
                            },
                            check_rules: child_has_desc_rules,
                            depth: current.depth + 1,
                        });
                    } else {
                        payload.is_partial = true;
                    }
                }
            }
        }

        if payload.nodes.len() <= 1 {
            return None;
        }
        Some(payload)
    }

    #[doc(hidden)]
    pub fn set_aggregate_batch_hook_for_testing(&self, hook: Option<AggregateTraversalBatchHook>) {
        self.state.lock().aggregate_batch_hook = hook;
    }

    #[must_use]
    pub fn get_folder_aggregate(
        &self,
        volume_id: VolumeRowId,
        parent_frn: FileId,
    ) -> Option<FolderAggregate> {
        self.get_folder_aggregate_until(volume_id, parent_frn, &|| false)
            .0
    }

    #[must_use]
    pub fn get_folder_aggregate_until(
        &self,
        volume_id: VolumeRowId,
        parent_frn: FileId,
        cancelled: &dyn Fn() -> bool,
    ) -> (
        Option<FolderAggregate>,
        ff_indexstore::entry_record::FolderAggregateTraversalStats,
    ) {
        let aggregate_lifecycle_epoch = self.counters.lifecycle_epoch.load(Ordering::Acquire);
        if cancelled() {
            return (
                None,
                ff_indexstore::entry_record::FolderAggregateTraversalStats {
                    cancelled: true,
                    ..Default::default()
                },
            );
        }

        // Open an independent low-memory WAL `StoreReadSession` under the state lock
        // and immediately release `self.state.lock()` so hot AND cold recursive walks
        // never block concurrent commits or unrelated readers.
        let (mut reader, batch_hook) = {
            let s = self.state.lock();
            if self.counters.lifecycle_epoch.load(Ordering::Acquire) != aggregate_lifecycle_epoch
                || !s.store.is_open()
            {
                return (None, Default::default());
            }
            let mut opts = make_read_session_options(&s, None);
            opts.low_memory_mode = true;
            let hook = s.aggregate_batch_hook.clone();
            match s.store.open_read_session_with_options(opts) {
                Some(r) => (r, hook),
                None => {
                    // `:memory:` test stores cannot open a second WAL connection; fall
                    // back to resident projection only when no fault injector caused it.
                    if s.read_session_fault_injector.is_none()
                        && !s.projection.needs_reload(volume_id)
                    {
                        return match s
                            .projection
                            .get_folder_aggregate_with_stats(volume_id, parent_frn)
                        {
                            Some((agg, stats)) => (Some(agg), stats),
                            None => (None, Default::default()),
                        };
                    }
                    self.counters
                        .reader_failures
                        .fetch_add(1, Ordering::Relaxed);
                    return (None, Default::default());
                }
            }
        };

        let _lease = CounterLease::new(
            &self.counters.active_durable_readers,
            &self.counters.peak_durable_readers,
        );
        if cancelled()
            || self.counters.lifecycle_epoch.load(Ordering::Acquire) != aggregate_lifecycle_epoch
        {
            return (
                None,
                ff_indexstore::entry_record::FolderAggregateTraversalStats {
                    cancelled: cancelled(),
                    ..Default::default()
                },
            );
        }
        if reader.find_entry(volume_id, parent_frn).is_none() {
            if reader.failed() {
                self.counters
                    .reader_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
            return (None, Default::default());
        }
        if cancelled()
            || self.counters.lifecycle_epoch.load(Ordering::Acquire) != aggregate_lifecycle_epoch
        {
            return (
                None,
                ff_indexstore::entry_record::FolderAggregateTraversalStats {
                    cancelled: cancelled(),
                    ..Default::default()
                },
            );
        }

        let mut cancel_check = || {
            cancelled()
                || self.counters.lifecycle_epoch.load(Ordering::Acquire)
                    != aggregate_lifecycle_epoch
        };
        let mut hook_adapter = |batch_idx: usize| {
            if let Some(ref h) = batch_hook {
                h(volume_id, parent_frn, batch_idx);
            }
        };
        let (durable, stats) = reader.get_folder_aggregate_until(
            volume_id,
            parent_frn,
            &mut cancel_check,
            batch_hook
                .as_ref()
                .map(|_| &mut hook_adapter as &mut dyn FnMut(usize)),
        );
        if stats.cancelled
            || reader.failed()
            || self.counters.lifecycle_epoch.load(Ordering::Acquire) != aggregate_lifecycle_epoch
        {
            if reader.failed() {
                self.counters
                    .reader_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
            return (None, stats);
        }
        let folder = reader.reconstruct_path(volume_id, parent_frn);
        let omits_entries =
            folder.reached_root && self.index_may_omit_entries(volume_id, &folder.path);
        (
            Some(FolderAggregate {
                item_count: durable.item_count,
                total_size_bytes: durable.total_size_bytes,
                total_allocated_size_bytes: durable.total_allocated_size_bytes,
                allocated_bytes_known_count: durable.allocated_bytes_known_count,
                allocated_bytes_total_count: durable.allocated_bytes_total_count,
                complete: durable.complete && !omits_entries,
                truncated_or_overflowed: durable.truncated_or_overflowed,
            }),
            stats,
        )
    }

    pub fn set_projection_memory_budget(&self, maximum_bytes: usize) {
        let mut s = self.state.lock();
        let vols = s.store.get_all_volumes_without_entry_counts();
        let before: HashMap<VolumeRowId, bool> = vols
            .iter()
            .map(|m| (m.row_id, s.projection.needs_reload(m.row_id)))
            .collect();
        let evicted = s.projection.set_maximum_memory_bytes(maximum_bytes);
        let mut residency_changed = evicted;
        for m in &vols {
            let after = s.projection.needs_reload(m.row_id);
            if before.get(&m.row_id).copied() != Some(after) {
                residency_changed = true;
            }
        }
        if residency_changed {
            advance_residency_epochs_for_structural_change_locked(&mut s, &self.counters);
        } else {
            record_metadata_only_update(&self.counters);
        }
    }

    #[must_use]
    pub fn get_projection_memory_diagnostics(&self) -> MemoryDiagnostics {
        self.state.lock().projection.get_memory_diagnostics()
    }

    #[must_use]
    pub fn get_projection_memory_breakdown(&self) -> MemoryBreakdown {
        self.state.lock().projection.get_memory_breakdown()
    }

    #[must_use]
    pub fn is_volume_evicted(&self, volume_id: VolumeRowId) -> bool {
        self.state.lock().projection.needs_reload(volume_id)
    }

    pub fn unload_volume_from_projection(&self, volume_id: VolumeRowId) {
        let mut s = self.state.lock();
        let was_evicted = s.projection.needs_reload(volume_id);
        s.projection.evict_volume(volume_id);
        if !was_evicted && s.projection.needs_reload(volume_id) {
            advance_residency_epochs_for_structural_change_locked(&mut s, &self.counters);
        } else {
            record_metadata_only_update(&self.counters);
        }
    }

    pub fn search_indexed(
        &self,
        request: &IndexedSearchRequest,
        mut timings: Option<&mut SearchTimings>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> IndexedSearchResponse {
        self.notify_user_activity();
        // Fast lock-free UFFS-inspired CompactSearchIndex path (0.2–5 ms, zero SQLite/mutex).
        // When live mutations (`apply_usn_batch*` / `apply_mft_batch*` / `forget_volume`) have
        // committed since the last compact build (`compact_mutations_since_build > 0`), fall
        // through to the live SQLite/Projection read plane so newly created/renamed/deleted
        // entries are immediately searchable with zero staleness until compact refresh completes.
        let detailed = timings.as_ref().is_some_and(|t| t.detailed_diagnostics);
        let proj_only = timings.as_ref().is_some_and(|t| t.projection_only);
        let current_compact_gen = self.compact_source_generation.load(Ordering::Acquire);
        if !detailed
            && !proj_only
            && !self.compact_bypass_active.load(Ordering::Acquire)
            && self.compact_mutations_since_build.load(Ordering::Acquire) == 0
            && request.request_id != 0
            && is_indexed_search_scope_valid(request.scope)
            && is_indexed_search_sort_valid(request.sort_field)
            && !request.query.is_empty()
            && request.query.len() <= K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize
            && request.scope_path.len() <= K_MAX_PATH_LENGTH_CHARS as usize
            && request.max_results != 0
            && let Some((compact, excluded)) = {
                let guard = self.compact_index.read();
                guard.as_ref().and_then(|published| {
                    if published.proven_fresh
                        && published.covered_generation == current_compact_gen
                        && !published.index.is_empty()
                    {
                        Some((
                            Arc::clone(&published.index),
                            Arc::clone(&published.excluded),
                        ))
                    } else {
                        None
                    }
                })
            }
            && self.compact_source_generation.load(Ordering::Acquire) == current_compact_gen
            && self.compact_mutations_since_build.load(Ordering::Acquire) == 0
            && !self.compact_bypass_active.load(Ordering::Acquire)
            && let Ok(query_str) = String::from_utf16(&request.query)
            && let Ok(scope_path_str) = String::from_utf16(&request.scope_path)
        {
            let start = Instant::now();
            let search_lifecycle_epoch = self.counters.lifecycle_epoch.load(Ordering::Acquire);
            let is_cancelled = || -> bool {
                self.counters.lifecycle_epoch.load(Ordering::Acquire) != search_lifecycle_epoch
                    || cancelled.is_some_and(|cb| cb())
            };
            let _lease =
                CounterLease::new(&self.counters.active_searches, &self.counters.peak_searches);
            if let Some(resp) = crate::compact_search::search_included_entries(
                &compact,
                request,
                &query_str,
                &scope_path_str,
                &excluded,
                &is_cancelled,
            ) {
                match resp.status {
                    IndexedSearchStatus::Completed => {
                        self.counters
                            .completed_searches
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    IndexedSearchStatus::Cancelled => {
                        self.counters
                            .cancelled_searches
                            .fetch_add(1, Ordering::Relaxed);
                        if let Some(t) = timings.as_deref_mut() {
                            t.cancelled = true;
                        }
                    }
                    _ => {}
                }
                if let Some(t) = timings.as_deref_mut() {
                    t.total_ms = start.elapsed().as_secs_f64() * 1000.0;
                    t.filename_index_used = true;
                }
                return resp;
            }
        }
        if !detailed
            && !proj_only
            && let Some(resp) =
                self.search_compact_with_overlay(request, timings.as_deref_mut(), cancelled)
        {
            return resp;
        }
        self.search_indexed_read_plane(request, timings, cancelled)
    }

    /// Serves a search from the published compact index after some entries changed.
    ///
    /// The index answers for every entry that did not change. The changed ones are read from a
    /// store snapshot taken at the same generation, and both go through the same
    /// [`SearchAccumulator`] the read plane uses, which decides matches, order and truncation.
    ///
    /// Returns `None` when the read plane has to answer instead.
    fn search_compact_with_overlay(
        &self,
        request: &IndexedSearchRequest,
        timings: Option<&mut SearchTimings>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Option<IndexedSearchResponse> {
        if self.compact_bypass_active.load(Ordering::Acquire)
            || request.request_id == 0
            || !is_indexed_search_scope_valid(request.scope)
            || !is_indexed_search_sort_valid(request.sort_field)
            || request.query.is_empty()
            || request.query.len() > K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize
            || request.scope_path.len() > K_MAX_PATH_LENGTH_CHARS as usize
            || request.max_results == 0
        {
            return None;
        }
        let query_str = String::from_utf16(&request.query).ok()?;
        let scope_path_str = String::from_utf16(&request.scope_path).ok()?;
        let start = Instant::now();
        let search_lifecycle_epoch = self.counters.lifecycle_epoch.load(Ordering::Acquire);
        let is_cancelled = || -> bool {
            self.counters.lifecycle_epoch.load(Ordering::Acquire) != search_lifecycle_epoch
                || cancelled.is_some_and(|cb| cb())
        };

        let (index, excluded, overlay) = self.capture_compact_overlay(&is_cancelled)?;
        let _lease =
            CounterLease::new(&self.counters.active_searches, &self.counters.peak_searches);
        let from_index = crate::compact_search::search_unchanged_entries(
            &index,
            request,
            &query_str,
            &scope_path_str,
            &overlay.hidden,
            &excluded,
            &is_cancelled,
        )?;
        let search_request = build_search_request(request, &query_str, scope_path_str);
        let mut accumulator = SearchAccumulator::new(&search_request, Some(&is_cancelled), None);
        for candidate in from_index
            .candidates
            .into_iter()
            .chain(overlay.current.iter().cloned())
        {
            if !accumulator.add(candidate, None) {
                break;
            }
        }
        let found = accumulator.finish();
        let mut response = IndexedSearchResponse {
            request_id: request.request_id,
            status: IndexedSearchStatus::Cancelled,
            truncated: false,
            candidates: Vec::new(),
        };
        if from_index.cancelled || found.cancelled || is_cancelled() {
            self.counters
                .cancelled_searches
                .fetch_add(1, Ordering::Relaxed);
            if let Some(t) = timings {
                t.cancelled = true;
            }
            return Some(response);
        }
        response.status = IndexedSearchStatus::Completed;
        response.truncated = from_index.truncated || found.truncated;
        response.candidates = found
            .results
            .into_iter()
            .map(|r| to_indexed_candidate(r.candidate))
            .collect();
        self.counters
            .completed_searches
            .fetch_add(1, Ordering::Relaxed);
        if let Some(t) = timings {
            t.total_ms = start.elapsed().as_secs_f64() * 1000.0;
            t.filename_index_used = true;
        }
        Some(response)
    }

    /// The published index and the changes that bring it up to the current generation.
    fn capture_compact_overlay(&self, is_cancelled: &dyn Fn() -> bool) -> Option<CapturedOverlay> {
        let mut s = self.state.lock();
        // Injected read faults are meant for the read plane.
        if !s.store.is_open()
            || self.compact_bypass_active.load(Ordering::Acquire)
            || s.read_session_fault_injector.is_some()
        {
            return None;
        }
        let generation = self.compact_source_generation.load(Ordering::Acquire);
        let base_generation = s.compact_overlay.base_generation(generation)?;
        let (index, excluded) = self
            .compact_index
            .read()
            .as_ref()
            .filter(|p| {
                p.proven_fresh && p.covered_generation == base_generation && !p.index.is_empty()
            })
            .map(|p| (Arc::clone(&p.index), Arc::clone(&p.excluded)))?;
        if !compact_volumes_are_current_locked(&s, &index) {
            return None;
        }
        if let Some(resolved) = s.compact_overlay.resolved(&index) {
            return Some((index, excluded, resolved));
        }

        let rules = s.volume_rules.clone();
        let base = s.compact_overlay.base(&index);
        let revision = s.compact_overlay.revision();
        let changed = s.compact_overlay.changed();
        // Pins the snapshot before the lock is released, so it shows exactly this generation.
        let mut reader = s
            .store
            .open_read_session_with_options(make_read_session_options(&s, None))?;
        drop(s);

        let prefixes = index
            .volumes
            .iter()
            .map(|v| (v.row_id, v.prefix.clone()))
            .collect();
        let mut rows = SnapshotRows {
            reader: &mut reader,
            ancestors: DurableAncestorCache::new(),
            prefixes: &prefixes,
            is_cancelled,
        };
        let mut resolved = resolve_overlay(&index, &base, &changed, &mut rows)?;
        resolved
            .current
            .retain(|c| candidate_included_by_rules(&rules, c));
        let resolved = Arc::new(resolved);
        self.state
            .lock()
            .compact_overlay
            .store_resolved(&index, revision, &resolved);
        Some((index, excluded, resolved))
    }

    fn search_indexed_read_plane(
        &self,
        request: &IndexedSearchRequest,
        mut timings: Option<&mut SearchTimings>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> IndexedSearchResponse {
        let total_start = timings.as_ref().map(|_| Instant::now());
        if let Some(t) = timings.as_deref_mut() {
            t.cancelled = false;
        }
        let detailed_diagnostics = timings.as_ref().is_some_and(|t| t.detailed_diagnostics);
        let projection_only = timings.as_ref().is_some_and(|t| t.projection_only);

        let finish_total = |t: Option<&mut SearchTimings>| {
            if let (Some(t), Some(start)) = (t, total_start) {
                t.total_ms = start.elapsed().as_secs_f64() * 1000.0;
            }
        };

        let mut result = IndexedSearchResponse {
            request_id: request.request_id,
            status: IndexedSearchStatus::Unavailable,
            truncated: false,
            candidates: Vec::new(),
        };

        let search_lifecycle_epoch = self.counters.lifecycle_epoch.load(Ordering::Acquire);
        let is_cancelled = || -> bool {
            self.counters.lifecycle_epoch.load(Ordering::Acquire) != search_lifecycle_epoch
                || cancelled.is_some_and(|cb| cb())
        };

        if request.request_id == 0
            || !is_indexed_search_scope_valid(request.scope)
            || !is_indexed_search_sort_valid(request.sort_field)
            || request.query.is_empty()
            || request.query.len() > K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize
            || request.scope_path.len() > K_MAX_PATH_LENGTH_CHARS as usize
            || request.max_results == 0
        {
            result.status = IndexedSearchStatus::InvalidRequest;
            finish_total(timings);
            return result;
        }

        let Ok(query_str) = String::from_utf16(&request.query) else {
            result.status = IndexedSearchStatus::InvalidRequest;
            finish_total(timings);
            return result;
        };
        let Ok(scope_path_str) = String::from_utf16(&request.scope_path) else {
            result.status = IndexedSearchStatus::InvalidRequest;
            finish_total(timings);
            return result;
        };

        let _active_search_lease =
            CounterLease::new(&self.counters.active_searches, &self.counters.peak_searches);

        if is_cancelled() {
            result.status = IndexedSearchStatus::Cancelled;
            self.counters
                .cancelled_searches
                .fetch_add(1, Ordering::Relaxed);
            if let Some(t) = timings.as_deref_mut() {
                t.cancelled = true;
            }
            finish_total(timings);
            return result;
        }

        let query_start = timings.as_ref().map(|_| Instant::now());
        let search_request = build_search_request(request, &query_str, scope_path_str);
        if let (Some(t), Some(qs)) = (timings.as_deref_mut(), query_start) {
            t.query_parse_ms = qs.elapsed().as_secs_f64() * 1000.0;
        }

        struct SearchDependency {
            volume_id: VolumeRowId,
            data_epoch: u64,
            configuration_epoch: u64,
        }

        struct SearchContext {
            query_visible_epoch: u64,
            dependency_set_epoch: u64,
            durable_configuration_set_epoch: u64,
            all_volumes: bool,
            rule_filter_active: bool,
            prefixes: HashMap<VolumeRowId, Vec<u16>>,
            prefix_strings: HashMap<VolumeRowId, String>,
            rules: HashMap<VolumeRowId, VolumeSetting>,
            dependencies: Vec<SearchDependency>,
            searchable_volumes: Vec<VolumeRowId>,
            cold_volumes: HashSet<VolumeRowId>,
            ordered_cold: Vec<VolumeRowId>,
            reader: Option<StoreReadSession>,
            cursor: ProjectionEntryCursor,
            filename_candidates: Option<Vec<u32>>,
            phase_hook: Option<Arc<dyn Fn(SearchPhase) + Send + Sync>>,
            force_canonical_cold_scan: bool,
        }

        let mut search_response = ff_search::search::SearchResponse::default();
        let mut search_diagnostics = SearchDiagnostics::default();
        let mut generation_restarts = 0usize;
        let mut projection_rows_examined = 0usize;
        let mut projection_entries_visited = 0usize;
        let mut name_pool_lookups = 0usize;
        let mut empty_names_rejected = 0usize;
        let mut name_views_constructed = 0usize;
        let mut candidate_objects_materialized = 0usize;
        let mut candidate_name_copies = 0usize;
        let mut cold_rows_examined = 0usize;
        let mut cold_volumes_searched = 0usize;
        let mut peak_cold_live_records = 0usize;
        let mut peak_cold_live_name_bytes = 0usize;
        let mut durable_ancestor_sql_probes = 0u64;
        let mut durable_ancestor_cache_hits = 0u64;
        let mut durable_ancestor_cache_misses = 0u64;
        let mut store_stream_ms = 0.0f64;
        let mut lock_wait_ms = 0.0f64;
        let mut max_lock_hold_ms = 0.0f64;
        let mut searched_cold_volumes = false;
        let mut unavailable = false;
        let mut completed = false;
        let mut durable_fallback_needed = false;
        let mut durable_fallback_used = false;
        let mut durable_fallback_succeeded = false;
        let mut durable_fallback_attempts = 0usize;
        let mut durable_fallback_rows_streamed = 0usize;
        let mut relevant_invalidations = 0usize;
        let mut hot_lightweight_rows_captured = 0usize;
        let mut hot_rows_rejected_before_mat = 0usize;
        let mut view_path_fallback_rows = 0usize;
        let mut lightweight_capture_ms = 0.0f64;
        let mut view_matching_ms = 0.0f64;
        let mut survivor_materialization_ms = 0.0f64;
        let mut view_path_used = false;

        let capture_context = |prepare_projection: bool,
                               timings_ref: Option<&mut SearchTimings>,
                               lock_wait_out: &mut f64,
                               max_hold_out: &mut f64,
                               unavailable_out: &mut bool,
                               searched_cold_out: &mut bool|
         -> Option<SearchContext> {
            // Pre-pass outside mutex: resolve uncached drive letters.
            {
                let unresolved: Vec<(VolumeRowId, VolumeKey)> = {
                    let wait_start = Instant::now();
                    let s = self.state.lock();
                    *lock_wait_out += wait_start.elapsed().as_secs_f64() * 1000.0;
                    let hold_start = Instant::now();
                    let list = if s.store.is_open() {
                        s.store
                            .get_all_volumes_without_entry_counts()
                            .into_iter()
                            .filter(|entry| {
                                if let Some(rule) = s.volume_rules.get(&entry.row_id) {
                                    if !rule.enabled {
                                        return false;
                                    }
                                    if !normalize_volume_prefix_u16(&rule.key).is_empty() {
                                        return false;
                                    }
                                }
                                !s.cached_volume_prefixes.contains_key(&entry.row_id)
                            })
                            .map(|e| (e.row_id, e.key))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    *max_hold_out = max_hold_out.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                    list
                };
                if !unresolved.is_empty() {
                    let mut resolved = Vec::with_capacity(unresolved.len());
                    for (row_id, key) in unresolved {
                        if let Some(letter) = resolve_drive_letter_for_volume_key(&key) {
                            resolved.push((row_id, vec![letter, b':' as u16]));
                        }
                    }
                    if !resolved.is_empty() {
                        let wait_start = Instant::now();
                        let mut s = self.state.lock();
                        *lock_wait_out += wait_start.elapsed().as_secs_f64() * 1000.0;
                        let hold_start = Instant::now();
                        if s.store.is_open() {
                            for (row_id, prefix) in resolved {
                                s.cached_volume_prefixes.entry(row_id).or_insert(prefix);
                            }
                        }
                        *max_hold_out =
                            max_hold_out.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                    }
                }
            }

            let wait_start = Instant::now();
            let s = self.state.lock();
            *lock_wait_out += wait_start.elapsed().as_secs_f64() * 1000.0;
            let hold_start = Instant::now();

            if !s.store.is_open() {
                *unavailable_out = true;
                *max_hold_out = max_hold_out.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                return None;
            }

            let query_visible_epoch = self.counters.query_visible_epoch.load(Ordering::Acquire);
            let dependency_set_epoch = self.counters.dependency_set_epoch.load(Ordering::Acquire);
            let durable_configuration_set_epoch = self
                .counters
                .durable_configuration_set_epoch
                .load(Ordering::Acquire);
            let all_volumes = search_request.scope == SearchScope::AllIndexedLocations;
            let phase_hook = s.search_test_hooks.on_phase.clone();
            let force_canonical_cold_scan = s.search_test_hooks.force_canonical_cold_scan;

            let mut configured_prefixes: HashMap<VolumeRowId, Vec<u16>> = HashMap::new();
            let mut disabled_volumes: HashSet<VolumeRowId> = HashSet::new();
            for (&vol_id, setting) in &s.volume_rules {
                if !setting.enabled {
                    disabled_volumes.insert(vol_id);
                    continue;
                }
                let p = normalize_volume_prefix_u16(&setting.key);
                if !p.is_empty() {
                    configured_prefixes.insert(vol_id, p);
                }
            }

            let meta_start = timings_ref.as_ref().map(|_| Instant::now());
            let metadata = s.store.get_all_volumes_without_entry_counts();
            if let (Some(t), Some(ms)) = (timings_ref, meta_start) {
                t.sqlite_metadata_ms += ms.elapsed().as_secs_f64() * 1000.0;
            }

            let mut prefixes = HashMap::with_capacity(metadata.len());
            let mut prefix_strings = HashMap::with_capacity(metadata.len());
            let mut rules = HashMap::with_capacity(metadata.len());
            let mut searchable_volumes = Vec::with_capacity(metadata.len());
            let mut rule_filter_active = false;

            for meta_entry in metadata {
                // An unplugged drive keeps its rows, but they lead nowhere until it is back.
                if !meta_entry.available || disabled_volumes.contains(&meta_entry.row_id) {
                    continue;
                }
                let prefix = if let Some(p) = configured_prefixes.get(&meta_entry.row_id) {
                    p.clone()
                } else if let Some(p) = s.cached_volume_prefixes.get(&meta_entry.row_id) {
                    p.clone()
                } else {
                    continue;
                };
                if prefix.is_empty() {
                    continue;
                }
                let prefix_str = String::from_utf16_lossy(&prefix);
                if !all_volumes && !same_volume(&search_request.scope_path, &prefix_str) {
                    continue;
                }
                prefixes.insert(meta_entry.row_id, prefix);
                prefix_strings.insert(meta_entry.row_id, prefix_str);
                if let Some(rule) = s.volume_rules.get(&meta_entry.row_id) {
                    if !rule.rules.is_empty() {
                        rule_filter_active = true;
                    }
                    rules.insert(meta_entry.row_id, rule.clone());
                }
                searchable_volumes.push(meta_entry.row_id);
            }
            searchable_volumes.sort_unstable();

            if searchable_volumes.is_empty() {
                *unavailable_out = true;
                *max_hold_out = max_hold_out.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                return None;
            }

            let mut dependencies = Vec::with_capacity(searchable_volumes.len());
            let mut cold_volumes = HashSet::new();
            for &vol_id in &searchable_volumes {
                let data_epoch = s.volume_data_epochs.get(&vol_id).copied().unwrap_or(0);
                let config_epoch = s
                    .volume_configuration_epochs
                    .get(&vol_id)
                    .copied()
                    .unwrap_or(0);
                dependencies.push(SearchDependency {
                    volume_id: vol_id,
                    data_epoch,
                    configuration_epoch: config_epoch,
                });
                if prepare_projection && s.projection.needs_reload(vol_id) {
                    cold_volumes.insert(vol_id);
                }
            }
            let mut ordered_cold: Vec<VolumeRowId> = cold_volumes.iter().copied().collect();
            ordered_cold.sort_unstable();
            *searched_cold_out = *searched_cold_out || !ordered_cold.is_empty();

            let probe = s.search_test_hooks.candidate_planner_probe.clone();
            let opts = make_read_session_options(&s, probe);
            let Some(reader) = s.store.open_read_session_with_options(opts) else {
                self.counters
                    .reader_failures
                    .fetch_add(1, Ordering::Relaxed);
                *unavailable_out = true;
                *max_hold_out = max_hold_out.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                return None;
            };

            let (cursor, filename_candidates) = if prepare_projection {
                let cur = s.projection.begin_entry_cursor();
                let has_resident = cold_volumes.len() < searchable_volumes.len();
                let cands = if has_resident
                    && !search_request.query.folded_ascii_literal_terms.is_empty()
                {
                    let refs: Vec<&[u16]> = search_request
                        .query
                        .folded_ascii_literal_terms
                        .iter()
                        .map(Vec::as_slice)
                        .collect();
                    s.projection.filename_candidate_indices_multi(
                        &refs,
                        K_MAXIMUM_FILENAME_INDEX_CANDIDATES,
                    )
                } else {
                    None
                };
                (cur, cands)
            } else {
                (ProjectionEntryCursor::default(), None)
            };

            *max_hold_out = max_hold_out.max(hold_start.elapsed().as_secs_f64() * 1000.0);

            Some(SearchContext {
                query_visible_epoch,
                dependency_set_epoch,
                durable_configuration_set_epoch,
                all_volumes,
                rule_filter_active,
                prefixes,
                prefix_strings,
                rules,
                dependencies,
                searchable_volumes,
                cold_volumes,
                ordered_cold,
                reader: Some(reader),
                cursor,
                filename_candidates,
                phase_hook,
                force_canonical_cold_scan,
            })
        };

        let is_context_current_locked =
            |s: &PipelineState, ctx: &SearchContext, include_data_epochs: bool| -> bool {
                if !s.store.is_open() {
                    return false;
                }
                if ctx.all_volumes {
                    if include_data_epochs {
                        if self.counters.dependency_set_epoch.load(Ordering::Acquire)
                            != ctx.dependency_set_epoch
                        {
                            return false;
                        }
                    } else if self
                        .counters
                        .durable_configuration_set_epoch
                        .load(Ordering::Acquire)
                        != ctx.durable_configuration_set_epoch
                    {
                        return false;
                    }
                }
                for dep in &ctx.dependencies {
                    let data_epoch = s
                        .volume_data_epochs
                        .get(&dep.volume_id)
                        .copied()
                        .unwrap_or(0);
                    let config_epoch = s
                        .volume_configuration_epochs
                        .get(&dep.volume_id)
                        .copied()
                        .unwrap_or(0);
                    if config_epoch != dep.configuration_epoch
                        || (include_data_epochs && data_epoch != dep.data_epoch)
                    {
                        return false;
                    }
                }
                true
            };

        for restart in 0..=K_MAX_GENERATION_RESTARTS {
            if is_cancelled() {
                result.status = IndexedSearchStatus::Cancelled;
                self.counters
                    .cancelled_searches
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(t) = timings.as_deref_mut() {
                    t.cancelled = true;
                }
                finish_total(timings);
                return result;
            }

            let Some(mut context) = capture_context(
                true,
                timings.as_deref_mut(),
                &mut lock_wait_ms,
                &mut max_lock_hold_ms,
                &mut unavailable,
                &mut searched_cold_volumes,
            ) else {
                break;
            };
            if let Some(t) = timings.as_deref_mut() {
                t.filename_index_used = context.filename_candidates.is_some();
                t.filename_index_candidate_count =
                    context.filename_candidates.as_ref().map_or(0, Vec::len);
            }

            let _durable_reader_lease = CounterLease::new(
                &self.counters.active_durable_readers,
                &self.counters.peak_durable_readers,
            );

            if let Some(ref hook) = context.phase_hook {
                hook(SearchPhase::WorkStarted);
            }

            let mut stale = false;
            let mut stream_failed = false;
            let mut matching_hook_called = false;
            let mut cold_hook_called = false;

            let search_start = Instant::now();
            let diag_opt = if detailed_diagnostics || projection_only {
                Some(&mut search_diagnostics)
            } else {
                None
            };
            let mut accumulator =
                SearchAccumulator::new(&search_request, Some(&is_cancelled), diag_opt);

            let mut required_char_mask = 0u64;
            if !search_request.query.folded_ascii_literal_terms.is_empty()
                && search_request.query.or_branches.is_empty()
            {
                for term in &search_request.query.folded_ascii_literal_terms {
                    if !term.is_empty() {
                        required_char_mask |= Projection::compute_ascii_fold_char_mask(term);
                    }
                }
                required_char_mask &= !(1u64 << 63);
            }
            let dense_char_mask = if context.filename_candidates.is_none() {
                required_char_mask
            } else {
                0
            };

            let use_view_hot_path = !projection_only && search_request.query.view_compatible;
            let folder_needed_for_view = (search_request.scope != SearchScope::AllIndexedLocations)
                || search_request.query.requires_folder
                || search_request.candidate_filter_requires_folder;

            // --- Path 1: O(Subtree) Fast Path ---
            let is_folder_scoped = matches!(
                search_request.scope,
                SearchScope::CurrentFolder | SearchScope::CurrentFolderAndSubfolders
            );
            let mut hot_exhausted = false;

            if !projection_only
                && is_folder_scoped
                && !search_request.scope_path.is_empty()
                && context.cold_volumes.is_empty()
                && context.searchable_volumes.len() == 1
            {
                let target_volume_id = context.searchable_volumes[0];
                let target_prefix = context.prefixes[&target_volume_id].clone();
                let target_prefix_str = context.prefix_strings[&target_volume_id].clone();

                let subtree_root = {
                    let wait_start = Instant::now();
                    let mut s = self.state.lock();
                    lock_wait_ms += wait_start.elapsed().as_secs_f64() * 1000.0;
                    let hold_start = Instant::now();
                    let res = if !is_context_current_locked(&s, &context, true) {
                        stale = true;
                        None
                    } else {
                        find_subtree_root_locked(
                            &mut s,
                            target_volume_id,
                            &target_prefix,
                            &request.scope_path,
                        )
                    };
                    max_lock_hold_ms =
                        max_lock_hold_ms.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                    res
                };

                let use_subtree_fast_path = !stale
                    && subtree_root.as_ref().is_some_and(|root| {
                        !(search_request.scope == SearchScope::CurrentFolderAndSubfolders
                            && root.is_volume_root
                            && context.filename_candidates.is_some())
                    });

                if use_subtree_fast_path {
                    let root = subtree_root.expect("checked is_some");
                    let recurse_subfolders =
                        search_request.scope == SearchScope::CurrentFolderAndSubfolders;
                    struct PendingSubtreeDir {
                        frn: FileId,
                        folder_path: String,
                        depth: usize,
                    }
                    struct SubtreeHotRow {
                        base: LightweightHotRow,
                        folder_idx: usize,
                    }
                    let mut pending_dirs = VecDeque::new();
                    pending_dirs.push_back(PendingSubtreeDir {
                        frn: root.frn,
                        folder_path: String::from_utf16_lossy(&root.canonical_path),
                        depth: 0,
                    });
                    let mut visited_dirs = HashSet::new();
                    visited_dirs.insert(root.frn);
                    let mut current_child_offset = 0usize;

                    while !pending_dirs.is_empty() && !stale && !is_cancelled() {
                        let mut rows = Vec::with_capacity(K_HOT_CANDIDATE_CHUNK_ROWS);
                        let mut name_buffer: Vec<u16> = Vec::new();
                        let mut chunk_folders: Vec<String> = Vec::with_capacity(16);
                        {
                            let wait_start = Instant::now();
                            let s = self.state.lock();
                            lock_wait_ms += wait_start.elapsed().as_secs_f64() * 1000.0;
                            let hold_start = Instant::now();
                            if !is_context_current_locked(&s, &context, true) {
                                stale = true;
                            } else {
                                let capture_start = Instant::now();
                                while !pending_dirs.is_empty()
                                    && rows.len() < K_HOT_CANDIDATE_CHUNK_ROWS
                                {
                                    let dir_frn = pending_dirs[0].frn;
                                    let dir_depth = pending_dirs[0].depth;
                                    let children =
                                        s.projection.child_indices(target_volume_id, dir_frn);
                                    let mut dir_folder_idx = usize::MAX;
                                    while current_child_offset < children.len()
                                        && rows.len() < K_HOT_CANDIDATE_CHUNK_ROWS
                                    {
                                        let child_slot = children[current_child_offset];
                                        current_child_offset += 1;
                                        let child = s.projection.entry_at(child_slot);
                                        if child.frn == dir_frn {
                                            continue;
                                        }
                                        let is_dir =
                                            (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0;
                                        if recurse_subfolders
                                            && is_dir
                                            && dir_depth + 1 < 4096
                                            && visited_dirs.insert(child.frn)
                                        {
                                            let dir_name = s.projection.names().get(child.name_id);
                                            if !dir_name.is_empty() {
                                                let mut child_dir =
                                                    pending_dirs[0].folder_path.clone();
                                                if !child_dir.is_empty()
                                                    && !child_dir.ends_with('\\')
                                                {
                                                    child_dir.push('\\');
                                                }
                                                child_dir
                                                    .push_str(&String::from_utf16_lossy(dir_name));
                                                pending_dirs.push_back(PendingSubtreeDir {
                                                    frn: child.frn,
                                                    folder_path: child_dir,
                                                    depth: dir_depth + 1,
                                                });
                                            }
                                        }

                                        if detailed_diagnostics {
                                            projection_entries_visited += 1;
                                        }
                                        projection_rows_examined += 1;
                                        if required_char_mask != 0 {
                                            let slot_mask =
                                                s.projection.name_char_mask_at(child_slot);
                                            if (slot_mask & (1u64 << 63)) == 0
                                                && (slot_mask & required_char_mask)
                                                    != required_char_mask
                                            {
                                                hot_rows_rejected_before_mat += 1;
                                                continue;
                                            }
                                        }

                                        name_pool_lookups += 1;
                                        let name = s.projection.names().get(child.name_id);
                                        if name.is_empty() {
                                            if detailed_diagnostics {
                                                empty_names_rejected += 1;
                                            }
                                            continue;
                                        }
                                        if dir_folder_idx == usize::MAX {
                                            dir_folder_idx = chunk_folders.len();
                                            chunk_folders.push(pending_dirs[0].folder_path.clone());
                                        }
                                        let name_offset = name_buffer.len();
                                        let name_length = name.len();
                                        name_buffer.extend_from_slice(name);
                                        name_views_constructed += 1;

                                        rows.push(SubtreeHotRow {
                                            base: LightweightHotRow {
                                                volume_row_id: child.volume_row_id,
                                                frn: child.frn,
                                                parent_frn: child.parent_frn,
                                                size_bytes: child.size_bytes,
                                                modified_time: child.last_modified_time,
                                                created_time: child.creation_time,
                                                allocated_size_bytes: child.allocated_size_bytes,
                                                is_directory: is_dir,
                                                is_hidden: (child.attributes
                                                    & K_FILE_ATTRIBUTE_HIDDEN)
                                                    != 0,
                                                allocated_size_known: child.allocated_size_known,
                                                name_offset,
                                                name_length,
                                                name_is_ascii: child.name_is_ascii,
                                            },
                                            folder_idx: dir_folder_idx,
                                        });
                                    }
                                    if current_child_offset >= children.len() {
                                        pending_dirs.pop_front();
                                        current_child_offset = 0;
                                    }
                                }
                                lightweight_capture_ms +=
                                    capture_start.elapsed().as_secs_f64() * 1000.0;
                                hot_lightweight_rows_captured += rows.len();
                                if use_view_hot_path {
                                    view_path_used = true;
                                }
                            }
                            max_lock_hold_ms =
                                max_lock_hold_ms.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                        }

                        if !matching_hook_called {
                            if let Some(ref hook) = context.phase_hook {
                                hook(SearchPhase::Matching);
                            }
                            matching_hook_called = true;
                        }
                        if stale || is_cancelled() || accumulator.is_cancelled() {
                            break;
                        }

                        let mut chunk_pure_view_ms = 0.0f64;
                        for row in &rows {
                            if stale || is_cancelled() || accumulator.is_cancelled() {
                                break;
                            }
                            let name_slice = &name_buffer
                                [row.base.name_offset..row.base.name_offset + row.base.name_length];
                            let folder_path = &chunk_folders[row.folder_idx];
                            if use_view_hot_path {
                                let view = CandidateView {
                                    name: name_slice,
                                    folder: folder_path,
                                    size_bytes: row.base.size_bytes,
                                    modified_time: row.base.modified_time,
                                    is_directory: row.base.is_directory,
                                    created_time: row.base.created_time,
                                    volume_id: row.base.volume_row_id.0,
                                    id: row.base.frn.low,
                                    parent_id: row.base.parent_frn.low,
                                    persistent_indexed: true,
                                    name_ascii_lower: false,
                                    allocated_size_bytes: row.base.allocated_size_bytes,
                                    allocated_size_known: row.base.allocated_size_known,
                                    name_is_ascii: row.base.name_is_ascii,
                                    is_hidden: row.base.is_hidden,
                                };
                                let view_start = Instant::now();
                                let accepted = search_request.query.matches_view(&view, None);
                                chunk_pure_view_ms += view_start.elapsed().as_secs_f64() * 1000.0;
                                if !accepted {
                                    hot_rows_rejected_before_mat += 1;
                                    continue;
                                }
                                let surv_start = Instant::now();
                                let mut cand = make_projection_candidate_from_lightweight(
                                    &row.base,
                                    name_slice,
                                    &target_prefix_str,
                                );
                                cand.folder = folder_path.clone();
                                candidate_name_copies += 1;
                                if context.rule_filter_active
                                    && !candidate_included_by_rules(&context.rules, &cand)
                                {
                                    continue;
                                }
                                if !accumulator.add_view_matched(cand, None) {
                                    break;
                                }
                                candidate_objects_materialized += 1;
                                survivor_materialization_ms +=
                                    surv_start.elapsed().as_secs_f64() * 1000.0;
                            } else {
                                view_path_fallback_rows += 1;
                                let mut cand = make_projection_candidate_from_lightweight(
                                    &row.base,
                                    name_slice,
                                    &target_prefix_str,
                                );
                                cand.folder = folder_path.clone();
                                candidate_name_copies += 1;
                                if context.rule_filter_active
                                    && !candidate_included_by_rules(&context.rules, &cand)
                                {
                                    continue;
                                }
                                if !accumulator.add(cand, None) {
                                    break;
                                }
                                candidate_objects_materialized += 1;
                            }
                        }
                        view_matching_ms += chunk_pure_view_ms;
                        if stale || is_cancelled() || accumulator.is_cancelled() || stream_failed {
                            break;
                        }
                    }

                    if !stale && pending_dirs.is_empty() {
                        hot_exhausted = true;
                    }
                }
            }

            // --- Path 2: Hot Chunked Projection Scan ---
            let mut filename_index = 0usize;
            while !hot_exhausted && !stale && !is_cancelled() {
                if use_view_hot_path {
                    let mut rows: Vec<LightweightHotRow> =
                        Vec::with_capacity(K_HOT_CANDIDATE_CHUNK_ROWS);
                    let mut name_buffer: Vec<u16> = Vec::new();
                    {
                        let wait_start = Instant::now();
                        let s = self.state.lock();
                        lock_wait_ms += wait_start.elapsed().as_secs_f64() * 1000.0;
                        let hold_start = Instant::now();
                        if !is_context_current_locked(&s, &context, true) {
                            stale = true;
                        } else {
                            let capture_start = Instant::now();
                            while rows.len() < K_HOT_CANDIDATE_CHUNK_ROWS {
                                let (slot_idx, entry) =
                                    if let Some(ref cands) = context.filename_candidates {
                                        if filename_index >= cands.len() {
                                            hot_exhausted = true;
                                            break;
                                        }
                                        let idx = cands[filename_index];
                                        filename_index += 1;
                                        (idx, s.projection.entry_at(idx))
                                    } else if let Some(pair) =
                                        context.cursor.next_with_index(&s.projection)
                                    {
                                        pair
                                    } else {
                                        if context.cursor.stale(&s.projection) {
                                            stale = true;
                                            break;
                                        }
                                        hot_exhausted = true;
                                        break;
                                    };

                                if dense_char_mask != 0 && entry.parent_frn != entry.frn {
                                    let slot_mask = s.projection.name_char_mask_at(slot_idx);
                                    if (slot_mask & (1u64 << 63)) == 0
                                        && (slot_mask & dense_char_mask) != dense_char_mask
                                    {
                                        if detailed_diagnostics
                                            && !context.cold_volumes.contains(&entry.volume_row_id)
                                            && context.prefixes.contains_key(&entry.volume_row_id)
                                        {
                                            projection_entries_visited += 1;
                                            projection_rows_examined += 1;
                                        }
                                        hot_rows_rejected_before_mat += 1;
                                        continue;
                                    }
                                }

                                if context.cold_volumes.contains(&entry.volume_row_id)
                                    || !context.prefixes.contains_key(&entry.volume_row_id)
                                {
                                    continue;
                                }
                                if detailed_diagnostics {
                                    projection_entries_visited += 1;
                                }
                                projection_rows_examined += 1;

                                let (name_offset, name_length) = if entry.parent_frn != entry.frn {
                                    name_pool_lookups += 1;
                                    let name = s.projection.names().get(entry.name_id);
                                    if name.is_empty() {
                                        if detailed_diagnostics {
                                            empty_names_rejected += 1;
                                        }
                                        continue;
                                    }
                                    let off = name_buffer.len();
                                    let len = name.len();
                                    name_buffer.extend_from_slice(name);
                                    (off, len)
                                } else {
                                    (name_buffer.len(), 0)
                                };
                                name_views_constructed += 1;
                                rows.push(LightweightHotRow {
                                    volume_row_id: entry.volume_row_id,
                                    frn: entry.frn,
                                    parent_frn: entry.parent_frn,
                                    size_bytes: entry.size_bytes,
                                    modified_time: entry.last_modified_time,
                                    created_time: entry.creation_time,
                                    allocated_size_bytes: entry.allocated_size_bytes,
                                    is_directory: (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY)
                                        != 0,
                                    is_hidden: (entry.attributes & K_FILE_ATTRIBUTE_HIDDEN) != 0,
                                    allocated_size_known: entry.allocated_size_known,
                                    name_offset,
                                    name_length,
                                    name_is_ascii: entry.name_is_ascii,
                                });
                            }
                            lightweight_capture_ms +=
                                capture_start.elapsed().as_secs_f64() * 1000.0;
                            hot_lightweight_rows_captured += rows.len();
                            view_path_used = true;
                        }
                        max_lock_hold_ms =
                            max_lock_hold_ms.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                    }

                    if !matching_hook_called {
                        if let Some(ref hook) = context.phase_hook {
                            hook(SearchPhase::Matching);
                        }
                        matching_hook_called = true;
                    }

                    if !projection_only {
                        let mut chunk_pure_view_ms = 0.0f64;
                        let reader_cell = std::cell::RefCell::new(context.reader.take());
                        let stale_cell = std::cell::Cell::new(stale);
                        let failed_cell = std::cell::Cell::new(stream_failed);
                        let wait_cell = std::cell::Cell::new(lock_wait_ms);
                        let hold_cell = std::cell::Cell::new(max_lock_hold_ms);
                        for row in &rows {
                            if stale_cell.get() || is_cancelled() || accumulator.is_cancelled() {
                                break;
                            }
                            if row.parent_frn == row.frn {
                                continue; // Drives are not search results.
                            }
                            let name_slice =
                                &name_buffer[row.name_offset..row.name_offset + row.name_length];

                            let view = CandidateView {
                                name: name_slice,
                                folder: "",
                                size_bytes: row.size_bytes,
                                modified_time: row.modified_time,
                                is_directory: row.is_directory,
                                created_time: row.created_time,
                                volume_id: row.volume_row_id.0,
                                id: row.frn.low,
                                parent_id: row.parent_frn.low,
                                persistent_indexed: true,
                                name_ascii_lower: false,
                                allocated_size_bytes: row.allocated_size_bytes,
                                allocated_size_known: row.allocated_size_known,
                                name_is_ascii: row.name_is_ascii,
                                is_hidden: row.is_hidden,
                            };

                            let full_view_eval = !folder_needed_for_view;
                            if full_view_eval
                                && accumulator.can_pre_prune_before_match()
                                && !accumulator.would_admit_view(&view)
                            {
                                hot_rows_rejected_before_mat += 1;
                                continue;
                            }

                            let view_start = Instant::now();
                            let view_accepted = if folder_needed_for_view {
                                search_request
                                    .query
                                    .matches_view_without_folder(&view, None)
                            } else {
                                search_request.query.matches_view(&view, None)
                            };
                            chunk_pure_view_ms += view_start.elapsed().as_secs_f64() * 1000.0;
                            if !view_accepted {
                                hot_rows_rejected_before_mat += 1;
                                continue;
                            }

                            if full_view_eval && !accumulator.admit_view(&view) {
                                hot_rows_rejected_before_mat += 1;
                                continue;
                            }

                            let surv_start = Instant::now();
                            let prefix_str = &context.prefix_strings[&row.volume_row_id];
                            let cand = make_projection_candidate_from_lightweight(
                                row, name_slice, prefix_str,
                            );
                            candidate_name_copies += 1;

                            let materialize = |cand: &mut Candidate| -> bool {
                                let mut reader_ref = reader_cell.borrow_mut();
                                let mut s_val = stale_cell.get();
                                let mut f_val = failed_cell.get();
                                let mut w_val = wait_cell.get();
                                let mut h_val = hold_cell.get();
                                let ok = materialize_candidate_hybrid(
                                    &self.state,
                                    &context.cold_volumes,
                                    &context.prefix_strings,
                                    &context.rules,
                                    context.rule_filter_active,
                                    reader_ref.as_mut(),
                                    cand,
                                    &is_cancelled,
                                    &mut |s| is_context_current_locked(s, &context, true),
                                    &mut s_val,
                                    &mut f_val,
                                    &mut w_val,
                                    &mut h_val,
                                );
                                stale_cell.set(s_val);
                                failed_cell.set(f_val);
                                wait_cell.set(w_val);
                                hold_cell.set(h_val);
                                ok
                            };

                            let cont = if full_view_eval {
                                accumulator.add_view_matched(cand, Some(&materialize))
                            } else {
                                accumulator.add(cand, Some(&materialize))
                            };
                            if !cont {
                                break;
                            }
                            candidate_objects_materialized += 1;
                            survivor_materialization_ms +=
                                surv_start.elapsed().as_secs_f64() * 1000.0;
                            if stale_cell.get() || is_cancelled() || accumulator.is_cancelled() {
                                break;
                            }
                        }
                        context.reader = reader_cell.into_inner();
                        stale = stale_cell.get();
                        stream_failed = failed_cell.get();
                        lock_wait_ms = wait_cell.get();
                        max_lock_hold_ms = hold_cell.get();
                        view_matching_ms += chunk_pure_view_ms;
                    }
                    if stale || is_cancelled() || accumulator.is_cancelled() || stream_failed {
                        break;
                    }
                } else {
                    let mut chunk: Vec<Candidate> = Vec::with_capacity(K_HOT_CANDIDATE_CHUNK_ROWS);
                    {
                        let wait_start = Instant::now();
                        let s = self.state.lock();
                        lock_wait_ms += wait_start.elapsed().as_secs_f64() * 1000.0;
                        let hold_start = Instant::now();
                        if !is_context_current_locked(&s, &context, true) {
                            stale = true;
                        } else {
                            while chunk.len() < K_HOT_CANDIDATE_CHUNK_ROWS {
                                let (slot_idx, entry) =
                                    if let Some(ref cands) = context.filename_candidates {
                                        if filename_index >= cands.len() {
                                            hot_exhausted = true;
                                            break;
                                        }
                                        let idx = cands[filename_index];
                                        filename_index += 1;
                                        (idx, s.projection.entry_at(idx))
                                    } else if let Some(pair) =
                                        context.cursor.next_with_index(&s.projection)
                                    {
                                        pair
                                    } else {
                                        if context.cursor.stale(&s.projection) {
                                            stale = true;
                                            break;
                                        }
                                        hot_exhausted = true;
                                        break;
                                    };

                                if !projection_only
                                    && dense_char_mask != 0
                                    && entry.parent_frn != entry.frn
                                {
                                    let slot_mask = s.projection.name_char_mask_at(slot_idx);
                                    if (slot_mask & (1u64 << 63)) == 0
                                        && (slot_mask & dense_char_mask) != dense_char_mask
                                    {
                                        continue;
                                    }
                                }
                                if entry.parent_frn == entry.frn
                                    || context.cold_volumes.contains(&entry.volume_row_id)
                                {
                                    continue;
                                }
                                let Some(prefix_str) =
                                    context.prefix_strings.get(&entry.volume_row_id)
                                else {
                                    continue;
                                };
                                if detailed_diagnostics {
                                    projection_entries_visited += 1;
                                }
                                projection_rows_examined += 1;
                                if entry.parent_frn != entry.frn {
                                    name_pool_lookups += 1;
                                }
                                let cand =
                                    make_projection_candidate(&s.projection, entry, prefix_str);
                                if cand.name.is_empty() {
                                    if detailed_diagnostics {
                                        empty_names_rejected += 1;
                                    }
                                    continue;
                                }
                                name_views_constructed += 1;
                                candidate_name_copies += 1;
                                chunk.push(cand);
                            }
                            if !projection_only && !search_request.query.view_compatible {
                                view_path_fallback_rows += chunk.len();
                            }
                        }
                        max_lock_hold_ms =
                            max_lock_hold_ms.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                    }
                    if !matching_hook_called {
                        if let Some(ref hook) = context.phase_hook {
                            hook(SearchPhase::Matching);
                        }
                        matching_hook_called = true;
                    }
                    if !projection_only {
                        let reader_cell = std::cell::RefCell::new(context.reader.take());
                        let stale_cell = std::cell::Cell::new(stale);
                        let failed_cell = std::cell::Cell::new(stream_failed);
                        let wait_cell = std::cell::Cell::new(lock_wait_ms);
                        let hold_cell = std::cell::Cell::new(max_lock_hold_ms);
                        for cand in chunk {
                            let materialize = |cand: &mut Candidate| -> bool {
                                let mut reader_ref = reader_cell.borrow_mut();
                                let mut s_val = stale_cell.get();
                                let mut f_val = failed_cell.get();
                                let mut w_val = wait_cell.get();
                                let mut h_val = hold_cell.get();
                                let ok = materialize_candidate_hybrid(
                                    &self.state,
                                    &context.cold_volumes,
                                    &context.prefix_strings,
                                    &context.rules,
                                    context.rule_filter_active,
                                    reader_ref.as_mut(),
                                    cand,
                                    &is_cancelled,
                                    &mut |s| is_context_current_locked(s, &context, true),
                                    &mut s_val,
                                    &mut f_val,
                                    &mut w_val,
                                    &mut h_val,
                                );
                                stale_cell.set(s_val);
                                failed_cell.set(f_val);
                                wait_cell.set(w_val);
                                hold_cell.set(h_val);
                                ok
                            };
                            if !accumulator.add(cand, Some(&materialize)) {
                                break;
                            }
                            candidate_objects_materialized += 1;
                            if stale_cell.get() || is_cancelled() || accumulator.is_cancelled() {
                                break;
                            }
                        }
                        context.reader = reader_cell.into_inner();
                        stale = stale_cell.get();
                        stream_failed = failed_cell.get();
                        lock_wait_ms = wait_cell.get();
                        max_lock_hold_ms = hold_cell.get();
                    }
                    if stale || is_cancelled() || accumulator.is_cancelled() || stream_failed {
                        break;
                    }
                }
            }

            // --- Path 3: Cold Volume Durable Streaming (bounded resumable batches, M1–M2) ---
            if !stale && !is_cancelled() && !accumulator.is_cancelled() {
                let mut ancestor_cache = DurableAncestorCache::new();
                let mut cold_batch: Vec<EntryRecord> = Vec::with_capacity(K_COLD_SEARCH_BATCH_ROWS);
                for &cold_vol_id in &context.ordered_cold {
                    if !cold_hook_called {
                        if let Some(ref hook) = context.phase_hook {
                            hook(SearchPhase::ColdStreaming);
                        }
                        cold_hook_called = true;
                    }
                    if is_cancelled() || stale || accumulator.is_cancelled() {
                        break;
                    }
                    let Some(prefix_str) = context.prefix_strings.get(&cold_vol_id).cloned() else {
                        continue;
                    };
                    if context.reader.is_none() {
                        continue;
                    }
                    cold_volumes_searched += 1;
                    let cold_prefilter = if context.force_canonical_cold_scan {
                        None
                    } else {
                        cold_name_prefilter_needle(&search_request.query)
                    };

                    let probes_before = context
                        .reader
                        .as_ref()
                        .map_or(0, StoreReadSession::find_entry_sql_probes);
                    let stream_open_start = Instant::now();
                    let Some(mut cursor) = context
                        .reader
                        .as_mut()
                        .expect("checked")
                        .open_entry_batch_cursor(cold_vol_id, cold_prefilter.as_deref())
                    else {
                        store_stream_ms += stream_open_start.elapsed().as_secs_f64() * 1000.0;
                        if !is_cancelled() && !stale && !accumulator.is_cancelled() {
                            stream_failed = true;
                        }
                        break;
                    };
                    store_stream_ms += stream_open_start.elapsed().as_secs_f64() * 1000.0;

                    while !cursor.is_done() {
                        if is_cancelled() || stale || accumulator.is_cancelled() || stream_failed {
                            break;
                        }
                        let batch_start = Instant::now();
                        let batch_ok = context
                            .reader
                            .as_mut()
                            .expect("checked")
                            .next_entry_batch_into(
                                &mut cursor,
                                K_COLD_SEARCH_BATCH_ROWS,
                                &mut cold_batch,
                            );
                        store_stream_ms += batch_start.elapsed().as_secs_f64() * 1000.0;
                        if !batch_ok {
                            if !is_cancelled() && !stale && !accumulator.is_cancelled() {
                                stream_failed = true;
                            }
                            break;
                        }
                        if cold_batch.is_empty() {
                            break;
                        }

                        cold_rows_examined += cold_batch.len();
                        if cold_batch.len() > peak_cold_live_records {
                            peak_cold_live_records = cold_batch.len();
                        }
                        let batch_name_bytes: usize =
                            cold_batch.iter().map(|r| r.name.len() * 2).sum();
                        if batch_name_bytes > peak_cold_live_name_bytes {
                            peak_cold_live_name_bytes = batch_name_bytes;
                        }

                        if !projection_only {
                            let reader_cell = std::cell::RefCell::new(context.reader.take());
                            let cache_cell = std::cell::RefCell::new(&mut ancestor_cache);
                            let failed_cell = std::cell::Cell::new(stream_failed);
                            for rec in cold_batch.drain(..) {
                                if is_cancelled()
                                    || stale
                                    || accumulator.is_cancelled()
                                    || failed_cell.get()
                                {
                                    break;
                                }
                                let rec_id = rec.id;
                                let rec_parent_id = rec.parent_id;
                                if rec_parent_id == rec_id {
                                    continue; // Drives are not search results.
                                }
                                if use_view_hot_path {
                                    if rec.name.is_empty() {
                                        continue;
                                    }
                                    let name_is_ascii = rec.name.iter().all(|&u| u <= 0x7f);
                                    let view = CandidateView {
                                        name: &rec.name,
                                        folder: "",
                                        size_bytes: rec.size_bytes,
                                        modified_time: rec.last_modified_time,
                                        is_directory: (rec.attributes & K_FILE_ATTRIBUTE_DIRECTORY)
                                            != 0,
                                        created_time: rec.creation_time,
                                        volume_id: cold_vol_id.0,
                                        id: rec_id.low,
                                        parent_id: rec_parent_id.low,
                                        persistent_indexed: true,
                                        name_ascii_lower: false,
                                        allocated_size_bytes: rec.allocated_size_bytes,
                                        allocated_size_known: rec.allocated_size_known,
                                        name_is_ascii,
                                        is_hidden: (rec.attributes & K_FILE_ATTRIBUTE_HIDDEN) != 0,
                                    };
                                    if !folder_needed_for_view
                                        && accumulator.can_pre_prune_before_match()
                                        && !accumulator.would_admit_view(&view)
                                    {
                                        continue;
                                    }
                                    let view_accepted = if folder_needed_for_view {
                                        search_request
                                            .query
                                            .matches_view_without_folder(&view, None)
                                    } else {
                                        search_request.query.matches_view(&view, None)
                                    };
                                    if !view_accepted {
                                        continue;
                                    }
                                    if !folder_needed_for_view && !accumulator.admit_view(&view) {
                                        continue;
                                    }
                                    let cand =
                                        make_durable_candidate(&rec, cold_vol_id, &prefix_str);
                                    if cand.name.is_empty() {
                                        continue;
                                    }
                                    candidate_name_copies += 1;
                                    let materialize = |cand: &mut Candidate| -> bool {
                                        let mut reader_ref = reader_cell.borrow_mut();
                                        let mut cache_ref = cache_cell.borrow_mut();
                                        let reader = reader_ref.as_mut();
                                        let ok = reader.is_some_and(|r| {
                                            materialize_candidate_folder_durable_known_parent(
                                                r,
                                                &mut cache_ref,
                                                &context.prefix_strings,
                                                rec_id,
                                                rec_parent_id,
                                                cand,
                                                &is_cancelled,
                                            )
                                        });
                                        if !ok {
                                            if reader_ref.as_ref().is_none_or(|r| r.failed()) {
                                                failed_cell.set(true);
                                            }
                                            return false;
                                        }
                                        if context.rule_filter_active
                                            && !candidate_included_by_rules(&context.rules, cand)
                                        {
                                            return false;
                                        }
                                        true
                                    };
                                    let cont = if !folder_needed_for_view {
                                        accumulator.add_view_matched(cand, Some(&materialize))
                                    } else {
                                        accumulator.add(cand, Some(&materialize))
                                    };
                                    if !cont {
                                        break;
                                    }
                                    candidate_objects_materialized += 1;
                                } else {
                                    let cand =
                                        make_durable_candidate(&rec, cold_vol_id, &prefix_str);
                                    if cand.name.is_empty() {
                                        continue;
                                    }
                                    candidate_name_copies += 1;
                                    let materialize = |cand: &mut Candidate| -> bool {
                                        let mut reader_ref = reader_cell.borrow_mut();
                                        let mut cache_ref = cache_cell.borrow_mut();
                                        let reader = reader_ref.as_mut();
                                        let ok = reader.is_some_and(|r| {
                                            materialize_candidate_folder_durable_known_parent(
                                                r,
                                                &mut cache_ref,
                                                &context.prefix_strings,
                                                rec_id,
                                                rec_parent_id,
                                                cand,
                                                &is_cancelled,
                                            )
                                        });
                                        if !ok {
                                            if reader_ref.as_ref().is_none_or(|r| r.failed()) {
                                                failed_cell.set(true);
                                            }
                                            return false;
                                        }
                                        if context.rule_filter_active
                                            && !candidate_included_by_rules(&context.rules, cand)
                                        {
                                            return false;
                                        }
                                        true
                                    };
                                    if !accumulator.add(cand, Some(&materialize)) {
                                        break;
                                    }
                                    candidate_objects_materialized += 1;
                                }
                            }
                            cold_batch.clear();
                            context.reader = reader_cell.into_inner();
                            stream_failed = failed_cell.get();
                        } else {
                            cold_batch.clear();
                        }
                    }

                    let probes_after = context
                        .reader
                        .as_ref()
                        .map_or(probes_before, StoreReadSession::find_entry_sql_probes);
                    durable_ancestor_sql_probes = durable_ancestor_sql_probes
                        .saturating_add(probes_after.saturating_sub(probes_before));
                    if stream_failed {
                        break;
                    }
                }
                durable_ancestor_cache_hits =
                    durable_ancestor_cache_hits.saturating_add(ancestor_cache.hits);
                durable_ancestor_cache_misses =
                    durable_ancestor_cache_misses.saturating_add(ancestor_cache.misses);
            }

            if is_cancelled() || accumulator.is_cancelled() {
                result.status = IndexedSearchStatus::Cancelled;
                self.counters
                    .cancelled_searches
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(t) = timings.as_deref_mut() {
                    t.cancelled = true;
                }
                finish_total(timings);
                return result;
            }

            if let Some(ref hook) = context.phase_hook {
                hook(SearchPhase::GenerationValidation);
            }
            {
                let wait_start = Instant::now();
                let s = self.state.lock();
                lock_wait_ms += wait_start.elapsed().as_secs_f64() * 1000.0;
                let hold_start = Instant::now();
                if !is_context_current_locked(&s, &context, true) {
                    stale = true;
                    relevant_invalidations += 1;
                }
                max_lock_hold_ms =
                    max_lock_hold_ms.max(hold_start.elapsed().as_secs_f64() * 1000.0);
            }

            if stale {
                generation_restarts += 1;
                self.counters
                    .generation_restarts
                    .fetch_add(1, Ordering::Relaxed);
                if restart == K_MAX_GENERATION_RESTARTS {
                    durable_fallback_needed = true;
                    break;
                }
                continue;
            }
            if stream_failed {
                self.counters
                    .reader_failures
                    .fetch_add(1, Ordering::Relaxed);
                unavailable = true;
                break;
            }

            if projection_only {
                search_response.cancelled = false;
            } else {
                search_response = accumulator.finish();
            }
            completed = true;
            if let Some(t) = timings.as_deref_mut() {
                t.search_generation = context.query_visible_epoch;
                t.query_visible_epoch = context.query_visible_epoch;
                t.dependency_set_epoch = context.dependency_set_epoch;
                t.relevant_invalidations = relevant_invalidations;
                t.generation_restarts = generation_restarts;
                t.projection_traversal_ms = search_start.elapsed().as_secs_f64() * 1000.0;
            }
            break;
        }

        // --- Durable Fallback on Churn Exhaustion ---
        if durable_fallback_needed && !unavailable && !completed {
            durable_fallback_used = true;
            self.counters
                .durable_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            let fallback_start = Instant::now();

            for _attempt in 0..=K_MAX_DURABLE_FALLBACK_CONFIGURATION_RETRIES {
                if is_cancelled() {
                    result.status = IndexedSearchStatus::Cancelled;
                    self.counters
                        .cancelled_searches
                        .fetch_add(1, Ordering::Relaxed);
                    if let Some(t) = timings.as_deref_mut() {
                        t.cancelled = true;
                        t.durable_fallback_used = durable_fallback_used;
                        t.durable_fallback_attempts = durable_fallback_attempts;
                        t.durable_fallback_rows_streamed = durable_fallback_rows_streamed;
                    }
                    finish_total(timings);
                    return result;
                }

                let Some(mut context) = capture_context(
                    false,
                    timings.as_deref_mut(),
                    &mut lock_wait_ms,
                    &mut max_lock_hold_ms,
                    &mut unavailable,
                    &mut searched_cold_volumes,
                ) else {
                    break;
                };
                durable_fallback_attempts += 1;
                if let Some(ref hook) = context.phase_hook {
                    hook(SearchPhase::DurableFallback);
                }
                let _durable_reader_lease = CounterLease::new(
                    &self.counters.active_durable_readers,
                    &self.counters.peak_durable_readers,
                );

                let mut stream_failed = false;
                let mut attempt_rows_streamed = 0usize;
                let search_start = Instant::now();
                let diag_opt = if detailed_diagnostics || projection_only {
                    Some(&mut search_diagnostics)
                } else {
                    None
                };
                let mut accumulator =
                    SearchAccumulator::new(&search_request, Some(&is_cancelled), diag_opt);

                let mut fallback_ancestor_cache = DurableAncestorCache::new();
                let mut fallback_batch: Vec<EntryRecord> =
                    Vec::with_capacity(K_COLD_SEARCH_BATCH_ROWS);
                for &vol_id in &context.searchable_volumes {
                    if is_cancelled() || accumulator.is_cancelled() {
                        break;
                    }
                    let Some(prefix_str) = context.prefix_strings.get(&vol_id).cloned() else {
                        stream_failed = true;
                        break;
                    };
                    if context.reader.is_none() {
                        stream_failed = true;
                        break;
                    }
                    cold_volumes_searched += 1;
                    let durable_prefilter = if context.force_canonical_cold_scan {
                        None
                    } else {
                        cold_name_prefilter_needle(&search_request.query)
                    };
                    let probes_before = context
                        .reader
                        .as_ref()
                        .map_or(0, StoreReadSession::find_entry_sql_probes);
                    let stream_open_start = Instant::now();
                    let Some(mut cursor) = context
                        .reader
                        .as_mut()
                        .expect("checked")
                        .open_entry_batch_cursor(vol_id, durable_prefilter.as_deref())
                    else {
                        store_stream_ms += stream_open_start.elapsed().as_secs_f64() * 1000.0;
                        if !is_cancelled() {
                            stream_failed = true;
                        }
                        break;
                    };
                    store_stream_ms += stream_open_start.elapsed().as_secs_f64() * 1000.0;

                    let durable_use_view = search_request.query.view_compatible;
                    let durable_folder_needed = (search_request.scope
                        != SearchScope::AllIndexedLocations)
                        || search_request.query.requires_folder
                        || search_request.candidate_filter_requires_folder;

                    while !cursor.is_done() {
                        if is_cancelled() || accumulator.is_cancelled() || stream_failed {
                            break;
                        }
                        let batch_start = Instant::now();
                        let batch_ok = context
                            .reader
                            .as_mut()
                            .expect("checked")
                            .next_entry_batch_into(
                                &mut cursor,
                                K_COLD_SEARCH_BATCH_ROWS,
                                &mut fallback_batch,
                            );
                        store_stream_ms += batch_start.elapsed().as_secs_f64() * 1000.0;
                        if !batch_ok {
                            if !is_cancelled() {
                                stream_failed = true;
                            }
                            break;
                        }
                        if fallback_batch.is_empty() {
                            break;
                        }

                        attempt_rows_streamed += fallback_batch.len();
                        cold_rows_examined += fallback_batch.len();
                        if fallback_batch.len() > peak_cold_live_records {
                            peak_cold_live_records = fallback_batch.len();
                        }
                        let batch_name_bytes: usize =
                            fallback_batch.iter().map(|r| r.name.len() * 2).sum();
                        if batch_name_bytes > peak_cold_live_name_bytes {
                            peak_cold_live_name_bytes = batch_name_bytes;
                        }

                        if !projection_only {
                            let reader_cell = std::cell::RefCell::new(context.reader.take());
                            let cache_cell = std::cell::RefCell::new(&mut fallback_ancestor_cache);
                            let failed_cell = std::cell::Cell::new(stream_failed);
                            for rec in fallback_batch.drain(..) {
                                if is_cancelled() || accumulator.is_cancelled() || failed_cell.get()
                                {
                                    break;
                                }
                                let rec_id = rec.id;
                                let rec_parent_id = rec.parent_id;
                                if rec_parent_id == rec_id {
                                    continue; // Drives are not search results.
                                }
                                if durable_use_view {
                                    if rec.name.is_empty() {
                                        continue;
                                    }
                                    let name_is_ascii = rec.name.iter().all(|&u| u <= 0x7f);
                                    let view = CandidateView {
                                        name: &rec.name,
                                        folder: "",
                                        size_bytes: rec.size_bytes,
                                        modified_time: rec.last_modified_time,
                                        is_directory: (rec.attributes & K_FILE_ATTRIBUTE_DIRECTORY)
                                            != 0,
                                        created_time: rec.creation_time,
                                        volume_id: vol_id.0,
                                        id: rec_id.low,
                                        parent_id: rec_parent_id.low,
                                        persistent_indexed: true,
                                        name_ascii_lower: false,
                                        allocated_size_bytes: rec.allocated_size_bytes,
                                        allocated_size_known: rec.allocated_size_known,
                                        name_is_ascii,
                                        is_hidden: (rec.attributes & K_FILE_ATTRIBUTE_HIDDEN) != 0,
                                    };
                                    let accepted = if durable_folder_needed {
                                        search_request
                                            .query
                                            .matches_view_without_folder(&view, None)
                                    } else {
                                        search_request.query.matches_view(&view, None)
                                    };
                                    if !accepted {
                                        continue;
                                    }
                                    if !durable_folder_needed && !accumulator.admit_view(&view) {
                                        continue;
                                    }
                                    let cand = make_durable_candidate(&rec, vol_id, &prefix_str);
                                    if cand.name.is_empty() {
                                        continue;
                                    }
                                    candidate_name_copies += 1;
                                    let materialize = |cand: &mut Candidate| -> bool {
                                        let mut reader_ref = reader_cell.borrow_mut();
                                        let mut cache_ref = cache_cell.borrow_mut();
                                        let reader = reader_ref.as_mut();
                                        let ok = reader.is_some_and(|r| {
                                            materialize_candidate_folder_durable_known_parent(
                                                r,
                                                &mut cache_ref,
                                                &context.prefix_strings,
                                                rec_id,
                                                rec_parent_id,
                                                cand,
                                                &is_cancelled,
                                            )
                                        });
                                        if !ok {
                                            if reader_ref.as_ref().is_none_or(|r| r.failed()) {
                                                failed_cell.set(true);
                                            }
                                            return false;
                                        }
                                        if context.rule_filter_active
                                            && !candidate_included_by_rules(&context.rules, cand)
                                        {
                                            return false;
                                        }
                                        true
                                    };
                                    let cont = if !durable_folder_needed {
                                        accumulator.add_view_matched(cand, Some(&materialize))
                                    } else {
                                        accumulator.add(cand, Some(&materialize))
                                    };
                                    if !cont {
                                        break;
                                    }
                                    candidate_objects_materialized += 1;
                                } else {
                                    let cand = make_durable_candidate(&rec, vol_id, &prefix_str);
                                    if cand.name.is_empty() {
                                        continue;
                                    }
                                    candidate_name_copies += 1;
                                    let materialize = |cand: &mut Candidate| -> bool {
                                        let mut reader_ref = reader_cell.borrow_mut();
                                        let mut cache_ref = cache_cell.borrow_mut();
                                        let reader = reader_ref.as_mut();
                                        let ok = reader.is_some_and(|r| {
                                            materialize_candidate_folder_durable_known_parent(
                                                r,
                                                &mut cache_ref,
                                                &context.prefix_strings,
                                                rec_id,
                                                rec_parent_id,
                                                cand,
                                                &is_cancelled,
                                            )
                                        });
                                        if !ok {
                                            if reader_ref.as_ref().is_none_or(|r| r.failed()) {
                                                failed_cell.set(true);
                                            }
                                            return false;
                                        }
                                        if context.rule_filter_active
                                            && !candidate_included_by_rules(&context.rules, cand)
                                        {
                                            return false;
                                        }
                                        true
                                    };
                                    if !accumulator.add(cand, Some(&materialize)) {
                                        break;
                                    }
                                    candidate_objects_materialized += 1;
                                }
                            }
                            fallback_batch.clear();
                            context.reader = reader_cell.into_inner();
                            stream_failed = failed_cell.get();
                        } else {
                            fallback_batch.clear();
                        }
                    }

                    let probes_after = context
                        .reader
                        .as_ref()
                        .map_or(probes_before, StoreReadSession::find_entry_sql_probes);
                    durable_ancestor_sql_probes = durable_ancestor_sql_probes
                        .saturating_add(probes_after.saturating_sub(probes_before));
                    if stream_failed {
                        break;
                    }
                }
                durable_ancestor_cache_hits =
                    durable_ancestor_cache_hits.saturating_add(fallback_ancestor_cache.hits);
                durable_ancestor_cache_misses =
                    durable_ancestor_cache_misses.saturating_add(fallback_ancestor_cache.misses);

                durable_fallback_rows_streamed += attempt_rows_streamed;
                self.counters
                    .durable_fallback_rows_streamed
                    .fetch_add(attempt_rows_streamed as u64, Ordering::Relaxed);

                if is_cancelled() || accumulator.is_cancelled() {
                    result.status = IndexedSearchStatus::Cancelled;
                    self.counters
                        .cancelled_searches
                        .fetch_add(1, Ordering::Relaxed);
                    if let Some(t) = timings.as_deref_mut() {
                        t.cancelled = true;
                    }
                    finish_total(timings);
                    return result;
                }
                if stream_failed || context.reader.as_ref().is_none_or(|r| r.failed()) {
                    self.counters
                        .reader_failures
                        .fetch_add(1, Ordering::Relaxed);
                    unavailable = true;
                    break;
                }

                let config_current = {
                    let wait_start = Instant::now();
                    let s = self.state.lock();
                    lock_wait_ms += wait_start.elapsed().as_secs_f64() * 1000.0;
                    let hold_start = Instant::now();
                    let ok = is_context_current_locked(&s, &context, false);
                    max_lock_hold_ms =
                        max_lock_hold_ms.max(hold_start.elapsed().as_secs_f64() * 1000.0);
                    ok
                };
                if !config_current {
                    relevant_invalidations += 1;
                    continue;
                }

                if projection_only {
                    search_response.cancelled = false;
                } else {
                    search_response = accumulator.finish();
                }
                completed = true;
                durable_fallback_succeeded = true;
                self.counters
                    .successful_durable_fallbacks
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(t) = timings.as_deref_mut() {
                    t.search_generation = context.query_visible_epoch;
                    t.query_visible_epoch = context.query_visible_epoch;
                    t.dependency_set_epoch = context.dependency_set_epoch;
                    t.projection_traversal_ms = search_start.elapsed().as_secs_f64() * 1000.0;
                }
                break;
            }

            if !durable_fallback_succeeded && !is_cancelled() {
                self.counters
                    .failed_durable_fallbacks
                    .fetch_add(1, Ordering::Relaxed);
                unavailable = true;
            }
            if let Some(t) = timings.as_deref_mut() {
                t.durable_fallback_used = durable_fallback_used;
                t.durable_fallback_attempts = durable_fallback_attempts;
                t.durable_fallback_rows_streamed = durable_fallback_rows_streamed;
                t.durable_fallback_succeeded = durable_fallback_succeeded;
                t.projection_traversal_ms = fallback_start.elapsed().as_secs_f64() * 1000.0;
            }
        }

        if unavailable || !completed {
            self.counters
                .unavailable_searches
                .fetch_add(1, Ordering::Relaxed);
            result.status = IndexedSearchStatus::Unavailable;
            finish_total(timings);
            return result;
        }
        if is_cancelled() || search_response.cancelled {
            result.status = IndexedSearchStatus::Cancelled;
            self.counters
                .cancelled_searches
                .fetch_add(1, Ordering::Relaxed);
            if let Some(t) = timings.as_deref_mut() {
                t.cancelled = true;
            }
            finish_total(timings);
            return result;
        }

        if let Some(t) = timings.as_deref_mut() {
            t.relevant_invalidations = relevant_invalidations;
            t.durable_fallback_used = durable_fallback_used;
            t.durable_fallback_attempts = durable_fallback_attempts;
            t.durable_fallback_rows_streamed = durable_fallback_rows_streamed;
            t.durable_fallback_succeeded = durable_fallback_succeeded;
            t.state_lock_wait_ms = lock_wait_ms;
            t.max_state_lock_hold_ms = max_lock_hold_ms;
            t.candidate_count = projection_rows_examined + cold_rows_examined;
            t.projection_entries_visited = projection_entries_visited;
            t.projection_rows_examined = projection_rows_examined;
            t.name_pool_lookups = name_pool_lookups;
            t.empty_names_rejected = empty_names_rejected;
            t.name_views_constructed = name_views_constructed;
            t.hot_rows_examined = projection_rows_examined;
            t.cold_rows_examined = cold_rows_examined;
            t.cold_volumes_searched = cold_volumes_searched;
            t.cold_search_used = searched_cold_volumes;
            t.store_stream_ms = store_stream_ms;
            t.candidate_objects_materialized = candidate_objects_materialized;
            t.candidate_name_copies = candidate_name_copies;
            t.hot_lightweight_rows_captured = hot_lightweight_rows_captured;
            t.hot_rows_rejected_before_materialization = hot_rows_rejected_before_mat;
            t.view_path_fallback_rows = view_path_fallback_rows;
            t.lightweight_capture_ms = lightweight_capture_ms;
            t.view_matching_ms = view_matching_ms;
            t.survivor_materialization_ms = survivor_materialization_ms;
            t.view_path_used = view_path_used;
            t.candidates_visited = search_response.candidates_visited;
            t.result_count = search_response.results.len();
            t.truncated = search_response.truncated;
            t.peak_cold_live_records = peak_cold_live_records;
            t.peak_cold_live_name_bytes = peak_cold_live_name_bytes;
            t.durable_ancestor_sql_probes = durable_ancestor_sql_probes;
            t.durable_ancestor_cache_hits = durable_ancestor_cache_hits;
            t.durable_ancestor_cache_misses = durable_ancestor_cache_misses;
        }

        result.status = IndexedSearchStatus::Completed;
        result.truncated = search_response.truncated;
        let response_start = timings.as_ref().map(|_| Instant::now());
        result.candidates.reserve(search_response.results.len());
        for matched in search_response.results {
            if is_cancelled() {
                result.status = IndexedSearchStatus::Cancelled;
                result.candidates.clear();
                self.counters
                    .cancelled_searches
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(t) = timings.as_deref_mut() {
                    t.cancelled = true;
                }
                finish_total(timings);
                return result;
            }
            result
                .candidates
                .push(to_indexed_candidate(matched.candidate));
        }
        if is_cancelled() {
            result.status = IndexedSearchStatus::Cancelled;
            result.candidates.clear();
            self.counters
                .cancelled_searches
                .fetch_add(1, Ordering::Relaxed);
            if let Some(t) = timings.as_deref_mut() {
                t.cancelled = true;
            }
            finish_total(timings);
            return result;
        }

        self.counters
            .completed_searches
            .fetch_add(1, Ordering::Relaxed);
        if let (Some(t), Some(rs)) = (timings.as_deref_mut(), response_start) {
            t.response_materialization_ms = rs.elapsed().as_secs_f64() * 1000.0;
        }
        finish_total(timings);
        result
    }
}

fn build_search_request(
    request: &IndexedSearchRequest,
    query_str: &str,
    scope_path: String,
) -> SearchRequest {
    SearchRequest {
        query: parse_query(query_str, FilterRegistry::with_defaults()),
        scope: SearchScope::from_u8(request.scope).unwrap_or(SearchScope::AllIndexedLocations),
        scope_path,
        sort_field: SortField::from_u8(request.sort_field).unwrap_or(SortField::Relevance),
        descending: request.descending,
        chunk_size: K_HOT_CANDIDATE_CHUNK_ROWS,
        max_results: (request.max_results as usize).min(K_MAX_INDEXED_SEARCH_RESULT_COUNT as usize),
        persistent_only: true,
        candidate_filter: None,
        candidate_filter_requires_folder: false,
    }
}

fn to_indexed_candidate(c: Candidate) -> IndexedSearchCandidate {
    IndexedSearchCandidate {
        name: c.name.encode_utf16().collect(),
        folder: c.folder.encode_utf16().collect(),
        size_bytes: c.size_bytes,
        modified_time: c.modified_time,
        is_directory: c.is_directory,
        created_time: c.created_time,
        volume_id: c.volume_id,
        id: c.id,
        parent_id: c.parent_id,
        persistent_indexed: c.persistent_indexed,
        allocated_size_bytes: c.allocated_size_bytes,
        allocated_size_known: c.allocated_size_known,
    }
}

/// The records of `index` the current rules keep out of searches.
fn excluded_records_locked(s: &PipelineState, index: &CompactSearchIndex) -> Arc<[Range<u32>]> {
    excluded_records(index, |volume_id| s.volume_rules.get(&volume_id)).into()
}

/// A compact index, the records its rules exclude, and the changes since it was built.
type CapturedOverlay = (
    Arc<CompactSearchIndex>,
    Arc<[Range<u32>]>,
    Arc<ResolvedOverlay>,
);

/// `true` when `index` holds exactly the volumes the read plane would search, under the same
/// drive letters.
fn compact_volumes_are_current_locked(s: &PipelineState, index: &CompactSearchIndex) -> bool {
    let mut searchable = 0usize;
    for meta in s.store.get_all_volumes_without_entry_counts() {
        if !meta.available {
            continue;
        }
        let prefix = match s.volume_rules.get(&meta.row_id) {
            Some(rule) if !rule.enabled => continue,
            Some(rule) => Some(normalize_volume_prefix_u16(&rule.key)).filter(|p| !p.is_empty()),
            None => None,
        }
        .or_else(|| s.cached_volume_prefixes.get(&meta.row_id).cloned())
        .map(|p| String::from_utf16_lossy(&p))
        .unwrap_or_default();
        if prefix.is_empty() {
            continue;
        }
        if !index
            .volumes
            .iter()
            .any(|v| v.row_id == meta.row_id && v.available && v.prefix == prefix)
        {
            return false;
        }
        searchable += 1;
    }
    searchable == index.volumes.iter().filter(|v| v.available).count()
}

/// Rows of one pinned store snapshot, in the form the read plane searches them.
struct SnapshotRows<'a> {
    reader: &'a mut StoreReadSession,
    ancestors: DurableAncestorCache,
    prefixes: &'a HashMap<VolumeRowId, String>,
    is_cancelled: &'a dyn Fn() -> bool,
}

impl OverlayRows for SnapshotRows<'_> {
    fn find(&mut self, (volume_id, id): EntryIdentity) -> Result<Option<EntryRecord>, ()> {
        let row = self.reader.find_entry(volume_id, id);
        if self.reader.failed() || (self.is_cancelled)() {
            return Err(());
        }
        Ok(row)
    }

    fn candidate(
        &mut self,
        (volume_id, id): EntryIdentity,
        row: &EntryRecord,
    ) -> Result<Option<Candidate>, ()> {
        let Some(prefix) = self
            .prefixes
            .get(&volume_id)
            .filter(|_| row.parent_id != id)
        else {
            return Ok(None);
        };
        let mut candidate = make_durable_candidate(row, volume_id, prefix);
        if candidate.name.is_empty() {
            return Ok(None);
        }
        let has_path = materialize_candidate_folder_durable_known_parent(
            self.reader,
            &mut self.ancestors,
            self.prefixes,
            id,
            row.parent_id,
            &mut candidate,
            self.is_cancelled,
        );
        if self.reader.failed() || (self.is_cancelled)() {
            return Err(());
        }
        Ok(has_path.then_some(candidate))
    }
}

struct CounterLease<'a> {
    active: &'a AtomicUsize,
}

impl<'a> CounterLease<'a> {
    fn new(active: &'a AtomicUsize, peak: &AtomicUsize) -> Self {
        let cur = active.fetch_add(1, Ordering::Relaxed) + 1;
        let mut observed = peak.load(Ordering::Relaxed);
        while observed < cur
            && peak
                .compare_exchange_weak(observed, cur, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            observed = peak.load(Ordering::Relaxed);
        }
        Self { active }
    }
}

impl Drop for CounterLease<'_> {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

struct LightweightHotRow {
    volume_row_id: VolumeRowId,
    frn: FileId,
    parent_frn: FileId,
    size_bytes: u64,
    modified_time: u64,
    created_time: u64,
    allocated_size_bytes: u64,
    is_directory: bool,
    is_hidden: bool,
    allocated_size_known: bool,
    name_offset: usize,
    name_length: usize,
    name_is_ascii: bool,
}

struct SubtreeRootMatch {
    frn: FileId,
    canonical_path: Vec<u16>,
    is_volume_root: bool,
}

fn make_read_session_options(
    s: &PipelineState,
    probe: Option<Arc<dyn Fn(bool, usize) + Send + Sync>>,
) -> StoreReadSessionOptions {
    let fault_injector = s.read_session_fault_injector.as_ref().map(|arc_fn| {
        let cloned = Arc::clone(arc_fn);
        Box::new(move |pt| cloned(pt)) as ff_indexstore::read_session::ReadSessionFaultInjector
    });
    let candidate_planner_probe =
        probe.map(|arc_fn| Box::new(move |used, hits| arc_fn(used, hits)) as CandidatePlannerProbe);
    StoreReadSessionOptions {
        fault_injector,
        candidate_planner_probe,
        low_memory_mode: false,
    }
}

fn advance_query_visible_epoch_locked(
    s: &mut PipelineState,
    counters: &PipelineCounters,
    volume_id: VolumeRowId,
    reason: QueryMutationReason,
    dependency_set_changed: bool,
) {
    let next_epoch = counters.query_visible_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    if volume_id != VolumeRowId(0) {
        s.volume_data_epochs.insert(volume_id, next_epoch);
        if matches!(
            reason,
            QueryMutationReason::VolumeConfiguration
                | QueryMutationReason::VolumeVisibility
                | QueryMutationReason::Forget
        ) {
            s.volume_configuration_epochs.insert(volume_id, next_epoch);
        }
    }
    if dependency_set_changed || reason == QueryMutationReason::Forget {
        counters.dependency_set_epoch.fetch_add(1, Ordering::AcqRel);
        if reason != QueryMutationReason::ProjectionResidency {
            counters
                .durable_configuration_set_epoch
                .fetch_add(1, Ordering::AcqRel);
        }
    }
    counters
        .query_visible_invalidations
        .fetch_add(1, Ordering::Relaxed);
}

fn advance_residency_epochs_for_structural_change_locked(
    s: &mut PipelineState,
    counters: &PipelineCounters,
) {
    let vol_ids: Vec<VolumeRowId> = s.volume_data_epochs.keys().copied().collect();
    for vol_id in vol_ids {
        advance_query_visible_epoch_locked(
            s,
            counters,
            vol_id,
            QueryMutationReason::ProjectionResidency,
            false,
        );
    }
    advance_query_visible_epoch_locked(
        s,
        counters,
        VolumeRowId(0),
        QueryMutationReason::ProjectionResidency,
        true,
    );
}

fn record_metadata_only_update(counters: &PipelineCounters) {
    counters
        .metadata_only_updates
        .fetch_add(1, Ordering::Relaxed);
    counters
        .metadata_only_invalidations_avoided
        .fetch_add(1, Ordering::Relaxed);
}

fn note_bulk_insert_for_planner_stats_locked(s: &mut PipelineState, record_count: usize) {
    if record_count == 0 {
        return;
    }
    s.records_since_analyze = s.records_since_analyze.saturating_add(record_count as u64);
}

fn maybe_report_projection_memory_pressure_locked(s: &mut PipelineState) {
    let pressure = s.projection.is_memory_pressure_high();
    if pressure && !s.projection_memory_warning_issued {
        let ev = DiagnosticEvent::new(
            DiagnosticCategory::IndexingError,
            DiagnosticCode::ProjectionMemoryPressure,
            "",
            "",
            "projection-memory-pressure",
            K_ERROR_NOT_ENOUGH_MEMORY,
            s.projection.estimated_memory_bytes() as u64,
        );
        let _ = append_diagnostic(&ev, DiagnosticFormat::Text);
        s.projection_memory_warning_issued = true;
    } else if !pressure {
        s.projection_memory_warning_issued = false;
    }
}

/// Unregisters a pass and stops its spill work. The caller must drop the result after releasing the
/// pipeline lock, because that may unlink scratch files.
#[must_use]
fn retire_reconciliation_pass(
    s: &mut PipelineState,
    id: VolumeRowId,
) -> Option<ReconciliationPassState> {
    let mut pass = s.reconciliation_seen.remove(&id)?;
    pass.abandon();
    Some(pass)
}

fn degrade_volume_cold_locked(
    s: &mut PipelineState,
    counters: &PipelineCounters,
    volume_id: VolumeRowId,
    has_changes: bool,
    has_rules: bool,
) -> bool {
    s.projection.mark_volume_cold(volume_id);
    let recon_active = if let Some(rec) = s.reconciliation_seen.get_mut(&volume_id) {
        rec.abandon();
        true
    } else {
        false
    };
    advance_residency_epochs_for_structural_change_locked(s, counters);
    if has_changes {
        advance_query_visible_epoch_locked(
            s,
            counters,
            volume_id,
            QueryMutationReason::EntryMutation,
            false,
        );
    }
    maybe_report_projection_memory_pressure_locked(s);
    !(recon_active || has_rules)
}

/// Asks for a full scan of a volume. The need for it stays until one is complete, also over a
/// restart.
fn request_rescan_locked(s: &mut PipelineState, volume_id: VolumeRowId) {
    s.rescan_requests.insert(volume_id);
    let _ = s.store.set_scanned_rules(volume_id, K_MIXED_RULES);
}

fn remember_left_out_folder(
    folders: &mut HashSet<(VolumeRowId, FileId)>,
    folder: (VolumeRowId, FileId),
) {
    if folders.len() >= K_MAX_LEFT_OUT_FOLDERS {
        folders.clear();
    }
    folders.insert(folder);
}

/// Whether the rules include a folder at the place that the store has for it. Works without the
/// projection, which may not be loaded, and says no if the way to the drive's root is not stored.
fn is_stored_folder_included(s: &PipelineState, volume_id: VolumeRowId, folder: FileId) -> bool {
    let Some(rules) = s.compiled_volume_rules.get(&volume_id) else {
        return false;
    };
    let mut names: Vec<Vec<u16>> = Vec::new();
    let mut id = folder;
    loop {
        let Some(entry) = s.store.find_entry(volume_id, id) else {
            return false;
        };
        if entry.parent_id == id {
            break;
        }
        if names.len() >= 4096 {
            return false;
        }
        names.push(entry.name);
        id = entry.parent_id;
    }
    names.reverse();
    let mut path = rules.prefix_u16.clone();
    path.extend(names.join(&(b'\\' as u16)));
    rules.eval_path(&path).0
}

#[cfg(test)]
fn is_entry_included_with(
    projection: &Projection,
    setting: Option<&VolumeSetting>,
    volume_id: VolumeRowId,
    frn: FileId,
) -> bool {
    let Some(setting) = setting else {
        return true;
    };
    if setting.rules.is_empty() {
        return setting.enabled;
    }
    let path_res = projection.reconstruct_path(volume_id, frn);
    if !path_res.reached_root {
        return true;
    }
    let mut prefix = setting.key.clone();
    let canonical = if !prefix.is_empty() {
        if !prefix.ends_with('\\') {
            prefix.push('\\');
        }
        let stripped = strip_volume_root_name(projection, volume_id, frn, path_res.path, &|| false);
        format!("{prefix}{}", String::from_utf16_lossy(&stripped))
    } else {
        String::from_utf16_lossy(&path_res.path)
    };
    is_path_included(setting, &canonical)
}

fn find_volume_root_frn_locked(s: &mut PipelineState, volume_id: VolumeRowId) -> Option<FileId> {
    if let Some(&cached) = s.cached_volume_root_frns.get(&volume_id) {
        if let Some(entry) = s.projection.find(volume_id, cached)
            && entry.parent_frn == entry.frn
        {
            return Some(cached);
        }
        s.cached_volume_root_frns.remove(&volume_id);
    }

    for candidate_low in [5u64, 0x0005_0000_0000_0005u64] {
        let cand = FileId::from_ntfs(candidate_low);
        if let Some(entry) = s.projection.find(volume_id, cand)
            && entry.parent_frn == entry.frn
        {
            s.cached_volume_root_frns.insert(volume_id, cand);
            return Some(cand);
        }
    }

    let found = std::cell::Cell::new(None);
    s.projection.for_each_entry_until(
        |key, entry| {
            if key.volume_row_id == volume_id && entry.parent_frn == entry.frn {
                found.set(Some(entry.frn));
            }
        },
        || found.get().is_some(),
    );
    if let Some(f) = found.get() {
        s.cached_volume_root_frns.insert(volume_id, f);
    }
    found.get()
}

fn find_subtree_root_locked(
    s: &mut PipelineState,
    volume_id: VolumeRowId,
    volume_prefix: &[u16],
    scope_path: &[u16],
) -> Option<SubtreeRootMatch> {
    if volume_prefix.len() < 2 || volume_prefix[1] != b':' as u16 || scope_path.is_empty() {
        return None;
    }
    let mut normalized: Vec<u16> = scope_path
        .iter()
        .map(|&ch| if ch == b'/' as u16 { b'\\' as u16 } else { ch })
        .collect();
    if normalized.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]) {
        normalized.drain(0..4);
    }
    if normalized.len() < 2 || normalized[1] != b':' as u16 {
        return None;
    }
    let target_drive = crate::win32_util::uppercase_ascii_u16(volume_prefix[0]);
    if crate::win32_util::uppercase_ascii_u16(normalized[0]) != target_drive {
        return None;
    }
    while normalized.len() > 3 && normalized.last().copied() == Some(b'\\' as u16) {
        normalized.pop();
    }

    let root_frn = find_volume_root_frn_locked(s, volume_id)?;
    let canonical_prefix = vec![target_drive, b':' as u16];

    let mut pos = 2usize;
    while pos < normalized.len() && normalized[pos] == b'\\' as u16 {
        pos += 1;
    }
    if pos >= normalized.len() {
        let mut root_path = canonical_prefix;
        root_path.push(b'\\' as u16);
        return Some(SubtreeRootMatch {
            frn: root_frn,
            canonical_path: root_path,
            is_volume_root: true,
        });
    }

    let mut current_frn = root_frn;
    let mut canonical_path = canonical_prefix;
    while pos < normalized.len() {
        let sep = normalized[pos..]
            .iter()
            .position(|&ch| ch == b'\\' as u16)
            .map(|rel| pos + rel);
        let end = sep.unwrap_or(normalized.len());
        let segment = &normalized[pos..end];
        if !segment.is_empty() {
            let mut matched_child = None;
            for &child_slot in s.projection.child_indices(volume_id, current_frn) {
                let child = s.projection.entry_at(child_slot);
                if child.frn == current_frn || (child.attributes & K_FILE_ATTRIBUTE_DIRECTORY) == 0
                {
                    continue;
                }
                let child_name = s.projection.names().get(child.name_id);
                if child_name.len() == segment.len()
                    && compare_ordinal_u16(child_name, segment) == std::cmp::Ordering::Equal
                {
                    matched_child = Some((child.frn, child_name.to_vec()));
                    break;
                }
            }
            let (next_frn, child_name) = matched_child?;
            current_frn = next_frn;
            canonical_path.push(b'\\' as u16);
            canonical_path.extend_from_slice(&child_name);
        }
        let Some(s_pos) = sep else {
            break;
        };
        pos = s_pos + 1;
        while pos < normalized.len() && normalized[pos] == b'\\' as u16 {
            pos += 1;
        }
    }

    Some(SubtreeRootMatch {
        frn: current_frn,
        canonical_path,
        is_volume_root: false,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EngineArtifactKind {
    DataOrCache,
    Log,
}

fn normalize_windows_dir_u16(path: &Path) -> Option<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    if raw.is_empty() {
        return None;
    }
    for ch in &mut raw {
        if *ch == b'/' as u16 {
            *ch = b'\\' as u16;
        }
    }
    // Strip Win32 extended-length prefix `\\?\` when present.
    if raw.len() >= 4
        && raw[0] == b'\\' as u16
        && raw[1] == b'\\' as u16
        && raw[2] == b'?' as u16
        && raw[3] == b'\\' as u16
    {
        raw.drain(0..4);
    }
    while raw.last() == Some(&(b'\\' as u16)) {
        raw.pop();
    }
    if raw.is_empty() {
        return None;
    }
    for ch in &mut raw {
        if *ch >= b'A' as u16 && *ch <= b'Z' as u16 {
            *ch += 32;
        }
    }
    Some(raw)
}

fn push_unique_managed_dir(dirs: &mut Vec<Vec<u16>>, path: &Path) {
    if let Some(norm) = normalize_windows_dir_u16(path)
        && !dirs.iter().any(|d| d == &norm)
    {
        dirs.push(norm);
    }
}

fn resolve_reconciliation_spill_dir(db_path_utf8: &str) -> PathBuf {
    let is_memory = db_path_utf8.is_empty()
        || db_path_utf8 == ":memory:"
        || db_path_utf8.starts_with("file::memory:");
    if !is_memory
        && let Some(parent) = Path::new(db_path_utf8).parent()
        && !parent.as_os_str().is_empty()
        && parent.is_dir()
    {
        return parent.to_path_buf();
    }
    std::env::temp_dir()
}

fn register_default_managed_artifact_dirs_locked(s: &mut PipelineState, db_path_utf8: &str) {
    let is_memory = db_path_utf8.is_empty()
        || db_path_utf8 == ":memory:"
        || db_path_utf8.starts_with("file::memory:");
    if !is_memory {
        let db_path = Path::new(db_path_utf8);
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            push_unique_managed_dir(&mut s.managed_artifact_data_dirs, parent);
            push_unique_managed_dir(&mut s.managed_artifact_log_dirs, &parent.join("logs"));
        }
    }
    if let Some(log_path_str) = ff_protocol::diagnostics::diagnostic_log_path()
        && let Some(log_parent) = Path::new(&log_path_str).parent()
        && !log_parent.as_os_str().is_empty()
    {
        push_unique_managed_dir(&mut s.managed_artifact_log_dirs, log_parent);
    }
}

/// Classifies internal FastFiles engine database, cache, and log filenames so self-induced
/// NTFS USN events inside proven managed engine directories do not trigger an infinite
/// compact-index rebuild loop.
fn classify_internal_engine_artifact_name_u16(name: &[u16]) -> Option<EngineArtifactKind> {
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    let mut lower = [0u8; 64];
    for (i, &u) in name.iter().enumerate() {
        if u > 0x7f {
            return None;
        }
        lower[i] = (u as u8).to_ascii_lowercase();
    }
    let slice = &lower[..name.len()];
    if matches!(
        slice,
        b"fastfiles.db"
            | b"fastfiles.db-wal"
            | b"fastfiles.db-shm"
            | b"fastfiles.db-journal"
            | b"fastfiles.ffidx"
    ) || slice.starts_with(b"fastfiles.ffidx.tmp")
        || slice.starts_with(b"fastfiles.recon.")
    {
        Some(EngineArtifactKind::DataOrCache)
    } else if matches!(
        slice,
        b"diagnostics.log" | b"diagnostics.log.1" | b"diagnostics.log.rotlock"
    ) {
        Some(EngineArtifactKind::Log)
    } else {
        None
    }
}

fn is_ascii_alpha_u16(ch: u16) -> bool {
    (b'A' as u16..=b'Z' as u16).contains(&ch) || (b'a' as u16..=b'z' as u16).contains(&ch)
}

fn is_drive_prefix_u16(seg: &[u16]) -> bool {
    seg.len() >= 2 && is_ascii_alpha_u16(seg[0]) && seg[1] == b':' as u16
}

fn resolve_volume_drive_prefix_lower_u16(
    s: &PipelineState,
    volume_id: VolumeRowId,
    root_name: &[u16],
) -> Option<[u16; 2]> {
    if is_drive_prefix_u16(root_name) {
        let mut letter = root_name[0];
        if letter >= b'A' as u16 && letter <= b'Z' as u16 {
            letter += 32;
        }
        return Some([letter, b':' as u16]);
    }
    if let Some(prefix) = s.cached_volume_prefixes.get(&volume_id)
        && is_drive_prefix_u16(prefix)
    {
        let mut letter = prefix[0];
        if letter >= b'A' as u16 && letter <= b'Z' as u16 {
            letter += 32;
        }
        return Some([letter, b':' as u16]);
    }
    if let Some(setting) = s.volume_rules.get(&volume_id) {
        let bytes = setting.key.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Some([u16::from(bytes[0].to_ascii_lowercase()), b':' as u16]);
        }
    }
    None
}

fn lookup_entry_name_and_parent(
    s: &PipelineState,
    volume_id: VolumeRowId,
    file_id: FileId,
) -> Option<(FileId, Vec<u16>)> {
    if !s.projection.needs_reload(volume_id) {
        let entry = s.projection.find(volume_id, file_id)?;
        let name = s.projection.names().get(entry.name_id).to_vec();
        return Some((entry.parent_frn, name));
    }
    let rec = s.store.find_entry(volume_id, file_id)?;
    Some((rec.parent_id, rec.name))
}

fn resolve_parent_dir_path_lower_u16(
    s: &PipelineState,
    volume_id: VolumeRowId,
    parent_id: FileId,
) -> Option<Vec<u16>> {
    const MAX_DEPTH: usize = 256;
    let mut segments: Vec<Vec<u16>> = Vec::new();
    let mut cur = parent_id;
    let mut root_name = Vec::new();
    let mut reached_root = false;

    for _ in 0..MAX_DEPTH {
        let (next_parent, name) = lookup_entry_name_and_parent(s, volume_id, cur)?;
        if next_parent == cur {
            root_name = name;
            reached_root = true;
            break;
        }
        if name.is_empty() {
            return None;
        }
        segments.push(name);
        cur = next_parent;
    }
    if !reached_root {
        return None;
    }
    let drive_prefix = resolve_volume_drive_prefix_lower_u16(s, volume_id, &root_name)?;
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&drive_prefix);
    for seg in segments.iter().rev() {
        out.push(b'\\' as u16);
        for &ch in seg {
            let lowered = if ch == b'/' as u16 {
                b'\\' as u16
            } else if ch >= b'A' as u16 && ch <= b'Z' as u16 {
                ch + 32
            } else {
                ch
            };
            out.push(lowered);
        }
    }
    while out.last() == Some(&(b'\\' as u16)) {
        out.pop();
    }
    Some(out)
}

fn is_dir_in_managed_locations(
    s: &PipelineState,
    kind: EngineArtifactKind,
    dir_lower_u16: &[u16],
) -> bool {
    let list = match kind {
        EngineArtifactKind::DataOrCache => &s.managed_artifact_data_dirs,
        EngineArtifactKind::Log => &s.managed_artifact_log_dirs,
    };
    list.iter()
        .any(|managed| managed.as_slice() == dir_lower_u16)
}

fn is_proven_managed_artifact(
    s: &PipelineState,
    volume_id: VolumeRowId,
    parent_id: FileId,
    name: &[u16],
) -> bool {
    let Some(kind) = classify_internal_engine_artifact_name_u16(name) else {
        return false;
    };
    let has_any_dirs = match kind {
        EngineArtifactKind::DataOrCache => !s.managed_artifact_data_dirs.is_empty(),
        EngineArtifactKind::Log => !s.managed_artifact_log_dirs.is_empty(),
    };
    if !has_any_dirs {
        return false;
    }
    let Some(parent_dir) = resolve_parent_dir_path_lower_u16(s, volume_id, parent_id) else {
        return false;
    };
    is_dir_in_managed_locations(s, kind, &parent_dir)
}

fn lookup_entry_with_overlay(
    s: &PipelineState,
    overlay: &HashMap<FileId, Option<(FileId, Vec<u16>)>>,
    volume_id: VolumeRowId,
    file_id: FileId,
) -> Option<(FileId, Vec<u16>)> {
    if let Some(entry_opt) = overlay.get(&file_id) {
        return entry_opt.clone();
    }
    lookup_entry_name_and_parent(s, volume_id, file_id)
}

fn should_suppress_compact_invalidation_for_change(
    s: &PipelineState,
    overlay: &HashMap<FileId, Option<(FileId, Vec<u16>)>>,
    volume_id: VolumeRowId,
    change: &EntryChange,
) -> bool {
    match change.kind {
        EntryChangeKind::Upsert => {
            if !is_proven_managed_artifact(
                s,
                volume_id,
                change.record.parent_id,
                &change.record.name,
            ) {
                return false;
            }
            // If this file previously existed outside managed locations (or under a user filename)
            // and was moved/renamed into a managed directory, invalidate compact search so the
            // old user entry is evicted.
            if let Some((prev_parent, prev_name)) =
                lookup_entry_with_overlay(s, overlay, volume_id, change.record.id)
                && !is_proven_managed_artifact(s, volume_id, prev_parent, &prev_name)
            {
                return false;
            }
            true
        }
        EntryChangeKind::Remove => {
            // Suppress removal ONLY if the pre-mutation entry is proven to have been a managed
            // engine artifact in a managed directory (e.g. atomic `fastfiles.ffidx` replacement
            // or `diagnostics.log.rotlock` cleanup). Ambiguous removals invalidate conservatively.
            let Some((prev_parent, prev_name)) =
                lookup_entry_with_overlay(s, overlay, volume_id, change.record.id)
            else {
                return false;
            };
            is_proven_managed_artifact(s, volume_id, prev_parent, &prev_name)
        }
    }
}

fn strip_volume_root_name(
    projection: &Projection,
    volume_id: VolumeRowId,
    mut current: FileId,
    mut reconstructed: Vec<u16>,
    cancelled: &dyn Fn() -> bool,
) -> Vec<u16> {
    for _ in 0..=projection.entry_count() {
        if cancelled() {
            return Vec::new();
        }
        let Some(entry) = projection.find(volume_id, current) else {
            break;
        };
        if entry.parent_frn == entry.frn {
            let root_name = projection.names().get(entry.name_id);
            if root_name.is_empty() {
                return reconstructed;
            }
            if reconstructed == root_name {
                return Vec::new();
            }
            if reconstructed.len() > root_name.len()
                && reconstructed[root_name.len()] == b'\\' as u16
                && compare_windows_path_u16(&reconstructed[..root_name.len()], root_name)
                    == std::cmp::Ordering::Equal
            {
                reconstructed.drain(0..=root_name.len());
            }
            return reconstructed;
        }
        current = entry.parent_frn;
    }
    reconstructed
}

fn materialize_candidate_folder(
    projection: &Projection,
    prefixes: &HashMap<VolumeRowId, String>,
    candidate: &mut Candidate,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    if cancelled() {
        return false;
    }
    let vol_id = VolumeRowId(candidate.volume_id);
    let Some(prefix) = prefixes.get(&vol_id) else {
        return false;
    };
    let Some(entry) = projection.find(vol_id, FileId::from_ntfs(candidate.id)) else {
        return false;
    };
    if entry.parent_frn == entry.frn {
        return true;
    }
    let parent_path = projection.reconstruct_path_until(vol_id, entry.parent_frn, cancelled);
    if !parent_path.reached_root {
        return false;
    }
    let stripped = strip_volume_root_name(
        projection,
        vol_id,
        entry.parent_frn,
        parent_path.path,
        cancelled,
    );
    candidate.folder = format!("{prefix}\\{}", String::from_utf16_lossy(&stripped));
    true
}

/// A search over more folders than this looks folders up again for nearly every row, so the bounds
/// leave room for a large drive. The cache only lives as long as one search.
const K_MAX_DURABLE_ANCESTOR_CACHE_ENTRIES: usize = 64 * 1024;
const K_MAX_DURABLE_ANCESTOR_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
enum CachedDurableAncestor {
    Root,
    Dir(Arc<str>),
    Invalid,
}

impl CachedDurableAncestor {
    #[inline]
    fn approx_bytes(&self) -> usize {
        match self {
            Self::Root | Self::Invalid => 48,
            Self::Dir(s) => 64 + s.len(),
        }
    }
}

/// Bounded, read-revision-aware ancestor folder cache for cold/durable search (M2).
///
/// Keyed by full `(VolumeRowId, FileId)` and automatically invalidated whenever
/// `StoreReadSession::read_revision()` changes. Detects cycles immediately via a
/// per-walk `visited` set and caches both valid folder paths and non-transient
/// invalid (cyclic/missing) ancestry without ever caching I/O reader failures.
struct DurableAncestorCache {
    revision: u64,
    entries: HashMap<(VolumeRowId, FileId), CachedDurableAncestor>,
    order: VecDeque<(VolumeRowId, FileId)>,
    approx_bytes: usize,
    hits: u64,
    misses: u64,
}

impl DurableAncestorCache {
    fn new() -> Self {
        Self {
            revision: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
            approx_bytes: 0,
            hits: 0,
            misses: 0,
        }
    }

    fn sync_revision(&mut self, revision: u64) {
        if self.revision != revision {
            self.entries.clear();
            self.order.clear();
            self.approx_bytes = 0;
            self.revision = revision;
        }
    }

    fn insert(&mut self, key: (VolumeRowId, FileId), value: CachedDurableAncestor) {
        if self.entries.contains_key(&key) {
            return;
        }
        let added = value.approx_bytes();
        while (self.entries.len() >= K_MAX_DURABLE_ANCESTOR_CACHE_ENTRIES
            || self.approx_bytes.saturating_add(added) > K_MAX_DURABLE_ANCESTOR_CACHE_BYTES)
            && let Some(oldest) = self.order.pop_front()
        {
            if let Some(removed) = self.entries.remove(&oldest) {
                self.approx_bytes = self.approx_bytes.saturating_sub(removed.approx_bytes());
            }
        }
        self.approx_bytes = self.approx_bytes.saturating_add(added);
        self.order.push_back(key);
        self.entries.insert(key, value);
    }

    fn resolve_parent_folder(
        &mut self,
        read_session: &mut StoreReadSession,
        vol_id: VolumeRowId,
        prefix: &str,
        parent_id: FileId,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<String> {
        let rev = read_session.read_revision();
        if rev == 0 {
            return None;
        }
        self.sync_revision(rev);

        if let Some(cached) = self.entries.get(&(vol_id, parent_id)) {
            self.hits = self.hits.saturating_add(1);
            return match cached {
                CachedDurableAncestor::Root => Some(format!("{prefix}\\")),
                CachedDurableAncestor::Dir(path) => Some(path.to_string()),
                CachedDurableAncestor::Invalid => None,
            };
        }
        self.misses = self.misses.saturating_add(1);

        enum WalkBase {
            Root,
            Dir(Arc<str>),
        }

        let mut chain: Vec<(FileId, Vec<u16>)> = Vec::new();
        let mut visited: HashSet<FileId> = HashSet::new();
        let mut current = parent_id;
        let mut base: Option<WalkBase> = None;
        let mut non_transient_invalid = false;

        for _ in 0..4096 {
            if cancelled() {
                return None;
            }
            if let Some(cached) = self.entries.get(&(vol_id, current)) {
                match cached {
                    CachedDurableAncestor::Root => {
                        base = Some(WalkBase::Root);
                        break;
                    }
                    CachedDurableAncestor::Dir(s) => {
                        base = Some(WalkBase::Dir(Arc::clone(s)));
                        break;
                    }
                    CachedDurableAncestor::Invalid => {
                        non_transient_invalid = true;
                        break;
                    }
                }
            }
            if !visited.insert(current) {
                non_transient_invalid = true;
                break;
            }
            let Some(node) = read_session.find_entry(vol_id, current) else {
                if read_session.failed() {
                    // Never cache transient/injected reader failures as invalid ancestry.
                    return None;
                }
                non_transient_invalid = true;
                break;
            };
            if node.parent_id == node.id {
                self.insert((vol_id, node.id), CachedDurableAncestor::Root);
                base = Some(WalkBase::Root);
                break;
            }
            chain.push((node.id, node.name));
            current = node.parent_id;
        }

        let Some(base) = base else {
            if non_transient_invalid || !read_session.failed() {
                self.insert((vol_id, current), CachedDurableAncestor::Invalid);
                for (id, _) in chain {
                    self.insert((vol_id, id), CachedDurableAncestor::Invalid);
                }
            }
            return None;
        };

        if chain.is_empty() {
            return match base {
                WalkBase::Root => Some(format!("{prefix}\\")),
                WalkBase::Dir(s) => Some(s.to_string()),
            };
        }

        let mut cur_path = match base {
            WalkBase::Root => prefix.to_owned(),
            WalkBase::Dir(s) => s.to_string(),
        };
        for (node_id, seg) in chain.into_iter().rev() {
            cur_path.push('\\');
            cur_path.push_str(&String::from_utf16_lossy(&seg));
            let arc: Arc<str> = Arc::from(cur_path.as_str());
            self.insert((vol_id, node_id), CachedDurableAncestor::Dir(arc));
        }
        Some(cur_path)
    }
}

fn materialize_candidate_folder_durable_known_parent(
    read_session: &mut StoreReadSession,
    cache: &mut DurableAncestorCache,
    prefixes: &HashMap<VolumeRowId, String>,
    entry_id: FileId,
    parent_id: FileId,
    candidate: &mut Candidate,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    let vol_id = VolumeRowId(candidate.volume_id);
    let Some(prefix) = prefixes.get(&vol_id) else {
        return false;
    };
    if parent_id == entry_id {
        return true;
    }
    let Some(folder) =
        cache.resolve_parent_folder(read_session, vol_id, prefix, parent_id, cancelled)
    else {
        return false;
    };
    candidate.folder = folder;
    true
}

fn materialize_candidate_folder_durable(
    read_session: &mut StoreReadSession,
    prefixes: &HashMap<VolumeRowId, String>,
    candidate: &mut Candidate,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    let vol_id = VolumeRowId(candidate.volume_id);
    let Some(prefix) = prefixes.get(&vol_id) else {
        return false;
    };
    let Some(entry) = read_session.find_entry(vol_id, FileId::from_ntfs(candidate.id)) else {
        return false;
    };
    if entry.parent_id == entry.id {
        return true;
    }
    let mut local_cache = DurableAncestorCache::new();
    let Some(folder) =
        local_cache.resolve_parent_folder(read_session, vol_id, prefix, entry.parent_id, cancelled)
    else {
        return false;
    };
    candidate.folder = folder;
    true
}

#[allow(clippy::too_many_arguments)]
fn materialize_candidate_hybrid(
    state: &Mutex<PipelineState>,
    cold_volumes: &HashSet<VolumeRowId>,
    prefixes: &HashMap<VolumeRowId, String>,
    rules: &HashMap<VolumeRowId, VolumeSetting>,
    rule_filter_active: bool,
    reader: Option<&mut StoreReadSession>,
    candidate: &mut Candidate,
    is_cancelled: &dyn Fn() -> bool,
    is_context_current: &mut dyn FnMut(&PipelineState) -> bool,
    stale: &mut bool,
    stream_failed: &mut bool,
    lock_wait_ms: &mut f64,
    max_lock_hold_ms: &mut f64,
) -> bool {
    if is_cancelled() || *stale {
        return false;
    }
    let vol_id = VolumeRowId(candidate.volume_id);
    if cold_volumes.contains(&vol_id) {
        let Some(r) = reader else {
            *stream_failed = true;
            return false;
        };
        if !materialize_candidate_folder_durable(r, prefixes, candidate, is_cancelled) {
            if r.failed() {
                *stream_failed = true;
            }
            return false;
        }
        return !rule_filter_active || candidate_included_by_rules(rules, candidate);
    }

    let materialized = {
        let wait_start = Instant::now();
        let s = state.lock();
        *lock_wait_ms += wait_start.elapsed().as_secs_f64() * 1000.0;
        let hold_start = Instant::now();
        let ok = if is_context_current(&s) {
            materialize_candidate_folder(&s.projection, prefixes, candidate, is_cancelled)
        } else {
            *stale = true;
            false
        };
        *max_lock_hold_ms = max_lock_hold_ms.max(hold_start.elapsed().as_secs_f64() * 1000.0);
        ok
    };

    if *stale || is_cancelled() {
        return false;
    }
    if !materialized {
        let Some(r) = reader else {
            *stream_failed = true;
            return false;
        };
        if !materialize_candidate_folder_durable(r, prefixes, candidate, is_cancelled) {
            if r.failed() {
                *stream_failed = true;
            }
            return false;
        }
    }
    !rule_filter_active || candidate_included_by_rules(rules, candidate)
}

fn candidate_canonical_path(c: &Candidate) -> String {
    if c.folder.is_empty() {
        return c.name.clone();
    }
    if c.name.is_empty() {
        return c.folder.clone();
    }
    if c.folder.ends_with('\\') {
        format!("{}{}", c.folder, c.name)
    } else {
        format!("{}\\{}", c.folder, c.name)
    }
}

/// Stored in place of the scanned rules once rows were added under others. No rules are written
/// like it.
const K_MIXED_RULES: &str = "?";

/// Called before rows are stored. Those that the current rules exclude are left out or removed, so
/// from here on the volume is not what a scan with the recorded rules would have produced.
fn note_rules_of_new_rows_locked(s: &mut PipelineState, volume_id: VolumeRowId) -> bool {
    if s.scan_rules_checked.contains(&volume_id) {
        return true;
    }
    let Some(setting) = s.volume_rules.get(&volume_id) else {
        return true;
    };
    // A drive that is turned off keeps no rows at all.
    let rules = if setting.enabled {
        scan_rules_text(setting)
    } else {
        K_MIXED_RULES.to_owned()
    };
    let noted = match s.store.scanned_rules(volume_id) {
        None => s.store.set_scanned_rules(volume_id, &rules),
        Some(scanned) if scanned == rules || scanned == K_MIXED_RULES => true,
        Some(_) => s.store.set_scanned_rules(volume_id, K_MIXED_RULES),
    };
    if noted {
        s.scan_rules_checked.insert(volume_id);
    }
    noted
}

/// The rules of `setting` that decide what a scan stores, in a form to compare and keep.
#[must_use]
pub fn scan_rules_text(setting: &VolumeSetting) -> String {
    let mut text = String::new();
    for rule in setting.without_system_folder_rules().rules {
        text.push(if rule.include { '+' } else { '-' });
        text.push_str(&rule.path);
        text.push('\n');
    }
    text
}

fn candidate_included_by_rules(rules: &HashMap<VolumeRowId, VolumeSetting>, c: &Candidate) -> bool {
    let Some(setting) = rules.get(&VolumeRowId(c.volume_id)) else {
        return true;
    };
    is_path_included(setting, &candidate_canonical_path(c))
}

fn make_projection_candidate(
    projection: &Projection,
    entry: &ProjectionEntry,
    prefix: &str,
) -> Candidate {
    let name = if entry.parent_frn == entry.frn {
        format!("{prefix}\\")
    } else {
        String::from_utf16_lossy(projection.names().get(entry.name_id))
    };
    Candidate {
        name,
        folder: String::new(),
        size_bytes: entry.size_bytes,
        modified_time: entry.last_modified_time,
        is_directory: (entry.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0,
        created_time: entry.creation_time,
        volume_id: entry.volume_row_id.0,
        id: entry.frn.low,
        parent_id: entry.parent_frn.low,
        persistent_indexed: true,
        allocated_size_bytes: entry.allocated_size_bytes,
        allocated_size_known: entry.allocated_size_known,
        is_hidden: (entry.attributes & K_FILE_ATTRIBUTE_HIDDEN) != 0,
    }
}

fn make_projection_candidate_from_lightweight(
    row: &LightweightHotRow,
    name_slice: &[u16],
    prefix: &str,
) -> Candidate {
    let name = if row.parent_frn == row.frn {
        format!("{prefix}\\")
    } else {
        String::from_utf16_lossy(name_slice)
    };
    Candidate {
        name,
        folder: String::new(),
        size_bytes: row.size_bytes,
        modified_time: row.modified_time,
        is_directory: row.is_directory,
        created_time: row.created_time,
        volume_id: row.volume_row_id.0,
        id: row.frn.low,
        parent_id: row.parent_frn.low,
        persistent_indexed: true,
        allocated_size_bytes: row.allocated_size_bytes,
        allocated_size_known: row.allocated_size_known,
        is_hidden: row.is_hidden,
    }
}

fn make_durable_candidate(rec: &EntryRecord, volume_id: VolumeRowId, prefix: &str) -> Candidate {
    let name = if rec.parent_id == rec.id {
        format!("{prefix}\\")
    } else {
        String::from_utf16_lossy(&rec.name)
    };
    Candidate {
        name,
        folder: String::new(),
        size_bytes: rec.size_bytes,
        modified_time: rec.last_modified_time,
        is_directory: (rec.attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0,
        created_time: rec.creation_time,
        volume_id: volume_id.0,
        id: rec.id.low,
        parent_id: rec.parent_id.low,
        persistent_indexed: true,
        allocated_size_bytes: rec.allocated_size_bytes,
        allocated_size_known: rec.allocated_size_known,
        is_hidden: (rec.attributes & K_FILE_ATTRIBUTE_HIDDEN) != 0,
    }
}

fn cold_name_prefilter_needle(query: &Query) -> Option<String> {
    let mut best: Option<&[u16]> = None;
    for term in &query.folded_ascii_literal_terms {
        if term.len() >= 3 && best.is_none_or(|b| term.len() > b.len()) {
            best = Some(term.as_slice());
        }
    }
    let simple_folded;
    if best.is_none()
        && query.simple_literal_name
        && let Some(ref needle) = query.simple_literal_needle
        && needle.ascii
        && needle.folded.len() >= 3
    {
        simple_folded = fold_ascii_u16(&needle.value_u16);
        best = Some(&simple_folded);
    }
    let units = best?;
    let mut out = String::with_capacity(units.len());
    for &ch in units {
        if ch > 0x7f {
            return None;
        }
        out.push(ch as u8 as char);
    }
    Some(out)
}

fn to_owning_snapshot_map(
    pooled: &BTreeMap<Vec<u16>, PooledSnapshotDirectory>,
) -> BTreeMap<Vec<u16>, SnapshotDirectory> {
    let mut out = BTreeMap::new();
    for (path, dir) in pooled {
        let mut entries = Vec::with_capacity(dir.entries.len());
        for (idx, e) in dir.entries.iter().enumerate() {
            entries.push(SnapshotDirectoryEntry {
                name: dir.entry_name(idx).unwrap_or_default().to_vec(),
                is_directory: e.is_directory,
                size_bytes: e.size_bytes,
                allocated_size_bytes: e.allocated_size_bytes,
                allocated_size_known: e.allocated_size_known,
                attributes: e.attributes,
                creation_time: e.creation_time,
                last_modified_time: e.last_modified_time,
                volume_row_id: e.volume_row_id,
                file_id_low: e.file_id_low,
                file_id_high: e.file_id_high,
                parent_id_low: e.parent_id_low,
                parent_id_high: e.parent_id_high,
            });
        }
        out.insert(
            path.clone(),
            SnapshotDirectory {
                status: dir.status,
                entries,
                volume_row_id: dir.volume_row_id,
                directory_id_low: dir.directory_id_low,
                directory_id_high: dir.directory_id_high,
                parent_id_low: dir.parent_id_low,
                parent_id_high: dir.parent_id_high,
            },
        );
    }
    out
}

fn mft_v1_to_entry_record(r: &MftRecordV1) -> EntryRecord {
    EntryRecord {
        id: FileId::from_ntfs(r.fixed.file_reference_number),
        parent_id: FileId::from_ntfs(r.fixed.parent_file_reference_number),
        name: r.file_name.clone(),
        size_bytes: r.fixed.size_bytes,
        allocated_size_bytes: 0,
        allocated_size_known: false,
        creation_time: r.fixed.creation_time,
        last_modified_time: r.fixed.last_modified_time,
        last_access_time: r.fixed.last_access_time,
        attributes: r.fixed.file_attributes,
    }
}

fn mft_v2_to_entry_record(r: &MftRecordV2) -> EntryRecord {
    EntryRecord {
        id: FileId::from_ntfs(r.fixed.file_reference_number),
        parent_id: FileId::from_ntfs(r.fixed.parent_file_reference_number),
        name: r.file_name.clone(),
        size_bytes: r.fixed.size_bytes,
        allocated_size_bytes: r.fixed.allocated_size_bytes,
        allocated_size_known: true,
        creation_time: r.fixed.creation_time,
        last_modified_time: r.fixed.last_modified_time,
        last_access_time: r.fixed.last_access_time,
        attributes: r.fixed.file_attributes,
    }
}

fn usn_v2_to_entry_record(r: &UsnDeltaV2) -> EntryRecord {
    EntryRecord {
        id: FileId::from_ntfs(r.fixed.file_reference_number),
        parent_id: FileId::from_ntfs(r.fixed.parent_file_reference_number),
        name: r.file_name.clone(),
        size_bytes: r.fixed.size_bytes,
        allocated_size_bytes: 0,
        allocated_size_known: false,
        creation_time: r.fixed.creation_time,
        last_modified_time: r.fixed.last_modified_time,
        last_access_time: r.fixed.last_access_time,
        attributes: r.fixed.file_attributes,
    }
}

fn usn_v3_to_entry_record(r: &UsnDeltaV3) -> EntryRecord {
    let allocated_known = (r.fixed.field_mask & K_USN_FIELD_ALLOCATED_SIZE_BYTES) != 0;
    EntryRecord {
        id: FileId::from_ntfs(r.fixed.file_reference_number),
        parent_id: FileId::from_ntfs(r.fixed.parent_file_reference_number),
        name: r.file_name.clone(),
        size_bytes: r.fixed.size_bytes,
        allocated_size_bytes: if allocated_known {
            r.fixed.allocated_size_bytes
        } else {
            0
        },
        allocated_size_known: allocated_known,
        creation_time: r.fixed.creation_time,
        last_modified_time: r.fixed.last_modified_time,
        last_access_time: r.fixed.last_access_time,
        attributes: r.fixed.file_attributes,
    }
}

fn to_entry_field_mask(fields: u32) -> Option<EntryFieldMask> {
    if (fields & !K_USN_FIELD_MASK_ALL) != 0 {
        return None;
    }
    let mut mask = EntryFieldMask::empty();
    if (fields & K_USN_FIELD_PARENT_ID) != 0 {
        mask |= EntryFieldMask::PARENT_ID;
    }
    if (fields & K_USN_FIELD_NAME) != 0 {
        mask |= EntryFieldMask::NAME;
    }
    if (fields & K_USN_FIELD_SIZE_BYTES) != 0 {
        mask |= EntryFieldMask::SIZE_BYTES;
    }
    if (fields & K_USN_FIELD_CREATION_TIME) != 0 {
        mask |= EntryFieldMask::CREATION_TIME;
    }
    if (fields & K_USN_FIELD_LAST_MODIFIED_TIME) != 0 {
        mask |= EntryFieldMask::LAST_MODIFIED_TIME;
    }
    if (fields & K_USN_FIELD_LAST_ACCESS_TIME) != 0 {
        mask |= EntryFieldMask::LAST_ACCESS_TIME;
    }
    if (fields & K_USN_FIELD_ATTRIBUTES) != 0 {
        mask |= EntryFieldMask::ATTRIBUTES;
    }
    if (fields & K_USN_FIELD_ALLOCATED_SIZE_BYTES) != 0 {
        mask |= EntryFieldMask::ALLOCATED_SIZE_BYTES;
    }
    Some(mask)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ff_protocol::records::MftRecordFixedV2;
    use ff_protocol::ui_protocol::{IndexedSearchRequest, IndexedSearchStatus};

    use super::*;

    fn make_mft_v2(frn: u64, parent: u64, name: &str, attrs: u32, size: u64) -> MftRecordV2 {
        let name_u16: Vec<u16> = name.encode_utf16().collect();
        MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: frn,
                parent_file_reference_number: parent,
                creation_time: 100,
                last_modified_time: 200,
                last_access_time: 300,
                size_bytes: size,
                allocated_size_bytes: (size + 4095) & !4095,
                file_attributes: attrs,
                file_name_length_chars: name_u16.len() as u16,
            },
            file_name: name_u16,
        }
    }

    #[test]
    fn d4_commit_search_aggregate_and_cold_fallback() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let db_path =
            std::env::temp_dir().join(format!("ff_idx_pipe_{}_{nanos}.db", std::process::id()));
        let pipeline = IndexPipeline::new();
        assert!(pipeline.open(&db_path.to_string_lossy(), None));

        let key = VolumeKey::new([9u8; 16], 0x1234_5678);
        let vol_id = pipeline.resolve_volume(&key);
        assert!(vol_id.0 > 0);
        assert!(pipeline.set_volume_available(vol_id, true, 1));
        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: "Z:".to_owned(),
                enabled: true,
                rules: Vec::new(),
            },
        );

        assert!(pipeline.apply_mft_batch_v2(
            vol_id,
            &[
                make_mft_v2(5, 5, "Z:", K_FILE_ATTRIBUTE_DIRECTORY, 0),
                make_mft_v2(10, 5, "Docs", K_FILE_ATTRIBUTE_DIRECTORY, 0),
                make_mft_v2(11, 10, "report_alpha.pdf", 0x20, 1234),
                make_mft_v2(12, 10, "notes.txt", 0x20, 50),
            ],
        ));
        assert!(pipeline.has_indexed_entries());

        let agg = pipeline
            .get_folder_aggregate(vol_id, FileId::from_ntfs(10))
            .expect("resident folder aggregate");
        assert_eq!(agg.item_count, 2);
        assert_eq!(agg.total_size_bytes, 1284);

        let req = IndexedSearchRequest {
            request_id: 1,
            query: "report_alpha".encode_utf16().collect(),
            scope_path: Vec::new(),
            scope: 3, // SearchScope::AllIndexedLocations
            sort_field: 0,
            descending: false,
            max_results: 32,
        };
        let mut timings = SearchTimings {
            detailed_diagnostics: true,
            ..Default::default()
        };
        let hot_resp = pipeline.search_indexed(&req, Some(&mut timings), None);
        assert_eq!(hot_resp.status, IndexedSearchStatus::Completed);
        assert_eq!(hot_resp.candidates.len(), 1);
        assert_eq!(
            String::from_utf16_lossy(&hot_resp.candidates[0].name),
            "report_alpha.pdf"
        );

        // Cold volume unloading falls back cleanly to durable WAL StoreReadSession.
        pipeline.unload_volume_from_projection(vol_id);
        assert!(pipeline.is_volume_evicted(vol_id));
        let cold_resp = pipeline.search_indexed(&req, None, None);
        assert_eq!(cold_resp.status, IndexedSearchStatus::Completed);
        assert_eq!(cold_resp.candidates.len(), 1);

        let cold_agg = pipeline
            .get_folder_aggregate(vol_id, FileId::from_ntfs(10))
            .expect("durable folder aggregate");
        assert_eq!(cold_agg.item_count, 2);

        // Reconciliation pass removes unseen entries.
        pipeline.begin_reconciliation_pass(vol_id);
        assert!(pipeline.apply_mft_batch_v2(
            vol_id,
            &[
                make_mft_v2(5, 5, "Z:", K_FILE_ATTRIBUTE_DIRECTORY, 0),
                make_mft_v2(10, 5, "Docs", K_FILE_ATTRIBUTE_DIRECTORY, 0),
                make_mft_v2(11, 10, "report_alpha.pdf", 0x20, 1234),
            ],
        ));
        assert_eq!(
            pipeline.finish_reconciliation_pass(vol_id),
            ReconciliationPassOutcome::Completed
        );

        let notes_req = IndexedSearchRequest {
            request_id: 2,
            query: "notes.txt".encode_utf16().collect(),
            ..req
        };
        let after_reconcile = pipeline.search_indexed(&notes_req, None, None);
        assert_eq!(after_reconcile.candidates.len(), 0);

        pipeline.close();
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(PathBuf::from(format!("{}-wal", db_path.display())));
        let _ = std::fs::remove_file(PathBuf::from(format!("{}-shm", db_path.display())));
    }

    #[test]
    fn volume_exclude_rule_prunes_without_double_prefix() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let db_path = std::env::temp_dir().join(format!(
            "ff_idx_rule_prune_{}_{nanos}.db",
            std::process::id()
        ));
        let pipeline = IndexPipeline::new();
        assert!(pipeline.open(&db_path.to_string_lossy(), None));

        let key = VolumeKey::new([0x33u8; 16], 0x5555_1234);
        let vol_id = pipeline.resolve_volume(&key);
        assert!(pipeline.set_volume_available(vol_id, true, 1));
        pipeline.set_volume_rules(
            vol_id,
            VolumeSetting {
                key: r"C:\".to_owned(),
                enabled: true,
                rules: vec![ff_protocol::settings::DirectoryRule {
                    path: r"C:\Excluded".to_owned(),
                    include: false,
                }],
            },
        );

        assert!(pipeline.apply_mft_batch_v2(
            vol_id,
            &[
                make_mft_v2(5, 5, "C:", K_FILE_ATTRIBUTE_DIRECTORY, 0),
                make_mft_v2(10, 5, "Excluded", K_FILE_ATTRIBUTE_DIRECTORY, 0),
                make_mft_v2(11, 10, "secret_excluded.txt", 0x20, 512),
                make_mft_v2(20, 5, "Included", K_FILE_ATTRIBUTE_DIRECTORY, 0),
                make_mft_v2(21, 20, "keep_included.txt", 0x20, 512),
            ],
        ));

        let excluded_req = IndexedSearchRequest {
            request_id: 1,
            query: "secret_excluded".encode_utf16().collect(),
            scope_path: Vec::new(),
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 16,
        };
        let excluded_resp = pipeline.search_indexed(&excluded_req, None, None);
        assert_eq!(excluded_resp.status, IndexedSearchStatus::Completed);
        assert_eq!(
            excluded_resp.candidates.len(),
            0,
            "C:\\Excluded\\secret_excluded.txt must be pruned without double C:\\C:\\ prefix"
        );

        let included_req = IndexedSearchRequest {
            request_id: 2,
            query: "keep_included".encode_utf16().collect(),
            ..excluded_req
        };
        let included_resp = pipeline.search_indexed(&included_req, None, None);
        assert_eq!(included_resp.status, IndexedSearchStatus::Completed);
        assert_eq!(included_resp.candidates.len(), 1);

        pipeline.close();
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(PathBuf::from(format!("{}-wal", db_path.display())));
        let _ = std::fs::remove_file(PathBuf::from(format!("{}-shm", db_path.display())));
    }

    #[test]
    fn compiled_volume_rules_matches_reference_for_nested_rules_orphans_and_renames() {
        let mut proj = Projection::new();
        let vol_id = VolumeRowId(1);
        let make = |frn: u64, parent: u64, name: &str, is_dir: bool| EntryRecord {
            id: FileId::from_ntfs(frn),
            parent_id: FileId::from_ntfs(parent),
            name: name.encode_utf16().collect(),
            attributes: if is_dir {
                K_FILE_ATTRIBUTE_DIRECTORY
            } else {
                0x20
            },
            ..Default::default()
        };

        // Insert child before parent first (orphan) to verify no premature caching.
        proj.upsert(vol_id, &make(100, 50, "orphan_file.txt", false));
        let setting = VolumeSetting {
            key: r"C:\".to_owned(),
            enabled: true,
            rules: vec![
                ff_protocol::settings::DirectoryRule {
                    path: r"C:\Build".to_owned(),
                    include: false,
                },
                ff_protocol::settings::DirectoryRule {
                    path: r"C:\Build\Keep\".to_owned(),
                    include: true,
                },
                ff_protocol::settings::DirectoryRule {
                    path: r"C:\Build\Keep\Tmp".to_owned(),
                    include: false,
                },
                ff_protocol::settings::DirectoryRule {
                    path: r"C:\$Recycle.Bin".to_owned(),
                    include: false,
                },
            ],
        };
        let mut compiled = CompiledVolumeRules::from_setting(&setting);
        let mut scratch = Vec::new();
        assert_eq!(
            compiled.is_entry_included(&proj, vol_id, FileId::from_ntfs(100), &mut scratch),
            is_entry_included_with(&proj, Some(&setting), vol_id, FileId::from_ntfs(100)),
        );
        assert!(compiled.dir_cache.is_empty());

        // Populate full rooted hierarchy including nested re-include/re-exclude and Unicode names.
        for rec in [
            make(5, 5, "C:", true),
            make(10, 5, "Build", true),
            make(11, 10, "obj.o", false),
            make(12, 10, "Keep", true),
            make(13, 12, "artifact.exe", false),
            make(14, 12, "Tmp", true),
            make(15, 14, "junk.bin", false),
            make(20, 5, "Builder", true),
            make(21, 20, "tool.exe", false),
            make(30, 5, "$Recycle.Bin", true),
            make(31, 30, "sub", true),
            make(32, 31, "deleted.dat", false),
            make(40, 5, "Caf\u{00E9}", true),
            make(41, 40, "menu.txt", false),
            make(50, 30, "now_rooted_under_recycle", true),
        ] {
            proj.upsert(vol_id, &rec);
        }

        // Check every entry twice (cold miss + warm cache hit) against reference implementation.
        let all_frns = [
            5, 10, 11, 12, 13, 14, 15, 20, 21, 30, 31, 32, 40, 41, 50, 100,
        ];
        for _pass in 0..2 {
            for &frn in &all_frns {
                let expected =
                    is_entry_included_with(&proj, Some(&setting), vol_id, FileId::from_ntfs(frn));
                let actual =
                    compiled.is_entry_included(&proj, vol_id, FileId::from_ntfs(frn), &mut scratch);
                assert_eq!(actual, expected, "mismatch for FRN {frn}");
            }
        }
        // Orphan 100 is now rooted under $Recycle.Bin -> excluded!
        assert!(!compiled.is_entry_included(&proj, vol_id, FileId::from_ntfs(100), &mut scratch));
        assert!(compiled.is_entry_included(&proj, vol_id, FileId::from_ntfs(13), &mut scratch));
        assert!(!compiled.is_entry_included(&proj, vol_id, FileId::from_ntfs(15), &mut scratch));
        assert!(compiled.is_entry_included(&proj, vol_id, FileId::from_ntfs(21), &mut scratch));
    }
}
