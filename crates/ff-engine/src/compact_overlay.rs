//! Keeps a published [`CompactSearchIndex`] usable after a few entries change.
//!
//! The index is immutable, so any commit makes it stale. Until the next rebuild a search used
//! to scan every row in SQLite instead. This module records *which* entries changed since the
//! index was built. A search can then ignore those records in the index and read just those
//! rows from SQLite.
//!
//! Everything here fails closed. [`OverlayLog`] only describes a gap between two source
//! generations when every step in between was recorded with its entry IDs. A generation change
//! that nobody described, or too many changes, makes the log unusable and the search takes the
//! full read plane. [`resolve_overlay`] likewise gives up when a change can affect entries
//! other than itself, such as moving a folder that has indexed descendants.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use ff_indexstore::compact_index::{CompactRecord, CompactSearchIndex};
use ff_indexstore::entry_record::EntryRecord;
use ff_indexstore::identity::{FileId, VolumeRowId};
use ff_search::query::Candidate;
use parking_lot::Mutex;

/// Most changed entries an overlay may describe. Each one costs a row lookup per commit and one
/// extra index hit per search.
pub(crate) const K_MAX_OVERLAY_ENTRIES: usize = 2048;

pub(crate) type EntryIdentity = (VolumeRowId, FileId);

/// The entries committed since a compact index was built.
#[derive(Default)]
pub(crate) struct OverlayLog {
    /// `(from, to)`: applying `changed` to an index covering `from` yields generation `to`.
    span: Option<(u64, u64)>,
    changed: HashSet<EntryIdentity>,
    /// Advances with every recorded commit, including ones that leave the generation alone.
    revision: u64,
    base: Option<Arc<OverlayBase>>,
    resolved: Option<Arc<ResolvedOverlay>>,
}

impl OverlayLog {
    /// A log of what is committed after the snapshot of `generation` an index is built from.
    pub(crate) fn since(generation: u64) -> Self {
        Self {
            span: Some((generation, generation)),
            ..Self::default()
        }
    }

    /// Records a commit that touched `ids`.
    ///
    /// `generation` and `index_is_current` describe the pipeline *before* the commit, and
    /// `advances` says whether the commit moves the source generation on by one.
    pub(crate) fn record(
        &mut self,
        generation: u64,
        index_is_current: bool,
        advances: bool,
        ids: impl ExactSizeIterator<Item = EntryIdentity> + Clone,
    ) {
        let continues = self.span.is_some_and(|(_, to)| to == generation);
        if index_is_current {
            // Searches use the index as it is, so a new gap starts here unless one already does.
            if !continues || self.span.is_some_and(|(from, _)| from != generation) {
                self.clear();
                self.span = Some((generation, generation));
            }
        } else if !continues {
            self.clear();
        }
        let Some((from, to)) = self.span else {
            return;
        };
        if ids.len() > K_MAX_OVERLAY_ENTRIES {
            self.clear();
            return;
        }
        self.changed.extend(ids);
        if self.changed.len() > K_MAX_OVERLAY_ENTRIES {
            self.clear();
            return;
        }
        self.revision += 1;
        self.resolved = None;
        self.span = Some((from, to + u64::from(advances)));
    }

    /// Forgets everything. Searches use the read plane until the index is current again.
    pub(crate) fn clear(&mut self) {
        self.span = None;
        self.changed = HashSet::new();
        self.revision += 1;
        self.resolved = None;
        self.base = None;
    }

    /// Forgets the worked-out rows, which leave out what the rules exclude.
    pub(crate) fn rules_changed(&mut self) {
        self.revision += 1;
        self.resolved = None;
    }

    /// The generation an index must cover for this log to bring it up to `generation`.
    pub(crate) fn base_generation(&self, generation: u64) -> Option<u64> {
        self.span
            .and_then(|(from, to)| (to == generation).then_some(from))
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn changed(&self) -> Vec<EntryIdentity> {
        self.changed.iter().copied().collect()
    }

    pub(crate) fn base(&mut self, index: &Arc<CompactSearchIndex>) -> Arc<OverlayBase> {
        if let Some(base) = self.base.as_ref().filter(|b| b.describes(index)) {
            return Arc::clone(base);
        }
        let base = Arc::new(OverlayBase::new(index));
        self.base = Some(Arc::clone(&base));
        self.resolved = None;
        base
    }

    /// The overlay already worked out for `index` and the current revision.
    pub(crate) fn resolved(&self, index: &Arc<CompactSearchIndex>) -> Option<Arc<ResolvedOverlay>> {
        self.base.as_ref().filter(|b| b.describes(index))?;
        self.resolved.clone()
    }

    /// Keeps what a search worked out for `index` at `revision`, unless either has moved on. The
    /// revision alone does not tell: the log of a new index counts from the start again.
    pub(crate) fn store_resolved(
        &mut self,
        index: &Arc<CompactSearchIndex>,
        revision: u64,
        resolved: &Arc<ResolvedOverlay>,
    ) {
        if self.revision == revision && self.base.as_ref().is_some_and(|b| b.describes(index)) {
            self.resolved = Some(Arc::clone(resolved));
        }
    }
}

/// What the overlay needs to know about one immutable index.
pub(crate) struct OverlayBase {
    index: Weak<CompactSearchIndex>,
    /// Records with no path to their volume root. The index keeps them, but the read plane never
    /// returns them because their folder is unknown. `None` when there are too many to skip.
    unreachable: Option<Vec<u32>>,
    /// Searching the index never returns a volume root, but the read plane does.
    roots: Vec<EntryIdentity>,
    record_of: Mutex<HashMap<EntryIdentity, Option<u32>>>,
}

impl OverlayBase {
    fn new(index: &Arc<CompactSearchIndex>) -> Self {
        Self {
            index: Arc::downgrade(index),
            unreachable: unreachable_records(index),
            roots: index
                .volumes
                .iter()
                .filter_map(|v| {
                    let root = index.records.get(v.root_idx as usize)?;
                    Some((v.row_id, record_id(root)))
                })
                .collect(),
            record_of: Mutex::new(HashMap::new()),
        }
    }

    fn describes(&self, index: &Arc<CompactSearchIndex>) -> bool {
        // The weak reference keeps the address from being reused, so equal means the same index.
        std::ptr::eq(self.index.as_ptr(), Arc::as_ptr(index))
    }

    /// Finds the record of every identity in `ids`, scanning the index only for new ones.
    fn records_of(
        &self,
        index: &CompactSearchIndex,
        ids: &[EntryIdentity],
    ) -> HashMap<EntryIdentity, Option<u32>> {
        let mut known = self.record_of.lock();
        let missing: Vec<EntryIdentity> = ids
            .iter()
            .copied()
            .filter(|id| !known.contains_key(id))
            .collect();
        if !missing.is_empty() {
            find_records(index, &missing, &mut known);
        }
        ids.iter().map(|id| (*id, known[id])).collect()
    }
}

fn find_records(
    index: &CompactSearchIndex,
    missing: &[EntryIdentity],
    known: &mut HashMap<EntryIdentity, Option<u32>>,
) {
    const FILTER_BITS: u64 = 1 << 16;
    let mut filter = vec![0u64; (FILTER_BITS / 64) as usize];
    for &id in missing {
        known.insert(id, None);
        let bit = id.1.low % FILTER_BITS;
        filter[(bit / 64) as usize] |= 1 << (bit % 64);
    }
    for (i, rec) in index.records.iter().enumerate() {
        let bit = rec.frn_low % FILTER_BITS;
        if filter[(bit / 64) as usize] & (1 << (bit % 64)) == 0 {
            continue;
        }
        let Some(volume) = index.volumes.get(rec.volume_idx as usize) else {
            continue;
        };
        if let Some(slot) = known.get_mut(&(volume.row_id, record_id(rec))) {
            // Identities already found keep their value: a record has one position.
            *slot = Some(i as u32);
        }
    }
}

fn record_id(rec: &CompactRecord) -> FileId {
    FileId {
        low: rec.frn_low,
        high: rec.frn_high,
    }
}

fn unreachable_records(index: &CompactSearchIndex) -> Option<Vec<u32>> {
    if index.subtree_end.len() != index.records.len() {
        return None;
    }
    let mut unreachable = Vec::new();
    for gap in crate::compact_exclusions::unreachable_records(index) {
        if unreachable.len() + gap.len() > K_MAX_OVERLAY_ENTRIES {
            return None;
        }
        unreachable.extend(gap);
    }
    Some(unreachable)
}

/// The changed entries as one snapshot of the store sees them.
pub(crate) struct ResolvedOverlay {
    /// Index records to ignore, in ascending order.
    pub(crate) hidden: Vec<u32>,
    /// Current rows of the changed entries and the volume roots, with their folders filled in.
    pub(crate) current: Vec<Candidate>,
}

/// Reads the rows an overlay needs from one snapshot of the store.
pub(crate) trait OverlayRows {
    /// `Err` means the snapshot could not be read.
    fn find(&mut self, id: EntryIdentity) -> Result<Option<EntryRecord>, ()>;
    /// The searchable form of `row`, or `None` when it has no name or no path to its root.
    fn candidate(&mut self, id: EntryIdentity, row: &EntryRecord) -> Result<Option<Candidate>, ()>;
}

/// Works out how to bring `index` up to date with `changed`, or `None` when a change reaches
/// beyond the entries that were recorded.
pub(crate) fn resolve_overlay(
    index: &CompactSearchIndex,
    base: &OverlayBase,
    changed: &[EntryIdentity],
    rows: &mut dyn OverlayRows,
) -> Option<ResolvedOverlay> {
    const DIRECTORY: u32 = 0x10;
    let unreachable = base.unreachable.as_ref()?;
    let mut ids = base.roots.clone();
    ids.extend(changed.iter().filter(|id| !base.roots.contains(id)));
    let records = base.records_of(index, &ids);
    let mut hidden = unreachable.clone();
    let mut current = Vec::new();
    for id in ids {
        if !index.volumes.iter().any(|v| v.row_id == id.0) {
            // Volumes without a drive letter are in neither the index nor the read plane.
            continue;
        }
        let row = rows.find(id).ok()?;
        match records[&id] {
            Some(rec_idx) => {
                hidden.push(rec_idx);
                if has_children(index, rec_idx)
                    && !row
                        .as_ref()
                        .is_some_and(|row| keeps_its_path(index, rec_idx, row))
                {
                    // The paths of its indexed descendants changed too.
                    return None;
                }
            }
            None => {
                // A new folder can give records without a path one.
                if !unreachable.is_empty()
                    && row.as_ref().is_some_and(|r| r.attributes & DIRECTORY != 0)
                {
                    return None;
                }
            }
        }
        if let Some(row) = row
            && let Some(candidate) = rows.candidate(id, &row).ok()?
        {
            current.push(candidate);
        }
    }
    hidden.sort_unstable();
    hidden.dedup();
    Some(ResolvedOverlay { hidden, current })
}

fn has_children(index: &CompactSearchIndex, rec_idx: u32) -> bool {
    index.subtree_end[rec_idx as usize] > rec_idx + 1
}

fn keeps_its_path(index: &CompactSearchIndex, rec_idx: u32, row: &EntryRecord) -> bool {
    let rec = &index.records[rec_idx as usize];
    if rec.is_volume_root() {
        return row.parent_id == row.id;
    }
    index
        .records
        .get(rec.parent_idx as usize)
        .is_some_and(|parent| record_id(parent) == row.parent_id)
        && index
            .name_utf8_at(rec)
            .encode_utf16()
            .eq(row.name.iter().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> EntryIdentity {
        (VolumeRowId(1), FileId::from_ntfs(n))
    }

    fn record(log: &mut OverlayLog, generation: u64, current: bool, advances: bool, n: u64) {
        log.record(generation, current, advances, [id(n)].into_iter());
    }

    #[test]
    fn consecutive_commits_extend_the_span() {
        let mut log = OverlayLog::default();
        record(&mut log, 7, true, true, 1);
        record(&mut log, 8, false, true, 2);
        assert_eq!(log.base_generation(9), Some(7));
        assert_eq!(log.base_generation(8), None);
        assert_eq!(log.changed().len(), 2);
    }

    #[test]
    fn an_undescribed_generation_change_makes_the_log_unusable() {
        let mut log = OverlayLog::default();
        record(&mut log, 7, true, true, 1);
        // Something moved the generation from 8 to 9 without recording what it changed.
        assert_eq!(log.base_generation(9), None);
        record(&mut log, 9, false, true, 2);
        for generation in 7..12 {
            assert_eq!(log.base_generation(generation), None);
        }
        // It recovers once an index covers the current generation.
        record(&mut log, 10, true, true, 3);
        assert_eq!(log.base_generation(11), Some(10));
        assert_eq!(log.changed(), vec![id(3)]);
    }

    #[test]
    fn a_commit_before_any_current_index_is_not_described() {
        let mut log = OverlayLog::default();
        record(&mut log, 1, false, true, 1);
        assert_eq!(log.base_generation(2), None);
    }

    #[test]
    fn commits_that_leave_the_generation_alone_are_kept_for_later() {
        let mut log = OverlayLog::default();
        record(&mut log, 4, true, false, 1);
        assert_eq!(log.base_generation(4), Some(4));
        record(&mut log, 4, true, true, 2);
        assert_eq!(log.base_generation(5), Some(4));
        assert_eq!(log.changed().len(), 2, "the first change is still pending");
    }

    #[test]
    fn a_rebuilt_index_starts_a_new_span() {
        let mut log = OverlayLog::default();
        record(&mut log, 4, true, true, 1);
        // An index covering generation 5 was published.
        record(&mut log, 5, true, true, 2);
        assert_eq!(log.base_generation(6), Some(5));
        assert_eq!(log.changed(), vec![id(2)]);
    }

    #[test]
    fn too_many_changes_make_the_log_unusable_until_the_next_index() {
        let mut log = OverlayLog::default();
        let limit = K_MAX_OVERLAY_ENTRIES as u64;
        let ids: Vec<_> = (0..limit).map(id).collect();
        log.record(1, true, true, ids.iter().copied());
        assert_eq!(log.base_generation(2), Some(1));
        record(&mut log, 2, false, true, 0);
        assert_eq!(log.base_generation(3), Some(1), "a repeated entry is free");
        record(&mut log, 3, false, true, limit);
        assert_eq!(log.base_generation(4), None);
        record(&mut log, 4, false, true, 1);
        assert_eq!(log.base_generation(5), None);

        let mut bulk = OverlayLog::default();
        let ids: Vec<_> = (0..=limit).map(id).collect();
        bulk.record(1, true, true, ids.into_iter());
        assert_eq!(bulk.base_generation(2), None);
    }

    #[test]
    fn a_result_for_an_older_revision_is_not_kept() {
        let index = Arc::new(CompactSearchIndex::default());
        let mut log = OverlayLog::default();
        record(&mut log, 1, true, true, 1);
        log.base(&index);
        let stale = log.revision();
        record(&mut log, 2, false, true, 1);
        let resolved = Arc::new(ResolvedOverlay {
            hidden: Vec::new(),
            current: Vec::new(),
        });
        log.store_resolved(&index, stale, &resolved);
        assert!(log.resolved(&index).is_none());
        log.store_resolved(&index, log.revision(), &resolved);
        assert!(log.resolved(&index).is_some());
        let other = Arc::new(CompactSearchIndex::default());
        assert!(log.resolved(&other).is_none(), "it belongs to one index");

        // A rebuild publishes `other` with a log of its own while a search still works on `index`.
        let revision = log.revision();
        let mut log = OverlayLog::since(3);
        while log.revision() < revision {
            let generation = 3 + log.revision();
            record(&mut log, generation, false, true, 1);
        }
        assert_eq!(log.revision(), revision);
        log.store_resolved(&index, revision, &resolved);
        assert!(log.resolved(&other).is_none());
        log.base(&other);
        log.store_resolved(&index, revision, &resolved);
        assert!(log.resolved(&other).is_none(), "made for the old index");
    }
}
