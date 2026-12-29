//! Bounded, spillable sorted-run membership and removal-staging structures for
//! volume reconciliation (B3–B4).
//!
//! Keys are ordered strictly by SQLite's signed `(frn_low as i64, frn_high as i64)`
//! primary-key B-tree order so membership checks merge in a single O(N) pass against
//! keyset-paginated `entries` scans with bounded resident working memory.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::identity::FileId;

/// Default resident tracking budget per active reconciliation pass (4 MiB = 262,144 IDs).
pub const K_DEFAULT_RECONCILIATION_SEEN_BUDGET_BYTES: usize = 4 * 1024 * 1024;
/// Minimum configurable resident tracking budget (1 KiB = 64 IDs).
pub const K_MIN_RECONCILIATION_SEEN_BUDGET_BYTES: usize = 1024;
/// Bytes per serialized `(i64, i64)` entry key.
pub const K_ENTRY_KEY_BYTES: usize = 16;
/// Runs of one level that are merged together into a run of the next level.
const K_MERGE_FAN_IN: usize = 16;
/// Most runs the final cursor keeps open at once.
const K_MAX_CURSOR_READERS: usize = 32;
/// Read buffer (in entries) of each merge input: 8 KiB, so 128 KiB for a full merge.
const K_MERGE_STREAM_BUF_ENTRIES: usize = 512;
const K_RUN_WRITE_BUF_BYTES: usize = 64 * 1024;
/// Merged entries between checks for a superseded pass.
const K_CANCEL_CHECK_ENTRIES: usize = 4096;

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

/// Point at which a [`ReconciliationSpillHook`] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationSpillStage {
    /// Before a sorted run is written.
    WriteRun,
    /// After merge inputs are open and before any output is written.
    MergeRuns,
}

/// Test hook that can pause spill work or make it fail. It never runs under an engine lock.
pub type ReconciliationSpillHook =
    Arc<dyn Fn(ReconciliationSpillStage) -> std::io::Result<()> + Send + Sync>;

/// Resource and spill accounting captured for a reconciliation pass's seen-set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconciliationSeenMetrics {
    pub total_inserted: u64,
    pub peak_resident_entries: usize,
    pub peak_resident_bytes: usize,
    pub spill_count: u64,
    pub compaction_count: u64,
    /// High water of live scratch files, including merge inputs and output together.
    pub peak_spill_bytes: u64,
    /// Cumulative bytes written to scratch by spills and merges.
    pub written_bytes: u64,
    /// Cumulative bytes read back by merges. The final cursor reads each surviving record once more.
    pub merge_read_bytes: u64,
    pub peak_open_readers: usize,
    pub spill_failed: bool,
}

/// RAII temporary spill file that closes its handle BEFORE unlinking (required on Windows).
struct SpillFile {
    path: PathBuf,
    file: Option<File>,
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
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        // Close the OS handle first so Windows `DeleteFileW` succeeds immediately.
        let _ = self.file.take();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One sorted, duplicate-free run in its own scratch file. The file is only open while it is read.
struct SortedRun {
    file: SpillFile,
    entries: u64,
    level: u32,
}

impl SortedRun {
    /// Writes keys supplied by `next` in ascending order.
    fn write(
        dir: &Path,
        level: u32,
        mut next: impl FnMut() -> std::io::Result<Option<(i64, i64)>>,
    ) -> std::io::Result<Self> {
        let mut file = SpillFile::create(dir, "seen")?;
        let out = file.file.take().expect("just created");
        let mut writer = BufWriter::with_capacity(K_RUN_WRITE_BUF_BYTES, out);
        let mut entries = 0u64;
        while let Some(key) = next()? {
            writer.write_all(&encode_key(key))?;
            entries += 1;
        }
        writer.flush()?;
        Ok(Self {
            file,
            entries,
            level,
        })
    }

    fn bytes(&self) -> u64 {
        self.entries.saturating_mul(K_ENTRY_KEY_BYTES as u64)
    }

    fn open_reader(&self, buf_entries: usize) -> std::io::Result<RunReader> {
        RunReader::new(File::open(&self.file.path)?, self.entries, buf_entries)
    }
}

struct RunReader {
    file: File,
    remaining: u64,
    raw: Vec<u8>,
    pos: usize,
    cap_bytes: usize,
}

impl RunReader {
    fn new(file: File, entry_count: u64, cap_entries: usize) -> std::io::Result<Self> {
        let mut reader = Self {
            file,
            remaining: entry_count,
            raw: Vec::new(),
            pos: 0,
            cap_bytes: cap_entries.max(1) * K_ENTRY_KEY_BYTES,
        };
        reader.refill()?;
        Ok(reader)
    }

    fn refill(&mut self) -> std::io::Result<()> {
        let wanted = self
            .remaining
            .min((self.cap_bytes / K_ENTRY_KEY_BYTES) as u64) as usize;
        self.pos = 0;
        self.raw.resize(wanted * K_ENTRY_KEY_BYTES, 0);
        self.file.read_exact(&mut self.raw)?;
        self.remaining -= wanted as u64;
        Ok(())
    }

    #[inline]
    fn peek(&self) -> Option<(i64, i64)> {
        self.raw[self.pos..]
            .first_chunk::<K_ENTRY_KEY_BYTES>()
            .map(decode_key)
    }

    fn advance(&mut self) -> std::io::Result<()> {
        if self.pos < self.raw.len() {
            self.pos += K_ENTRY_KEY_BYTES;
            if self.pos >= self.raw.len() && self.remaining > 0 {
                self.refill()?;
            }
        }
        Ok(())
    }
}

/// Bounded resident + spillable seen-ID tracker for a single reconciliation pass.
///
/// Runs are merged [`K_MERGE_FAN_IN`] at a time, and only with runs of the same level. A record is
/// therefore rewritten once per level, which is logarithmic in the number of runs, and at most
/// `K_MERGE_FAN_IN - 1` runs wait on each level.
pub struct ReconciliationSeenSet {
    resident_budget_bytes: usize,
    max_resident_entries: usize,
    resident: Vec<(i64, i64)>,
    spill_dir: PathBuf,
    runs: Vec<SortedRun>,
    live_spill_bytes: u64,
    cancelled: Arc<AtomicBool>,
    hook: Option<ReconciliationSpillHook>,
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
            runs: Vec::new(),
            live_spill_bytes: 0,
            cancelled: Arc::new(AtomicBool::new(false)),
            hook: None,
            metrics: ReconciliationSeenMetrics::default(),
        }
    }

    /// Installs a test hook around spill work.
    pub fn set_spill_hook(&mut self, hook: Option<ReconciliationSpillHook>) {
        self.hook = hook;
    }

    /// Setting this flag makes a running merge stop early. The set then counts as failed.
    #[must_use]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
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

    /// Clears all resident and spilled data immediately, unlinking any temp files.
    pub fn clear(&mut self) {
        self.resident = Vec::new();
        self.runs.clear();
        self.live_spill_bytes = 0;
    }

    fn compact_or_spill_resident(&mut self) {
        self.resident.sort_unstable();
        self.resident.dedup();
        // If deduplication freed at least 25% of the resident budget, stay in RAM.
        if self.resident.len() <= (self.max_resident_entries * 3) / 4 {
            return;
        }
        if self
            .spill_resident_run()
            .and_then(|()| self.merge_full_levels())
            .is_err()
        {
            self.metrics.spill_failed = true;
            self.clear();
        }
    }

    fn run_hook(&self, stage: ReconciliationSpillStage) -> std::io::Result<()> {
        if let Some(hook) = &self.hook {
            hook(stage)?;
        }
        if self.cancelled.load(Ordering::Acquire) {
            return Err(std::io::Error::other("reconciliation pass was superseded"));
        }
        Ok(())
    }

    fn note_run_written(&mut self, run: &SortedRun) {
        self.live_spill_bytes = self.live_spill_bytes.saturating_add(run.bytes());
        self.metrics.written_bytes = self.metrics.written_bytes.saturating_add(run.bytes());
        self.metrics.peak_spill_bytes = self.metrics.peak_spill_bytes.max(self.live_spill_bytes);
    }

    fn spill_resident_run(&mut self) -> std::io::Result<()> {
        self.run_hook(ReconciliationSpillStage::WriteRun)?;
        let mut keys = self.resident.iter().copied();
        let run = SortedRun::write(&self.spill_dir, 0, || Ok(keys.next()))?;
        self.resident.clear();
        self.note_run_written(&run);
        self.runs.push(run);
        self.metrics.spill_count = self.metrics.spill_count.saturating_add(1);
        Ok(())
    }

    /// Merges upwards while any level holds a full group.
    fn merge_full_levels(&mut self) -> std::io::Result<()> {
        let mut level = 0;
        while self.runs.iter().filter(|r| r.level == level).count() >= K_MERGE_FAN_IN {
            let (group, rest) = std::mem::take(&mut self.runs)
                .into_iter()
                .partition(|r| r.level == level);
            self.runs = rest;
            self.merge_group(group, level + 1)?;
            level += 1;
        }
        Ok(())
    }

    fn merge_group(&mut self, group: Vec<SortedRun>, level: u32) -> std::io::Result<()> {
        let mut readers = group
            .iter()
            .map(|run| run.open_reader(K_MERGE_STREAM_BUF_ENTRIES))
            .collect::<std::io::Result<Vec<_>>>()?;
        self.metrics.peak_open_readers = self.metrics.peak_open_readers.max(readers.len());
        self.run_hook(ReconciliationSpillStage::MergeRuns)?;

        let cancelled = &self.cancelled;
        let mut until_cancel_check = K_CANCEL_CHECK_ENTRIES;
        let merged = SortedRun::write(&self.spill_dir, level, || {
            until_cancel_check -= 1;
            if until_cancel_check == 0 {
                until_cancel_check = K_CANCEL_CHECK_ENTRIES;
                if cancelled.load(Ordering::Acquire) {
                    return Err(std::io::Error::other("reconciliation pass was superseded"));
                }
            }
            let Some(key) = readers.iter().filter_map(RunReader::peek).min() else {
                return Ok(None);
            };
            for reader in &mut readers {
                if reader.peek() == Some(key) {
                    reader.advance()?;
                }
            }
            Ok(Some(key))
        })?;
        drop(readers);

        let input_bytes: u64 = group.iter().map(SortedRun::bytes).sum();
        self.note_run_written(&merged);
        self.metrics.merge_read_bytes = self.metrics.merge_read_bytes.saturating_add(input_bytes);
        self.metrics.compaction_count = self.metrics.compaction_count.saturating_add(1);
        // Unlinks the inputs now that their readers are closed.
        drop(group);
        self.live_spill_bytes = self.live_spill_bytes.saturating_sub(input_bytes);
        self.runs.push(merged);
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
        // Several partly filled levels can exceed the reader budget, so fold the smallest runs first.
        while self.runs.len() > K_MAX_CURSOR_READERS {
            self.runs.sort_by_key(|run| run.entries);
            let rest = self.runs.split_off(K_MERGE_FAN_IN);
            let group = std::mem::replace(&mut self.runs, rest);
            let level = group.iter().map(|r| r.level).max().unwrap_or(0) + 1;
            self.merge_group(group, level)
                .map_err(|_| ReconciliationSpillError::Io)?;
        }
        self.resident.sort_unstable();
        self.resident.dedup();

        // Bound per-run reader buffers so total merge memory stays within budget.
        let reader_budget_entries =
            (self.max_resident_entries / (self.runs.len() + 1)).clamp(32, 512);
        let readers = self
            .runs
            .iter()
            .map(|run| run.open_reader(reader_budget_entries))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|_| ReconciliationSpillError::Io)?;
        self.metrics.peak_open_readers = self.metrics.peak_open_readers.max(readers.len());

        Ok(ReconciliationSeenCursor {
            resident: self.resident,
            resident_pos: 0,
            readers,
            _runs: self.runs,
            metrics: self.metrics,
        })
    }
}

/// Single-pass sorted cursor over a frozen [`ReconciliationSeenSet`].
///
/// Dropping the cursor releases all file handles and unlinks any temporary spill files.
pub struct ReconciliationSeenCursor {
    resident: Vec<(i64, i64)>,
    resident_pos: usize,
    readers: Vec<RunReader>,
    // Field order matters: `readers` drop BEFORE `_runs` so Windows closes all read handles before
    // each run's file is removed.
    _runs: Vec<SortedRun>,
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
        assert!((1..=2 * K_MERGE_FAN_IN).contains(&count_recon_temp_files(tmp.path())));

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

    /// Distinct, interleaved keys that include high-bit values.
    fn spread_id(i: u64) -> FileId {
        FileId::new(i.wrapping_mul(0x9E37_79B9_7F4A_7C15), i % 3)
    }

    #[test]
    fn b6_run_counts_match_an_exact_oracle_with_logarithmic_rewrites() {
        const K_RUN: u64 = 64;
        for runs in [16u64, 31, 46, 91, 300, 600] {
            let tmp = TempDir::new().expect("tempdir");
            let mut set = ReconciliationSeenSet::new(tmp.path().to_path_buf(), 1024);
            let total = runs * K_RUN + 1;
            let expected: BTreeSet<(i64, i64)> = (0..total)
                .map(|i| file_id_to_sqlite_key(spread_id(i)))
                .collect();
            for i in 0..total {
                assert!(set.insert(spread_id(i)));
            }
            let metrics = set.metrics();
            assert_eq!(metrics.spill_count, runs);
            // Each record is written once when spilled and at most once per merge level.
            let levels = (runs as f64).log(K_MERGE_FAN_IN as f64).floor() as u64;
            let input_bytes = runs * K_RUN * K_ENTRY_KEY_BYTES as u64;
            assert!(
                metrics.written_bytes <= input_bytes * (1 + levels),
                "runs={runs} written={} input={input_bytes}",
                metrics.written_bytes
            );
            assert!(metrics.merge_read_bytes <= input_bytes * levels);
            assert!(metrics.peak_spill_bytes <= 2 * input_bytes);
            assert!(metrics.peak_resident_bytes <= 1024);

            let mut cursor = set.into_sorted_cursor().expect("cursor");
            assert!(cursor.metrics().peak_open_readers <= K_MAX_CURSOR_READERS);
            let mut probes: Vec<(i64, i64)> = expected.iter().copied().collect();
            probes.extend((total..total + 500).map(|i| file_id_to_sqlite_key(spread_id(i))));
            probes.sort_unstable();
            for key in probes {
                assert_eq!(
                    cursor
                        .contains_ordered(sqlite_key_to_file_id(key))
                        .expect("lookup"),
                    expected.contains(&key)
                );
            }
            drop(cursor);
            assert_eq!(count_recon_temp_files(tmp.path()), 0);
        }
    }

    #[test]
    fn b6_failed_or_cancelled_merge_never_yields_a_cursor() {
        for cancel in [false, true] {
            let tmp = TempDir::new().expect("tempdir");
            let mut set = ReconciliationSeenSet::new(tmp.path().to_path_buf(), 1024);
            let flag = set.cancel_flag();
            set.set_spill_hook(Some(Arc::new(move |stage| {
                if stage != ReconciliationSpillStage::MergeRuns {
                    return Ok(());
                }
                if cancel {
                    flag.store(true, Ordering::Release);
                    Ok(())
                } else {
                    Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
                }
            })));
            let accepted = (0..5_000).take_while(|&i| set.insert(spread_id(i))).count();
            // The sixteenth run triggers the first merge.
            assert_eq!(accepted, 16 * 64);
            assert!(set.spill_failed());
            assert_eq!(count_recon_temp_files(tmp.path()), 0, "scratch is released");
            assert!(set.into_sorted_cursor().is_err());
        }
    }
}
