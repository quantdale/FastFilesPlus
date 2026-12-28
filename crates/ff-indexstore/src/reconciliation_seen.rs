//! Bounded, spillable sorted-run membership and removal-staging structures for
//! volume reconciliation (B3–B4).
//!
//! Keys are ordered strictly by SQLite's signed `(frn_low as i64, frn_high as i64)`
//! primary-key B-tree order so membership checks merge in a single O(N) pass against
//! keyset-paginated `entries` scans with bounded resident working memory.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::identity::FileId;

/// Default resident tracking budget per active reconciliation pass (4 MiB = 262,144 IDs).
pub const K_DEFAULT_RECONCILIATION_SEEN_BUDGET_BYTES: usize = 4 * 1024 * 1024;
/// Minimum configurable resident tracking budget (1 KiB = 64 IDs).
pub const K_MIN_RECONCILIATION_SEEN_BUDGET_BYTES: usize = 1024;
/// Bytes per serialized `(i64, i64)` entry key.
pub const K_ENTRY_KEY_BYTES: usize = 16;
/// Maximum spilled sorted runs before compacting into a single merged run on disk.
const K_MAX_SPILL_RUNS_BEFORE_COMPACT: usize = 16;
/// Fixed per-stream read buffer size (in entries) during run compaction.
const K_COMPACT_STREAM_BUF_ENTRIES: usize = 64;

static SPILL_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Converts a `FileId` to SQLite's signed `INTEGER` primary-key sort order.
#[inline]
#[must_use]
pub const fn file_id_to_sqlite_key(id: FileId) -> (i64, i64) {
    (id.low as i64, id.high as i64)
}

/// Converts a SQLite signed `(frn_low, frn_high)` key back to a `FileId`.
#[inline]
#[must_use]
pub const fn sqlite_key_to_file_id(key: (i64, i64)) -> FileId {
    FileId::new(key.0 as u64, key.1 as u64)
}

#[inline]
fn encode_key(key: (i64, i64)) -> [u8; K_ENTRY_KEY_BYTES] {
    let mut buf = [0u8; K_ENTRY_KEY_BYTES];
    buf[0..8].copy_from_slice(&key.0.to_le_bytes());
    buf[8..16].copy_from_slice(&key.1.to_le_bytes());
    buf
}

#[inline]
fn decode_key(buf: &[u8; K_ENTRY_KEY_BYTES]) -> (i64, i64) {
    let lo = i64::from_le_bytes([
        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
    ]);
    let hi = i64::from_le_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);
    (lo, hi)
}

/// Error returned when a reconciliation spill file failed to write or read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationSpillError {
    /// Prior spill failed during discovery, so coverage is unproven.
    SpillFailed,
    /// Temporary spill file could not be opened or read.
    Io,
}

impl std::fmt::Display for ReconciliationSpillError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SpillFailed => f.write_str("reconciliation seen-set spill failed"),
            Self::Io => f.write_str("reconciliation spill I/O error"),
        }
    }
}

impl std::error::Error for ReconciliationSpillError {}

/// Resource and spill accounting captured for a reconciliation pass's seen-set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconciliationSeenMetrics {
    pub total_inserted: u64,
    pub peak_resident_entries: usize,
    pub peak_resident_bytes: usize,
    pub spill_count: u64,
    pub compaction_count: u64,
    pub peak_spill_bytes: u64,
    pub spill_failed: bool,
}

#[derive(Debug, Clone, Copy)]
struct SpillRun {
    offset_bytes: u64,
    entry_count: usize,
}

/// RAII temporary spill file that closes its handle BEFORE unlinking (required on Windows).
struct SpillFile {
    path: PathBuf,
    file: Option<File>,
    runs: Vec<SpillRun>,
    total_bytes: u64,
}

impl SpillFile {
    fn create(dir: &Path, kind: &str) -> std::io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = SPILL_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("fastfiles.recon.{kind}.{pid}.{seq}.tmp");
            let path = dir.join(name);
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        runs: Vec::new(),
                        total_bytes: 0,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique reconciliation spill file",
        ))
    }

    fn append_sorted_run(&mut self, keys: &[(i64, i64)]) -> std::io::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("spill file already closed"))?;
        let offset_bytes = file.seek(SeekFrom::End(0))?;
        let mut writer = BufWriter::with_capacity(16 * 1024, file);
        for &k in keys {
            writer.write_all(&encode_key(k))?;
        }
        writer.flush()?;
        let added_bytes = (keys.len() as u64).saturating_mul(K_ENTRY_KEY_BYTES as u64);
        self.runs.push(SpillRun {
            offset_bytes,
            entry_count: keys.len(),
        });
        self.total_bytes = offset_bytes.saturating_add(added_bytes);
        Ok(())
    }

    fn open_run_reader(&self, run: SpillRun, buf_entries: usize) -> std::io::Result<RunReader> {
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(run.offset_bytes))?;
        RunReader::new(file, run.entry_count, buf_entries)
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        // Close the OS handle first so Windows `DeleteFileW` succeeds immediately.
        let _ = self.file.take();
        let _ = std::fs::remove_file(&self.path);
    }
}

struct RunReader {
    reader: BufReader<File>,
    remaining: usize,
    buf: Vec<(i64, i64)>,
    pos: usize,
    cap_entries: usize,
}

impl RunReader {
    fn new(file: File, entry_count: usize, cap_entries: usize) -> std::io::Result<Self> {
        let cap = cap_entries.max(1);
        let mut r = Self {
            reader: BufReader::with_capacity(cap * K_ENTRY_KEY_BYTES, file),
            remaining: entry_count,
            buf: Vec::with_capacity(cap.min(entry_count)),
            pos: 0,
            cap_entries: cap,
        };
        r.refill()?;
        Ok(r)
    }

    fn refill(&mut self) -> std::io::Result<()> {
        self.buf.clear();
        self.pos = 0;
        let to_read = self.remaining.min(self.cap_entries);
        if to_read == 0 {
            return Ok(());
        }
        let mut raw = [0u8; K_ENTRY_KEY_BYTES];
        for _ in 0..to_read {
            self.reader.read_exact(&mut raw)?;
            self.buf.push(decode_key(&raw));
        }
        self.remaining -= to_read;
        Ok(())
    }

    #[inline]
    fn peek(&self) -> Option<(i64, i64)> {
        self.buf.get(self.pos).copied()
    }

    fn advance(&mut self) -> std::io::Result<()> {
        if self.pos < self.buf.len() {
            self.pos += 1;
            if self.pos >= self.buf.len() && self.remaining > 0 {
                self.refill()?;
            }
        }
        Ok(())
    }
}

/// Bounded resident + spillable seen-ID tracker for a single reconciliation pass.
pub struct ReconciliationSeenSet {
    resident_budget_bytes: usize,
    max_resident_entries: usize,
    resident: Vec<(i64, i64)>,
    spill_dir: PathBuf,
    spill_file: Option<SpillFile>,
    metrics: ReconciliationSeenMetrics,
}

impl ReconciliationSeenSet {
    #[must_use]
    pub fn new(spill_dir: PathBuf, resident_budget_bytes: usize) -> Self {
        let effective_budget = resident_budget_bytes.max(K_MIN_RECONCILIATION_SEEN_BUDGET_BYTES);
        let max_resident_entries = (effective_budget / K_ENTRY_KEY_BYTES).max(64);
        Self {
            resident_budget_bytes: effective_budget,
            max_resident_entries,
            resident: Vec::new(),
            spill_dir,
            spill_file: None,
            metrics: ReconciliationSeenMetrics::default(),
        }
    }

    #[inline]
    #[must_use]
    pub fn resident_budget_bytes(&self) -> usize {
        self.resident_budget_bytes
    }

    #[inline]
    #[must_use]
    pub fn max_resident_entries(&self) -> usize {
        self.max_resident_entries
    }

    #[inline]
    #[must_use]
    pub fn metrics(&self) -> ReconciliationSeenMetrics {
        self.metrics
    }

    #[inline]
    #[must_use]
    pub fn spill_failed(&self) -> bool {
        self.metrics.spill_failed
    }

    /// Inserts an observed `FileId`. Returns `false` if disk spilling failed (in which
    /// case the pass MUST be treated as incomplete and must not prune).
    pub fn insert(&mut self, id: FileId) -> bool {
        if self.metrics.spill_failed {
            return false;
        }
        self.metrics.total_inserted = self.metrics.total_inserted.saturating_add(1);
        if self.resident.len() >= self.max_resident_entries {
            self.compact_or_spill_resident();
            if self.metrics.spill_failed {
                return false;
            }
        }
        if self.resident.capacity() == 0 {
            self.resident.reserve(self.max_resident_entries.min(1024));
        }
        self.resident.push(file_id_to_sqlite_key(id));
        let cur_len = self.resident.len();
        if cur_len > self.metrics.peak_resident_entries {
            self.metrics.peak_resident_entries = cur_len;
            self.metrics.peak_resident_bytes = cur_len.saturating_mul(K_ENTRY_KEY_BYTES);
        }
        true
    }

    /// Clears all resident and spilled data immediately, unlinking any temp file.
    pub fn clear(&mut self) {
        self.resident.clear();
        self.resident.shrink_to_fit();
        self.spill_file = None;
    }

    fn compact_or_spill_resident(&mut self) {
        self.resident.sort_unstable();
        self.resident.dedup();
        // If deduplication freed at least 25% of the resident budget, stay in RAM.
        if self.resident.len() <= (self.max_resident_entries * 3) / 4 {
            return;
        }
        if self.spill_resident_run().is_err() {
            self.metrics.spill_failed = true;
            self.resident.clear();
            self.spill_file = None;
            return;
        }
        self.resident.clear();

        if self
            .spill_file
            .as_ref()
            .is_some_and(|sf| sf.runs.len() >= K_MAX_SPILL_RUNS_BEFORE_COMPACT)
            && self.compact_spill_runs().is_err()
        {
            self.metrics.spill_failed = true;
            self.spill_file = None;
        }
    }

    fn spill_resident_run(&mut self) -> std::io::Result<()> {
        if self.spill_file.is_none() {
            self.spill_file = Some(SpillFile::create(&self.spill_dir, "seen")?);
        }
        let sf = self.spill_file.as_mut().expect("created above");
        sf.append_sorted_run(&self.resident)?;
        self.metrics.spill_count = self.metrics.spill_count.saturating_add(1);
        if sf.total_bytes > self.metrics.peak_spill_bytes {
            self.metrics.peak_spill_bytes = sf.total_bytes;
        }
        Ok(())
    }

    fn compact_spill_runs(&mut self) -> std::io::Result<()> {
        let old_sf = self
            .spill_file
            .take()
            .ok_or_else(|| std::io::Error::other("missing spill file for compaction"))?;
        let old_bytes = old_sf.total_bytes;

        let mut new_sf = SpillFile::create(&self.spill_dir, "seen")?;
        let merged_count = {
            let mut readers: Vec<RunReader> = Vec::with_capacity(old_sf.runs.len());
            for &run in &old_sf.runs {
                readers.push(old_sf.open_run_reader(run, K_COMPACT_STREAM_BUF_ENTRIES)?);
            }
            let out_file = new_sf
                .file
                .as_mut()
                .ok_or_else(|| std::io::Error::other("compaction output closed"))?;
            let mut writer = BufWriter::with_capacity(16 * 1024, out_file);
            let mut last_written: Option<(i64, i64)> = None;
            let mut written_entries = 0usize;
            loop {
                let mut min_key: Option<(i64, i64)> = None;
                for r in &readers {
                    if let Some(k) = r.peek()
                        && min_key.is_none_or(|cur| k < cur)
                    {
                        min_key = Some(k);
                    }
                }
                let Some(next_key) = min_key else {
                    break;
                };
                for r in &mut readers {
                    if r.peek() == Some(next_key) {
                        r.advance()?;
                    }
                }
                if last_written != Some(next_key) {
                    writer.write_all(&encode_key(next_key))?;
                    last_written = Some(next_key);
                    written_entries += 1;
                }
            }
            writer.flush()?;
            written_entries
        };

        let new_bytes = (merged_count as u64).saturating_mul(K_ENTRY_KEY_BYTES as u64);
        new_sf.runs.push(SpillRun {
            offset_bytes: 0,
            entry_count: merged_count,
        });
        new_sf.total_bytes = new_bytes;

        let combined_peak = old_bytes.saturating_add(new_bytes);
        if combined_peak > self.metrics.peak_spill_bytes {
            self.metrics.peak_spill_bytes = combined_peak;
        }
        self.metrics.compaction_count = self.metrics.compaction_count.saturating_add(1);
        // Drop `old_sf` now (after all `RunReader`s over it were dropped) to reclaim disk space.
        drop(old_sf);
        self.spill_file = Some(new_sf);
        Ok(())
    }

    /// Consumes this set and returns a sorted merge cursor matching SQLite's
    /// `(frn_low ASC, frn_high ASC)` order. Returns an error if spilling failed
    /// or opening spill readers fails.
    pub fn into_sorted_cursor(
        mut self,
    ) -> Result<ReconciliationSeenCursor, ReconciliationSpillError> {
        if self.metrics.spill_failed {
            return Err(ReconciliationSpillError::SpillFailed);
        }
        self.resident.sort_unstable();
        self.resident.dedup();
        let metrics = self.metrics;

        let Some(spill_file) = self.spill_file.take() else {
            return Ok(ReconciliationSeenCursor {
                resident: self.resident,
                resident_pos: 0,
                readers: Vec::new(),
                _spill_file: None,
                metrics,
            });
        };

        // Bound per-run reader buffers so total merge memory stays within budget.
        let run_count = spill_file.runs.len().max(1);
        let reader_budget_entries = (self.max_resident_entries / (run_count + 1)).clamp(32, 512);
        let mut readers = Vec::with_capacity(spill_file.runs.len());
        for &run in &spill_file.runs {
            let reader = spill_file
                .open_run_reader(run, reader_budget_entries)
                .map_err(|_| ReconciliationSpillError::Io)?;
            readers.push(reader);
        }

        Ok(ReconciliationSeenCursor {
            resident: self.resident,
            resident_pos: 0,
            readers,
            _spill_file: Some(spill_file),
            metrics,
        })
    }
}

/// Single-pass sorted cursor over a frozen [`ReconciliationSeenSet`].
///
/// Dropping the cursor releases all file handles and unlinks any temporary spill file.
pub struct ReconciliationSeenCursor {
    resident: Vec<(i64, i64)>,
    resident_pos: usize,
    readers: Vec<RunReader>,
    // Field order matters: `readers` drop BEFORE `_spill_file` so Windows closes all
    // read handles before `_spill_file`'s `Drop` calls `remove_file`.
    _spill_file: Option<SpillFile>,
    metrics: ReconciliationSeenMetrics,
}

impl ReconciliationSeenCursor {
    #[inline]
    #[must_use]
    pub fn metrics(&self) -> ReconciliationSeenMetrics {
        self.metrics
    }

    /// Checks whether `id` was observed, assuming callers supply IDs in strictly
    /// ascending SQLite `(frn_low as i64, frn_high as i64)` order.
    pub fn contains_ordered(&mut self, id: FileId) -> Result<bool, ReconciliationSpillError> {
        let target = file_id_to_sqlite_key(id);
        // Fast path: resident-only (no spill runs).
        if self.readers.is_empty() {
            while let Some(&cur) = self.resident.get(self.resident_pos) {
                if cur < target {
                    self.resident_pos += 1;
                } else {
                    return Ok(cur == target);
                }
            }
            return Ok(false);
        }

        // Advance resident slice up to `target`.
        let mut found = false;
        while let Some(&cur) = self.resident.get(self.resident_pos) {
            if cur < target {
                self.resident_pos += 1;
            } else {
                if cur == target {
                    found = true;
                }
                break;
            }
        }

        // Advance every spilled run reader up to `target` (keeps all streams synchronized
        // in strictly ascending key order with zero backtracking).
        for reader in &mut self.readers {
            while let Some(cur) = reader.peek() {
                if cur < target {
                    reader.advance().map_err(|_| ReconciliationSpillError::Io)?;
                } else {
                    if cur == target {
                        found = true;
                    }
                    break;
                }
            }
        }
        Ok(found)
    }
}

/// Bounded removal-staging queue that keeps at most one removal chunk in RAM and
/// spills any excess `FileId`s sequentially to an RAII temporary file so full
/// enumeration completes before deletion begins without volume-sized RAM growth.
pub struct ReconciliationRemovalSpill {
    spill_dir: PathBuf,
    max_resident_ids: usize,
    resident: Vec<FileId>,
    resident_read_pos: usize,
    spill_file: Option<SpillFile>,
    spill_writer: Option<BufWriter<File>>,
    spill_reader: Option<BufReader<File>>,
    spilled_count: usize,
    spilled_read_remaining: usize,
    total_staged: usize,
    peak_resident_ids: usize,
    peak_spill_bytes: u64,
}

impl ReconciliationRemovalSpill {
    #[must_use]
    pub fn new(spill_dir: PathBuf, max_resident_ids: usize) -> Self {
        let cap = max_resident_ids.max(64);
        Self {
            spill_dir,
            max_resident_ids: cap,
            resident: Vec::new(),
            resident_read_pos: 0,
            spill_file: None,
            spill_writer: None,
            spill_reader: None,
            spilled_count: 0,
            spilled_read_remaining: 0,
            total_staged: 0,
            peak_resident_ids: 0,
            peak_spill_bytes: 0,
        }
    }

    #[inline]
    #[must_use]
    pub fn total_staged(&self) -> usize {
        self.total_staged
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_staged == 0
    }

    #[inline]
    #[must_use]
    pub fn peak_resident_ids(&self) -> usize {
        self.peak_resident_ids
    }

    #[inline]
    #[must_use]
    pub fn peak_resident_bytes(&self) -> usize {
        self.peak_resident_ids.saturating_mul(K_ENTRY_KEY_BYTES)
    }

    #[inline]
    #[must_use]
    pub fn peak_spill_bytes(&self) -> u64 {
        self.peak_spill_bytes
    }

    /// Stages `id` for removal. Spills to disk if resident chunk capacity is full.
    pub fn push(&mut self, id: FileId) -> std::io::Result<()> {
        if self.spill_writer.is_none() && self.resident.len() < self.max_resident_ids {
            self.resident.push(id);
            if self.resident.len() > self.peak_resident_ids {
                self.peak_resident_ids = self.resident.len();
            }
            self.total_staged += 1;
            return Ok(());
        }

        if self.spill_writer.is_none() {
            let mut sf = SpillFile::create(&self.spill_dir, "rm")?;
            let file = sf
                .file
                .take()
                .ok_or_else(|| std::io::Error::other("missing removal spill handle"))?;
            self.spill_file = Some(sf);
            self.spill_writer = Some(BufWriter::with_capacity(16 * 1024, file));
        }
        let writer = self.spill_writer.as_mut().expect("initialized above");
        writer.write_all(&encode_key(file_id_to_sqlite_key(id)))?;
        self.spilled_count += 1;
        self.total_staged += 1;
        let bytes = (self.spilled_count as u64).saturating_mul(K_ENTRY_KEY_BYTES as u64);
        if bytes > self.peak_spill_bytes {
            self.peak_spill_bytes = bytes;
        }
        Ok(())
    }

    /// Switches from staging mode to sequential chunk reading.
    pub fn finish_staging(&mut self) -> std::io::Result<()> {
        if let Some(mut writer) = self.spill_writer.take() {
            writer.flush()?;
            drop(writer);
            let sf = self
                .spill_file
                .as_ref()
                .ok_or_else(|| std::io::Error::other("missing removal spill file"))?;
            let file = File::open(&sf.path)?;
            self.spill_reader = Some(BufReader::with_capacity(16 * 1024, file));
            self.spilled_read_remaining = self.spilled_count;
        }
        Ok(())
    }

    /// Reads up to `chunk_rows` staged `FileId`s into `out`.
    /// Returns `Ok(true)` if `out` is non-empty, `Ok(false)` when exhausted.
    pub fn next_chunk(
        &mut self,
        out: &mut Vec<FileId>,
        chunk_rows: usize,
    ) -> std::io::Result<bool> {
        out.clear();
        let target = chunk_rows.max(1);
        while out.len() < target && self.resident_read_pos < self.resident.len() {
            out.push(self.resident[self.resident_read_pos]);
            self.resident_read_pos += 1;
        }
        if self.resident_read_pos >= self.resident.len() && !self.resident.is_empty() {
            self.resident.clear();
            self.resident.shrink_to_fit();
            self.resident_read_pos = 0;
        }
        if out.len() < target
            && let Some(reader) = self.spill_reader.as_mut()
        {
            let mut raw = [0u8; K_ENTRY_KEY_BYTES];
            while out.len() < target && self.spilled_read_remaining > 0 {
                reader.read_exact(&mut raw)?;
                out.push(sqlite_key_to_file_id(decode_key(&raw)));
                self.spilled_read_remaining -= 1;
            }
            if self.spilled_read_remaining == 0 {
                // Close reader handle and unlink spill file early as soon as drained.
                self.spill_reader = None;
                self.spill_file = None;
            }
        }
        Ok(!out.is_empty())
    }
}

impl Drop for ReconciliationRemovalSpill {
    fn drop(&mut self) {
        // Ensure writer/reader handles drop BEFORE `spill_file` unlinks the file on Windows.
        self.spill_writer = None;
        self.spill_reader = None;
        self.spill_file = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    fn count_recon_temp_files(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with("fastfiles.recon.")
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn resident_seen_set_matches_sqlite_signed_order_including_high_bits() {
        let tmp = TempDir::new().expect("tempdir");
        let mut set = ReconciliationSeenSet::new(tmp.path().to_path_buf(), 64 * 1024);
        let ids = [
            FileId::new(100, 0),
            FileId::new(u64::MAX, 0), // signed i64 = -1 (sorts BEFORE 0!)
            FileId::new(u64::MAX - 5, 2),
            FileId::new(5, 0),
            FileId::new(5, 0), // duplicate
            FileId::new(5, u64::MAX),
            FileId::new(5, 1),
        ];
        for id in ids {
            assert!(set.insert(id));
        }
        assert_eq!(set.metrics().spill_count, 0);
        let mut cursor = set.into_sorted_cursor().expect("cursor");

        let mut all_probes: Vec<FileId> = ids.to_vec();
        all_probes.push(FileId::new(0, 0));
        all_probes.push(FileId::new(99, 0));
        all_probes.push(FileId::new(u64::MAX - 1, 0));
        all_probes.sort_by_key(|&id| file_id_to_sqlite_key(id));
        all_probes.dedup();

        let expected: BTreeSet<(i64, i64)> =
            ids.iter().map(|&id| file_id_to_sqlite_key(id)).collect();
        for probe in all_probes {
            let got = cursor.contains_ordered(probe).expect("contains");
            assert_eq!(
                got,
                expected.contains(&file_id_to_sqlite_key(probe)),
                "mismatch for {probe:?}"
            );
        }
        drop(cursor);
        assert_eq!(count_recon_temp_files(tmp.path()), 0);
    }

    #[test]
    fn spilled_seen_set_bounds_resident_memory_compacts_runs_and_cleans_temp_files() {
        let tmp = TempDir::new().expect("tempdir");
        // Tiny 2 KiB resident budget (128 entries) -> forces many spills and compaction!
        let budget = 2 * 1024;
        let mut set = ReconciliationSeenSet::new(tmp.path().to_path_buf(), budget);

        let mut expected = BTreeSet::new();
        // Insert 6,000 IDs out of order with duplicates and high-bit keys.
        for i in 0..6_000u64 {
            let id = if i % 7 == 0 {
                FileId::new(u64::MAX - i, i % 3)
            } else {
                FileId::new((i.wrapping_mul(2654435761)) & 0xFFFF_FFFF, i % 2)
            };
            assert!(set.insert(id));
            if i % 5 == 0 {
                assert!(set.insert(id)); // duplicate
            }
            expected.insert(file_id_to_sqlite_key(id));
        }

        let metrics = set.metrics();
        assert!(
            metrics.peak_resident_bytes <= budget,
            "peak_resident_bytes {} exceeded budget {}",
            metrics.peak_resident_bytes,
            budget
        );
        assert!(metrics.spill_count >= 16, "expected multi-run spills");
        assert!(metrics.compaction_count >= 1, "expected run compaction");
        assert!(metrics.peak_spill_bytes > 0);
        assert_eq!(count_recon_temp_files(tmp.path()), 1);

        let mut cursor = set.into_sorted_cursor().expect("cursor");
        let mut probes: Vec<(i64, i64)> = expected.iter().copied().collect();
        // Add unseen probes interleaved across the keyspace.
        for i in 0..500i64 {
            probes.push((-10_000 + i * 37, 0));
            probes.push((10_000 + i * 97, 0));
        }
        probes.sort_unstable();
        probes.dedup();

        for key in probes {
            let id = sqlite_key_to_file_id(key);
            assert_eq!(
                cursor.contains_ordered(id).expect("ordered lookup"),
                expected.contains(&key),
                "mismatch for key {key:?}"
            );
        }
        drop(cursor);
        assert_eq!(count_recon_temp_files(tmp.path()), 0);
    }

    #[test]
    fn spill_io_failure_marks_set_failed_rather_than_dropping_coverage() {
        let tmp = TempDir::new().expect("tempdir");
        let nonexistent_dir = tmp.path().join("does_not_exist_subdir");
        let mut set = ReconciliationSeenSet::new(nonexistent_dir, 1024);
        let mut failed = false;
        for i in 1..=200u64 {
            if !set.insert(FileId::from_ntfs(i)) {
                failed = true;
                break;
            }
        }
        assert!(failed);
        assert!(set.spill_failed());
        assert!(set.into_sorted_cursor().is_err());
    }

    #[test]
    fn removal_spill_bounds_memory_roundtrips_all_chunks_and_cleans_up() {
        let tmp = TempDir::new().expect("tempdir");
        let mut spill = ReconciliationRemovalSpill::new(tmp.path().to_path_buf(), 128);
        for i in 0..1_000u64 {
            spill.push(FileId::from_ntfs(1000 + i)).expect("push");
        }
        assert_eq!(spill.total_staged(), 1_000);
        assert_eq!(spill.peak_resident_ids(), 128);
        assert!(spill.peak_spill_bytes() > 0);
        assert_eq!(count_recon_temp_files(tmp.path()), 1);

        spill.finish_staging().expect("finish staging");
        let mut got = Vec::new();
        let mut chunk = Vec::new();
        while spill.next_chunk(&mut chunk, 128).expect("next chunk") {
            assert!(chunk.len() <= 128);
            got.extend_from_slice(&chunk);
        }
        assert_eq!(got.len(), 1_000);
        for (idx, fid) in got.iter().enumerate() {
            assert_eq!(*fid, FileId::from_ntfs(1000 + idx as u64));
        }
        assert_eq!(count_recon_temp_files(tmp.path()), 0);
    }
}
