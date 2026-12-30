//! Durable single-writer SQLite WAL + FTS5 index store (`user_version = 3`).

use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::c_int;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::entry_record::{
    EntryChange, EntryChangeKind, EntryFieldMask, EntryRecord, FolderAggregateResult,
    FolderAggregateTraversalStats,
};
use crate::fold_classification::{
    current_windows_os_build, host_fold_signature, name_requires_candidate_side_set,
};
use crate::identity::{EntryKey, FileId, VolumeKey, VolumeRowId};
use crate::read_session::{StoreReadSession, StoreReadSessionOptions};

pub const K_CURRENT_SCHEMA_VERSION: i32 = 3;
pub const K_CANDIDATE_FALLBACK_CAP: usize = 16384;
const K_MAX_FOLDER_AGGREGATE_DEPTH: usize = 4096;
const K_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const K_MMAP_SIZE_BYTES: i64 = 268_435_456; // 256 MiB
const K_MAINTENANCE_PROGRESS_OPS_PER_CHECK: c_int = 100;

const K_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS volumes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  volume_guid BLOB NOT NULL,
  serial_number INTEGER NOT NULL,
  available INTEGER NOT NULL DEFAULT 1,
  last_seen_time INTEGER NOT NULL DEFAULT 0,
  journal_id INTEGER,
  resume_usn INTEGER NOT NULL DEFAULT 0,
  scan_cursor BLOB,
  scan_complete INTEGER NOT NULL DEFAULT 0,
  last_reconciliation_time INTEGER NOT NULL DEFAULT 0,
  recovery_pending INTEGER NOT NULL DEFAULT 0,
  scanned_rules TEXT,
  UNIQUE(volume_guid, serial_number)
);
CREATE TABLE IF NOT EXISTS entries (
  volume_id INTEGER NOT NULL REFERENCES volumes(id),
  frn_low INTEGER NOT NULL,
  frn_high INTEGER NOT NULL DEFAULT 0,
  parent_frn_low INTEGER NOT NULL,
  parent_frn_high INTEGER NOT NULL DEFAULT 0,
  name TEXT NOT NULL,
  size_bytes INTEGER NOT NULL DEFAULT 0,
  allocated_size_bytes INTEGER,
  creation_time INTEGER NOT NULL DEFAULT 0,
  last_modified_time INTEGER NOT NULL DEFAULT 0,
  last_access_time INTEGER NOT NULL DEFAULT 0,
  attributes INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (volume_id, frn_low, frn_high)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_entries_parent ON entries(volume_id, parent_frn_low, parent_frn_high);
CREATE TABLE IF NOT EXISTS store_maintenance_meta (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  last_vacuum_time INTEGER NOT NULL DEFAULT 0,
  last_vacuum_size_bytes INTEGER NOT NULL DEFAULT 0,
  compact_mutation_seq INTEGER NOT NULL DEFAULT 0
);";

const K_MIGRATE_V1_TO_V2_SQL: &str = "ALTER TABLE entries ADD COLUMN allocated_size_bytes INTEGER;";

const K_SCHEMA_V3_SQL: &str = "
CREATE TABLE IF NOT EXISTS entry_name_index_map (
  volume_id INTEGER NOT NULL,
  frn_low INTEGER NOT NULL,
  frn_high INTEGER NOT NULL DEFAULT 0,
  term_rowid INTEGER PRIMARY KEY,
  UNIQUE(volume_id, frn_low, frn_high)
);
CREATE VIRTUAL TABLE IF NOT EXISTS entry_name_terms USING fts5(
  name_folded, tokenize=\"trigram case_sensitive 1\");
CREATE TABLE IF NOT EXISTS entry_name_exceptions (
  term_rowid INTEGER PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS entry_name_index_meta (
  volume_id INTEGER PRIMARY KEY,
  state INTEGER NOT NULL DEFAULT 0,
  fold_signature INTEGER NOT NULL DEFAULT 0,
  os_build TEXT NOT NULL DEFAULT ''
);";

// Testing seam state (mirrors Store.cpp). Production code never arms these.
/// Declares process-wide test knobs. This crate's own unit tests run in parallel in one process, so
/// there each test thread gets its own copy and cannot disturb a neighbour.
macro_rules! testing_knobs {
    ($($name:ident: $ty:ty = $init:expr;)*) => {
        #[cfg(test)]
        thread_local! { $(static $name: $ty = const { $init };)* }
        $(#[cfg(not(test))] static $name: ProcessKnob<$ty> = ProcessKnob($init);)*
    };
}

#[cfg(not(test))]
struct ProcessKnob<T>(T);

#[cfg(not(test))]
impl<T> ProcessKnob<T> {
    fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.0)
    }
}

testing_knobs! {
    TESTING_CANDIDATE_FAULT_REMAINING: AtomicI32 = AtomicI32::new(0);
    TESTING_CANDIDATE_FAULT_HARD_EXIT: AtomicBool = AtomicBool::new(false);
    TESTING_CANDIDATE_CAP_OVERRIDE: AtomicI32 = AtomicI32::new(0);
    TESTING_CANDIDATE_MAINTENANCE_DISABLED: AtomicBool = AtomicBool::new(false);
    TESTING_GLOBAL_ADMISSION: AtomicBool = AtomicBool::new(false);
    TESTING_STAGED_DELIVERY: AtomicBool = AtomicBool::new(true);
}

pub fn set_testing_candidate_maintenance_fault(nth_operation: i32, hard_process_exit: bool) {
    TESTING_CANDIDATE_FAULT_REMAINING.with(|v| v.store(nth_operation.max(0), Ordering::Release));
    TESTING_CANDIDATE_FAULT_HARD_EXIT.with(|v| v.store(hard_process_exit, Ordering::Release));
}

pub fn set_testing_candidate_cap_override(cap: usize) {
    let bounded = cap.min(i32::MAX as usize) as i32;
    TESTING_CANDIDATE_CAP_OVERRIDE
        .with(|v| v.store(if bounded > 0 { bounded } else { 0 }, Ordering::Release));
}

pub fn set_testing_candidate_maintenance_disabled(disabled: bool) {
    TESTING_CANDIDATE_MAINTENANCE_DISABLED.with(|v| v.store(disabled, Ordering::Release));
}

pub fn set_testing_candidate_global_admission(global_only: bool) {
    TESTING_GLOBAL_ADMISSION.with(|v| v.store(global_only, Ordering::Release));
}

pub fn set_testing_candidate_staged_delivery(staged: bool) {
    TESTING_STAGED_DELIVERY.with(|v| v.store(staged, Ordering::Release));
}

#[inline]
pub(crate) fn candidate_fallback_cap() -> usize {
    let over = TESTING_CANDIDATE_CAP_OVERRIDE.with(|v| v.load(Ordering::Acquire));
    if over > 0 {
        over as usize
    } else {
        K_CANDIDATE_FALLBACK_CAP
    }
}

#[inline]
pub(crate) fn testing_global_admission() -> bool {
    TESTING_GLOBAL_ADMISSION.with(|v| v.load(Ordering::Acquire))
}

#[inline]
pub(crate) fn testing_staged_delivery() -> bool {
    TESTING_STAGED_DELIVERY.with(|v| v.load(Ordering::Acquire))
}

fn candidate_fault_should_fire() -> bool {
    let mut remaining = TESTING_CANDIDATE_FAULT_REMAINING.with(|v| v.load(Ordering::Acquire));
    while remaining > 0 {
        match TESTING_CANDIDATE_FAULT_REMAINING.with(|v| {
            v.compare_exchange_weak(
                remaining,
                remaining - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
        }) {
            Ok(_) => return remaining == 1,
            Err(actual) => remaining = actual,
        }
    }
    false
}

fn candidate_fault_fire() -> bool {
    if !candidate_fault_should_fire() {
        return false;
    }
    if TESTING_CANDIDATE_FAULT_HARD_EXIT.with(|v| v.load(Ordering::Acquire)) {
        std::process::exit(0xDEAD);
    }
    true
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IntegrityVerdict {
    Ok,
    Corrupt,
    Inconclusive,
}

#[derive(Clone, Debug, Default)]
pub struct OpenPhaseTimings {
    pub connection_open_ms: f64,
    pub integrity_check_ms: f64,
    pub pragma_config_ms: f64,
    pub schema_init_ms: f64,
    pub schema_version_read_ms: f64,
    pub host_fold_signature_ms: f64,
    pub signature_compare_ms: f64,
    pub consistency_check_ms: f64,
    pub candidate_rebuild_ms: f64,
    pub candidate_map_ms: f64,
    pub candidate_terms_ms: f64,
    pub candidate_exception_ms: f64,
    pub candidate_rows_processed: u64,
    pub total_ms: f64,
    pub host_fold_signature: u64,
    pub prior_schema_version: i32,
    pub candidate_index_rebuilt: bool,
    pub host_fold_signature_cached: bool,
}

#[derive(Clone, Debug, Default)]
pub struct OpenResult {
    pub opened: bool,
    pub integrity_failed: bool,
    pub timings: OpenPhaseTimings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeMetadata {
    pub row_id: VolumeRowId,
    pub key: VolumeKey,
    pub available: bool,
    pub last_seen_time: u64,
    pub journal_id: Option<u64>,
    pub resume_usn: u64,
    pub scan_cursor: Vec<u8>,
    pub scan_complete: bool,
    pub entry_count: u64,
    pub last_reconciliation_time: u64,
    /// Coverage was invalidated and no authoritative sweep has finished since, so rows may be stale.
    pub recovery_pending: bool,
}

impl Default for VolumeMetadata {
    fn default() -> Self {
        Self {
            row_id: VolumeRowId(0),
            key: VolumeKey::default(),
            available: true,
            last_seen_time: 0,
            journal_id: None,
            resume_usn: 0,
            scan_cursor: Vec::new(),
            scan_complete: false,
            entry_count: 0,
            last_reconciliation_time: 0,
            recovery_pending: false,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CheckpointDiagnostics {
    pub sqlite_calls: u64,
    pub busy_results: u64,
    pub error_results: u64,
    pub last_result_code: i32,
    pub log_frames: i32,
    pub checkpointed_frames: i32,
    pub restart_attempted: bool,
}

impl Default for CheckpointDiagnostics {
    fn default() -> Self {
        Self {
            sqlite_calls: 0,
            busy_results: 0,
            error_results: 0,
            last_result_code: 0,
            log_frames: -1,
            checkpointed_frames: -1,
            restart_attempted: false,
        }
    }
}

/// Borrowed zero-allocation view of an entry row streamed directly as UTF-8 bytes
/// from SQLite via [`Store::for_each_entry_utf8`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct EntryUtf8View<'a> {
    pub id: FileId,
    pub parent_id: FileId,
    pub name_bytes: &'a [u8],
    pub size_bytes: u64,
    pub allocated_size_bytes: u64,
    pub allocated_size_known: bool,
    pub creation_time: u64,
    pub last_modified_time: u64,
    pub last_access_time: u64,
    pub attributes: u32,
}

/// Effective committed mutation breakdown returned by [`Store::apply_batch_detailed`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchApplyStats {
    /// Newly inserted rows.
    pub inserted: usize,
    /// Existing rows whose candidate-searchable name or exception membership changed.
    pub renamed: usize,
    /// Existing rows whose non-name metadata (parent, size, allocation, timestamps, attributes,
    /// or case-only name) changed.
    pub metadata_changed: usize,
    /// Existing rows deleted by `EntryChangeKind::Remove`.
    pub removed: usize,
    /// Upserted rows logically identical to the stored row under their field mask (0 writes).
    pub unchanged: usize,
    /// Candidate-index (`entry_name_terms` / `entry_name_exceptions`) maintenance writes executed.
    pub candidate_term_updates: usize,
}

impl BatchApplyStats {
    #[inline]
    #[must_use]
    pub const fn effective_changes(&self) -> usize {
        self.inserted + self.renamed + self.metadata_changed + self.removed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateUpsertOutcome {
    Failed,
    Unchanged,
    Inserted,
    Updated,
}

/// Durable SQLite WAL store for indexed NTFS volume entries and metadata.
pub struct Store {
    conn: Option<Connection>,
    db_path_utf8: String,
    open_complete: bool,
    last_vacuum_time_seconds: u64,
    last_vacuum_size_bytes: u64,
    cached_page_size: i32,
    checkpoint_diagnostics: CheckpointDiagnostics,
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.close(true);
    }
}

impl Store {
    pub fn new() -> Self {
        Self {
            conn: None,
            db_path_utf8: String::new(),
            open_complete: false,
            last_vacuum_time_seconds: 0,
            last_vacuum_size_bytes: 0,
            cached_page_size: 0,
            checkpoint_diagnostics: CheckpointDiagnostics::default(),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.conn.is_some()
    }

    #[inline]
    pub fn database_path_utf8(&self) -> &str {
        &self.db_path_utf8
    }

    #[inline]
    pub fn last_vacuum_time_seconds(&self) -> u64 {
        self.last_vacuum_time_seconds
    }

    #[inline]
    pub fn last_vacuum_size_bytes(&self) -> u64 {
        self.last_vacuum_size_bytes
    }

    #[inline]
    pub fn note_vacuum_completed(&mut self, vacuum_time_seconds: u64, vacuum_size_bytes: u64) {
        self.last_vacuum_time_seconds = vacuum_time_seconds;
        self.last_vacuum_size_bytes = vacuum_size_bytes;
    }

    #[inline]
    pub fn checkpoint_diagnostics(&self) -> CheckpointDiagnostics {
        self.checkpoint_diagnostics
    }

    /// Classifies a non-row SQLite step/prepare error code from an integrity
    /// check. Only `SQLITE_CORRUPT` (11) and `SQLITE_NOTADB` (26) (after
    /// masking extended codes with `& 0xff`) classify as `Corrupt`; transient
    /// errors (`BUSY`, `LOCKED`, `IOERR`, `NOMEM`, etc.) classify as
    /// `Inconclusive` so data is never deleted on an unproven error.
    #[inline]
    pub const fn classify_integrity_step(step_code: i32) -> IntegrityVerdict {
        match step_code & 0xff {
            11 | 26 => IntegrityVerdict::Corrupt,
            _ => IntegrityVerdict::Inconclusive,
        }
    }

    pub fn open(&mut self, db_path_utf8: &str) -> OpenResult {
        self.open_with_abort(db_path_utf8, None::<fn() -> bool>)
    }

    pub fn open_with_abort<F>(&mut self, db_path_utf8: &str, should_abort: Option<F>) -> OpenResult
    where
        F: Fn() -> bool + Send + 'static,
    {
        self.close(true);
        let mut result = OpenResult::default();
        let open_start = Instant::now();

        let conn_start = Instant::now();
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
        let mut conn = match Connection::open_with_flags(db_path_utf8, flags) {
            Ok(c) => c,
            Err(_) => {
                result.timings.connection_open_ms = elapsed_ms(conn_start);
                result.timings.total_ms = elapsed_ms(open_start);
                return result;
            }
        };
        result.timings.connection_open_ms = elapsed_ms(conn_start);
        let _ = conn.busy_timeout(Duration::from_millis(250));
        if let Some(abort_cb) = should_abort {
            let _ = conn.progress_handler(K_MAINTENANCE_PROGRESS_OPS_PER_CHECK, Some(abort_cb));
        }
        self.conn = Some(conn);

        // Configure read-only in-memory pager hints BEFORE PRAGMA quick_check so
        // startup integrity verification reads through the page cache instead of
        // issuing uncached 4 KiB ReadFile syscalls. On large persisted databases
        // (>= 32 MiB), cap cache to 8 MiB and disable mmap_size so `quick_check`
        // never maps 100+ MiB of SQLite pages into process Working Set alongside
        // `CompactSearchIndex` (keeps 500k cold-start peak RSS <= 160 MiB).
        // None of these PRAGMAs write to the database file on disk.
        let pre_pragma_start = Instant::now();
        {
            let conn = self.conn.as_ref().expect("connection open");
            if is_in_memory_database_path(db_path_utf8) {
                let _ = exec_sql(conn, "PRAGMA cache_size=-32768; PRAGMA temp_store=MEMORY;");
            } else {
                let db_bytes = std::fs::metadata(db_path_utf8).map_or(0, |m| m.len());
                if db_bytes >= 32 * 1024 * 1024 {
                    let _ = exec_sql(
                        conn,
                        "PRAGMA cache_size=-4096; PRAGMA temp_store=MEMORY; PRAGMA mmap_size=0;",
                    );
                } else {
                    let _ = exec_sql(
                        conn,
                        &format!(
                            "PRAGMA cache_size=-32768; PRAGMA temp_store=MEMORY; PRAGMA mmap_size={};",
                            K_MMAP_SIZE_BYTES.min(32 * 1024 * 1024)
                        ),
                    );
                }
            }
        }
        result.timings.pragma_config_ms += elapsed_ms(pre_pragma_start);

        let integrity_start = Instant::now();
        let verdict = self.run_quick_check_detailed();
        result.timings.integrity_check_ms = elapsed_ms(integrity_start);
        if verdict != IntegrityVerdict::Ok {
            if verdict == IntegrityVerdict::Corrupt {
                result.integrity_failed = true;
            }
            self.close(true);
            result.timings.total_ms = elapsed_ms(open_start);
            return result;
        }

        // Configure `synchronous=NORMAL` BEFORE `journal_mode=WAL` so brand-new
        // databases do not trigger an extra `synchronous=FULL` FlushFileBuffers
        // stall while writing the initial WAL header page.
        let pragma_start = Instant::now();
        let pragma_ok = {
            let conn = self.conn.as_ref().expect("connection open");
            exec_sql(
                conn,
                "PRAGMA synchronous=NORMAL; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA wal_autocheckpoint=4000;",
            )
        };
        result.timings.pragma_config_ms += elapsed_ms(pragma_start);
        if !pragma_ok {
            self.close(true);
            result.timings.total_ms = elapsed_ms(open_start);
            return result;
        }

        let version_start = Instant::now();
        let existing_version = {
            let conn = self.conn.as_ref().expect("connection open");
            match conn.query_row("PRAGMA user_version;", [], |row| row.get::<_, i32>(0)) {
                Ok(v) => v,
                Err(_) => {
                    self.close(true);
                    result.timings.total_ms = elapsed_ms(open_start);
                    return result;
                }
            }
        };
        result.timings.schema_version_read_ms = elapsed_ms(version_start);
        result.timings.prior_schema_version = existing_version;

        if !matches!(existing_version, 0 | 1 | 2 | K_CURRENT_SCHEMA_VERSION) {
            self.close(true);
            result.timings.total_ms = elapsed_ms(open_start);
            return result;
        }

        let schema_start = Instant::now();
        let candidate_structures_existed = {
            let conn = self.conn.as_ref().expect("connection open");
            match conn.query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name IN (\
                 'entry_name_index_map','entry_name_terms','entry_name_exceptions','entry_name_index_meta',\
                 'entry_name_terms_data','entry_name_terms_idx','entry_name_terms_content',\
                 'entry_name_terms_docsize','entry_name_terms_config');",
                [],
                |row| row.get::<_, i64>(0),
            ) {
                Ok(count) => count == 9,
                Err(_) => {
                    self.close(true);
                    result.timings.total_ms = elapsed_ms(open_start);
                    return result;
                }
            }
        };

        let now_seconds = now_epoch_seconds();
        let current_db_size = database_file_size(db_path_utf8);
        let mut fresh_empty_initialized = false;

        let schema_ok = {
            let conn = self.conn.as_ref().expect("connection open");
            if !candidate_structures_existed && !exec_sql(conn, "BEGIN IMMEDIATE;") {
                false
            } else {
                let mut ok = exec_sql(conn, K_SCHEMA_SQL) && exec_sql(conn, K_SCHEMA_V3_SQL);
                if !candidate_structures_existed {
                    if ok {
                        // Larger FTS5 pages (4 KiB vs 1 KiB default) and relaxed automerge
                        // reduce B-tree depth and merge amplification during bulk ingestion
                        // while remaining 100% standard SQLite FTS5 format compatible.
                        let _ = exec_sql(
                            conn,
                            "INSERT INTO entry_name_terms(entry_name_terms, rank) VALUES('pgsz', 4096);",
                        );
                        let _ = exec_sql(
                            conn,
                            "INSERT INTO entry_name_terms(entry_name_terms, rank) VALUES('automerge', 8);",
                        );
                    }
                    // Fast single-transaction init for brand-new empty databases: avoids 4
                    // redundant WAL commits during first cold open while keeping identical state.
                    let is_fresh_empty = ok
                        && existing_version == 0
                        && conn
                            .query_row(
                                "SELECT (SELECT COUNT(*) FROM volumes) = 0 AND (SELECT COUNT(*) FROM entries) = 0;",
                                [],
                                |row| row.get::<_, i32>(0),
                            )
                            .unwrap_or(0)
                            == 1;
                    if is_fresh_empty {
                        let fold_start = Instant::now();
                        let host_sig = host_fold_signature();
                        result.timings.host_fold_signature_ms += elapsed_ms(fold_start);
                        result.timings.host_fold_signature = host_sig;
                        let os_build = current_windows_os_build();
                        ok = conn
                            .execute(
                                "INSERT INTO entry_name_index_meta(volume_id, state, fold_signature, os_build) \
                                 VALUES(1, 1, ?1, ?2) \
                                 ON CONFLICT(volume_id) DO UPDATE SET \
                                 state=1, fold_signature=excluded.fold_signature, os_build=excluded.os_build;",
                                params![host_sig as i64, os_build],
                            )
                            .is_ok()
                            && conn
                                .execute(
                                    "INSERT INTO store_maintenance_meta \
                                     (id, last_vacuum_time, last_vacuum_size_bytes, compact_mutation_seq) \
                                     VALUES (1, ?1, ?2, 0) \
                                     ON CONFLICT(id) DO UPDATE SET \
                                     last_vacuum_time=excluded.last_vacuum_time, \
                                     last_vacuum_size_bytes=excluded.last_vacuum_size_bytes;",
                                    params![now_seconds as i64, current_db_size as i64],
                                )
                                .is_ok()
                            && exec_sql(
                                conn,
                                &format!("PRAGMA user_version={K_CURRENT_SCHEMA_VERSION};"),
                            )
                            && exec_sql(conn, "COMMIT;");
                        if ok {
                            fresh_empty_initialized = true;
                            result.timings.candidate_index_rebuilt = true;
                        } else {
                            let _ = exec_sql(conn, "ROLLBACK;");
                        }
                    } else {
                        ok = ok
                            && exec_sql(conn, "UPDATE entry_name_index_meta SET state=0;")
                            && exec_sql(conn, "COMMIT;");
                        if !ok {
                            let _ = exec_sql(conn, "ROLLBACK;");
                        }
                    }
                }
                ok
            }
        };
        result.timings.schema_init_ms = elapsed_ms(schema_start);
        if !schema_ok {
            self.close(true);
            result.timings.total_ms = elapsed_ms(open_start);
            return result;
        }

        // Ensure columns added since version 3 exist on existing databases.
        if !fresh_empty_initialized {
            let schema_cols_ready = {
                let conn = self.conn.as_ref().expect("connection open");
                let os_ok = match table_has_column(conn, "entry_name_index_meta", "os_build") {
                    Ok(true) => true,
                    Ok(false) => exec_sql(
                        conn,
                        "ALTER TABLE entry_name_index_meta ADD COLUMN os_build TEXT NOT NULL DEFAULT '';",
                    ),
                    Err(_) => false,
                };
                os_ok
                    && match table_has_column(
                        conn,
                        "store_maintenance_meta",
                        "compact_mutation_seq",
                    ) {
                        Ok(true) => true,
                        Ok(false) => exec_sql(
                            conn,
                            "ALTER TABLE store_maintenance_meta ADD COLUMN compact_mutation_seq INTEGER NOT NULL DEFAULT 0;",
                        ),
                        Err(_) => false,
                    }
                    && match table_has_column(conn, "volumes", "recovery_pending") {
                        Ok(true) => true,
                        Ok(false) => add_recovery_pending_column(conn),
                        Err(_) => false,
                    }
                    && match table_has_column(conn, "volumes", "scanned_rules") {
                        Ok(true) => true,
                        Ok(false) => {
                            exec_sql(conn, "ALTER TABLE volumes ADD COLUMN scanned_rules TEXT;")
                        }
                        Err(_) => false,
                    }
            };
            if !schema_cols_ready {
                self.close(true);
                result.timings.total_ms = elapsed_ms(open_start);
                return result;
            }
        }

        let mut candidate_index_ready = fresh_empty_initialized;
        if !fresh_empty_initialized && existing_version == 0 {
            if !Self::timed_rebuild(
                self.conn.as_ref().expect("connection open"),
                &mut result.timings,
            ) || !exec_sql(
                self.conn.as_ref().expect("connection open"),
                &format!("PRAGMA user_version={K_CURRENT_SCHEMA_VERSION};"),
            ) {
                self.close(true);
                result.timings.total_ms = elapsed_ms(open_start);
                return result;
            }
            candidate_index_ready = true;
        } else if existing_version == 1 {
            let alter_ok = {
                let conn = self.conn.as_ref().expect("connection open");
                match table_has_column(conn, "entries", "allocated_size_bytes") {
                    Ok(true) => true,
                    Ok(false) => exec_sql(conn, K_MIGRATE_V1_TO_V2_SQL),
                    Err(_) => false,
                }
            };
            if !alter_ok
                || !Self::timed_rebuild(
                    self.conn.as_ref().expect("connection open"),
                    &mut result.timings,
                )
                || !exec_sql(
                    self.conn.as_ref().expect("connection open"),
                    &format!("PRAGMA user_version={K_CURRENT_SCHEMA_VERSION};"),
                )
            {
                self.close(true);
                result.timings.total_ms = elapsed_ms(open_start);
                return result;
            }
            candidate_index_ready = true;
        } else if existing_version == 2 {
            if !Self::timed_rebuild(
                self.conn.as_ref().expect("connection open"),
                &mut result.timings,
            ) || !exec_sql(
                self.conn.as_ref().expect("connection open"),
                &format!("PRAGMA user_version={K_CURRENT_SCHEMA_VERSION};"),
            ) {
                self.close(true);
                result.timings.total_ms = elapsed_ms(open_start);
                return result;
            }
            candidate_index_ready = true;
        }

        if !candidate_index_ready {
            let consistency_start = Instant::now();
            let mut fold_signature_ms = 0.0f64;
            let mut signature_compare_ms = 0.0f64;
            let mut rebuild_needed = true;

            {
                let conn = self.conn.as_ref().expect("connection open");
                let meta_row: Option<(i32, i64, String, i64, i64)> = conn
                    .query_row(
                        "SELECT state, fold_signature, os_build, \
                         (SELECT COUNT(*) FROM entry_name_index_map), \
                         (SELECT COUNT(*) FROM entries) \
                         FROM entry_name_index_meta WHERE volume_id=1;",
                        [],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )
                    .optional()
                    .unwrap_or(None);

                if let Some((state, fold_sig, stored_os_build, mapped, entries)) = meta_row {
                    let current_os_build = current_windows_os_build();
                    if candidate_structures_existed
                        && state == 1
                        && mapped == entries
                        && fold_sig != 0
                        && !current_os_build.is_empty()
                        && stored_os_build == current_os_build
                    {
                        rebuild_needed = false;
                        result.timings.host_fold_signature = fold_sig as u64;
                        result.timings.host_fold_signature_cached = true;
                    } else {
                        let fold_start = Instant::now();
                        let host_sig = host_fold_signature();
                        fold_signature_ms = elapsed_ms(fold_start);
                        let cmp_start = Instant::now();
                        let host_sig_i64 = host_sig as i64;
                        rebuild_needed = !candidate_structures_existed
                            || state != 1
                            || mapped != entries
                            || fold_sig != host_sig_i64;
                        signature_compare_ms = elapsed_ms(cmp_start);
                        result.timings.host_fold_signature = host_sig;
                        if !rebuild_needed && !current_os_build.is_empty() {
                            let _ = conn.execute(
                                "UPDATE entry_name_index_meta SET os_build=?1 WHERE volume_id=1;",
                                params![current_os_build],
                            );
                        }
                    }
                }
            }

            result.timings.host_fold_signature_ms += fold_signature_ms;
            result.timings.signature_compare_ms += signature_compare_ms;
            let total_consistency = elapsed_ms(consistency_start);
            result.timings.consistency_check_ms +=
                (total_consistency - fold_signature_ms - signature_compare_ms).max(0.0);

            if rebuild_needed
                && !Self::timed_rebuild(
                    self.conn.as_ref().expect("connection open"),
                    &mut result.timings,
                )
            {
                self.close(true);
                result.timings.total_ms = elapsed_ms(open_start);
                return result;
            }
        }

        self.db_path_utf8 = db_path_utf8.to_owned();
        self.last_vacuum_time_seconds = now_seconds;
        self.last_vacuum_size_bytes = current_db_size;

        if !fresh_empty_initialized && let Some(conn) = self.conn.as_ref() {
            let meta: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT last_vacuum_time, last_vacuum_size_bytes FROM store_maintenance_meta WHERE id=1;",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .unwrap_or(None);
            if let Some((stored_time, stored_size)) = meta {
                if stored_time > 0 {
                    self.last_vacuum_time_seconds = stored_time as u64;
                }
                if stored_size > 0 {
                    self.last_vacuum_size_bytes = stored_size as u64;
                }
            } else {
                let _ = conn.execute(
                    "INSERT INTO store_maintenance_meta (id, last_vacuum_time, last_vacuum_size_bytes, compact_mutation_seq) \
                     VALUES (1, ?1, ?2, 0) \
                     ON CONFLICT(id) DO UPDATE SET \
                     last_vacuum_time=excluded.last_vacuum_time, \
                     last_vacuum_size_bytes=excluded.last_vacuum_size_bytes;",
                    params![self.last_vacuum_time_seconds as i64, self.last_vacuum_size_bytes as i64],
                );
            }
        }

        if let Some(conn) = self.conn.as_mut() {
            let _ = conn.progress_handler(0, None::<fn() -> bool>);
        }
        self.cached_page_size = 0;
        self.open_complete = true;
        result.opened = true;
        result.timings.total_ms = elapsed_ms(open_start);
        result
    }

    fn timed_rebuild(conn: &Connection, timings: &mut OpenPhaseTimings) -> bool {
        let rebuild_start = Instant::now();
        let rebuilt = rebuild_candidate_index(conn, Some(timings));
        timings.candidate_rebuild_ms += elapsed_ms(rebuild_start);
        if rebuilt {
            timings.candidate_index_rebuilt = true;
        }
        rebuilt
    }

    pub fn close(&mut self, truncate_wal: bool) {
        if let Some(conn) = self.conn.take() {
            if self.open_complete && !is_in_memory_database_path(&self.db_path_utf8) {
                let _ = exec_sql(&conn, "PRAGMA optimize;");
            }
            let mode = if truncate_wal {
                rusqlite::wal::CheckpointMode::TRUNCATE
            } else {
                rusqlite::wal::CheckpointMode::PASSIVE
            };
            let _ = conn.wal_checkpoint_v2(None::<&str>, mode);
            drop(conn);
        }
        self.open_complete = false;
        self.db_path_utf8.clear();
        self.last_vacuum_time_seconds = 0;
        self.last_vacuum_size_bytes = 0;
        self.cached_page_size = 0;
        self.checkpoint_diagnostics = CheckpointDiagnostics::default();
    }

    pub fn open_read_session(&self) -> Option<StoreReadSession> {
        self.open_read_session_with_options(StoreReadSessionOptions::default())
    }

    pub fn open_read_session_with_options(
        &self,
        options: StoreReadSessionOptions,
    ) -> Option<StoreReadSession> {
        if self.conn.is_none() || self.db_path_utf8.is_empty() {
            return None;
        }
        StoreReadSession::open_internal(&self.db_path_utf8, options)
    }

    pub fn run_integrity_check(&self) -> bool {
        self.run_integrity_check_detailed() == IntegrityVerdict::Ok
    }

    pub fn run_integrity_check_detailed(&self) -> IntegrityVerdict {
        self.run_check_pragma("PRAGMA integrity_check;")
    }

    pub fn run_quick_check_detailed(&self) -> IntegrityVerdict {
        self.run_check_pragma("PRAGMA quick_check;")
    }

    fn run_check_pragma(&self, sql: &str) -> IntegrityVerdict {
        let Some(conn) = self.conn.as_ref() else {
            return IntegrityVerdict::Inconclusive;
        };
        let mut stmt = match conn.prepare(sql) {
            Ok(s) => s,
            Err(err) => return classify_rusqlite_error(&err),
        };
        let mut rows = match stmt.query([]) {
            Ok(r) => r,
            Err(err) => return classify_rusqlite_error(&err),
        };
        match rows.next() {
            Ok(Some(row)) => match row.get::<_, Option<String>>(0) {
                Ok(Some(text)) => {
                    if text == "ok" {
                        IntegrityVerdict::Ok
                    } else {
                        IntegrityVerdict::Corrupt
                    }
                }
                Ok(None) => IntegrityVerdict::Inconclusive,
                Err(err) => classify_rusqlite_error(&err),
            },
            Ok(None) => IntegrityVerdict::Inconclusive,
            Err(err) => classify_rusqlite_error(&err),
        }
    }

    pub fn checkpoint_passive(&mut self) -> bool {
        self.run_checkpoint(rusqlite::wal::CheckpointMode::PASSIVE)
    }

    pub fn checkpoint_if_needed(&mut self, threshold_bytes: u64) -> bool {
        self.checkpoint_if_wal_exceeds(threshold_bytes)
    }

    pub fn checkpoint_if_wal_exceeds(&mut self, threshold_bytes: u64) -> bool {
        if self.conn.is_none() {
            return false;
        }
        if !self.run_checkpoint(rusqlite::wal::CheckpointMode::PASSIVE) {
            return false;
        }
        let frame_count = self.checkpoint_diagnostics.log_frames;
        if frame_count <= 0 {
            return true;
        }
        let mut page_size = self.cached_page_size;
        if page_size <= 0 {
            page_size = 4096;
            if let Some(conn) = self.conn.as_ref()
                && let Ok(p) = conn.query_row("PRAGMA page_size;", [], |row| row.get::<_, i32>(0))
                && p > 0
            {
                page_size = p;
            }
            self.cached_page_size = page_size;
        }
        let approx_wal_bytes = (frame_count as u64).saturating_mul(page_size as u64);
        if approx_wal_bytes > threshold_bytes {
            return self.run_checkpoint(rusqlite::wal::CheckpointMode::RESTART);
        }
        true
    }

    fn run_checkpoint(&mut self, mode: rusqlite::wal::CheckpointMode) -> bool {
        let is_restart = matches!(mode, rusqlite::wal::CheckpointMode::RESTART);
        self.checkpoint_diagnostics.sqlite_calls += 1;
        self.checkpoint_diagnostics.log_frames = -1;
        self.checkpoint_diagnostics.checkpointed_frames = -1;
        self.checkpoint_diagnostics.restart_attempted = is_restart;

        let Some(conn) = self.conn.as_ref() else {
            self.checkpoint_diagnostics.last_result_code = 21; // SQLITE_MISUSE
            self.checkpoint_diagnostics.error_results += 1;
            return false;
        };
        match conn.wal_checkpoint_v2(None::<&str>, mode) {
            Ok((log_frames, checkpointed_frames)) => {
                self.checkpoint_diagnostics.last_result_code = 0;
                self.checkpoint_diagnostics.log_frames = log_frames;
                self.checkpoint_diagnostics.checkpointed_frames = checkpointed_frames;
                true
            }
            Err(err) => {
                let code = match err {
                    rusqlite::Error::SqliteFailure(ffi_err, _) => ffi_err.extended_code.get(),
                    _ => 1,
                };
                self.checkpoint_diagnostics.last_result_code = code;
                let primary = code & 0xff;
                if primary == 5 || primary == 6 {
                    // SQLITE_BUSY | SQLITE_LOCKED
                    self.checkpoint_diagnostics.busy_results += 1;
                } else {
                    self.checkpoint_diagnostics.error_results += 1;
                }
                false
            }
        }
    }

    pub fn query_mmap_size(&self) -> i64 {
        query_sqlite_mmap_size(self.conn.as_ref())
    }

    /// Unmaps the SQLite mmap window and shrinks the page cache before a one-shot cold
    /// `CompactSearchIndex::build_from_store` stream so SQLite working-set pages do not stack
    /// on top of compact index build allocations.
    pub fn release_memory_for_cold_build(&self) {
        if let Some(conn) = self.conn.as_ref() {
            if !is_in_memory_database_path(&self.db_path_utf8) {
                let _ = exec_sql(conn, "PRAGMA mmap_size=0;");
            }
            let _ = exec_sql(conn, "PRAGMA cache_size=-4096;");
            let _ = exec_sql(conn, "PRAGMA shrink_memory;");
        }
    }

    /// Releases unused SQLite page-cache memory back to the OS allocator.
    pub fn shrink_memory(&self) {
        if let Some(conn) = self.conn.as_ref() {
            let _ = exec_sql(conn, "PRAGMA shrink_memory;");
        }
    }

    /// Runs a best-effort `PRAGMA wal_checkpoint(TRUNCATE)` so the on-disk DB file stamp
    /// and `-wal` sibling are settled before stamping `fastfiles.ffidx`.
    pub fn checkpoint_truncate(&self) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        if is_in_memory_database_path(&self.db_path_utf8) {
            return true;
        }
        exec_sql(conn, "PRAGMA wal_checkpoint(TRUNCATE);")
    }

    /// Returns the durable monotonic content/visibility mutation sequence persisted in SQLite.
    #[must_use]
    pub fn compact_mutation_seq(&self) -> u64 {
        let Some(conn) = self.conn.as_ref() else {
            return 0;
        };
        conn.query_row(
            "SELECT compact_mutation_seq FROM store_maintenance_meta WHERE id=1;",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0) as u64
    }

    /// Computes the deterministic 64-bit freshness digest AND exact per-volume row counts
    /// in a single `GROUP BY volume_id` pass over `entries`, eliminating duplicate `COUNT(*)`
    /// pre-scans during compact index builds.
    pub fn compute_compact_freshness_digest_and_counts(
        &self,
    ) -> (u64, std::collections::HashMap<VolumeRowId, u64>) {
        let Some(conn) = self.conn.as_ref() else {
            return (0, std::collections::HashMap::new());
        };
        compute_compact_freshness_digest_and_counts_on_conn(conn)
    }

    /// Computes a deterministic 64-bit freshness digest over the open database's durable
    /// mutation sequence, entry count, and volume metadata (availability, journal ID, resume USN,
    /// scan completion, and rowid watermark) so stale `.ffidx` caches — including same-count
    /// in-place edits and renames — are always detected.
    pub fn compute_compact_freshness_digest(&self) -> u64 {
        self.compute_compact_freshness_digest_and_counts().0
    }

    pub fn analyze<F>(&mut self, should_abort: Option<F>) -> bool
    where
        F: Fn() -> bool + Send + 'static,
    {
        if should_abort.as_ref().is_some_and(|f| f()) {
            return false;
        }
        let Some(conn) = self.conn.as_mut() else {
            return false;
        };
        let guard = ProgressGuard::install(conn, should_abort);
        exec_sql(guard.conn, "ANALYZE;")
    }

    pub fn optimize<F>(&mut self, should_abort: Option<F>) -> bool
    where
        F: Fn() -> bool + Send + 'static,
    {
        if should_abort.as_ref().is_some_and(|f| f()) {
            return false;
        }
        let Some(conn) = self.conn.as_mut() else {
            return false;
        };
        let guard = ProgressGuard::install(conn, should_abort);
        exec_sql(guard.conn, "PRAGMA optimize;")
    }

    pub fn vacuum_if_due<F>(
        &mut self,
        user_idle: bool,
        now_epoch_seconds: u64,
        interval_hours: u64,
        size_growth_percent: u64,
        should_abort: Option<F>,
    ) -> bool
    where
        F: Fn() -> bool + Send + 'static,
    {
        if self.conn.is_none() || !user_idle || self.db_path_utf8.is_empty() {
            return false;
        }
        if should_abort.as_ref().is_some_and(|f| f()) {
            return false;
        }
        let interval_seconds = interval_hours.saturating_mul(3600);
        if now_epoch_seconds < self.last_vacuum_time_seconds
            || now_epoch_seconds - self.last_vacuum_time_seconds < interval_seconds
        {
            return false;
        }
        let current_size = database_file_size(&self.db_path_utf8);
        if current_size <= self.last_vacuum_size_bytes {
            return false;
        }
        let growth = current_size - self.last_vacuum_size_bytes;
        if size_growth_percent != 0 {
            let Some(scaled) = self.last_vacuum_size_bytes.checked_mul(size_growth_percent) else {
                return false;
            };
            if growth <= scaled / 100 {
                return false;
            }
        }
        {
            let conn = self.conn.as_mut().expect("connection open");
            let guard = ProgressGuard::install(conn, should_abort);
            if !exec_sql(guard.conn, "VACUUM;") {
                return false;
            }
        }
        self.last_vacuum_time_seconds = now_epoch_seconds;
        self.last_vacuum_size_bytes = database_file_size(&self.db_path_utf8);
        if let Some(conn) = self.conn.as_ref() {
            let _ = conn.execute(
                "INSERT INTO store_maintenance_meta (id, last_vacuum_time, last_vacuum_size_bytes, compact_mutation_seq) \
                 VALUES (1, ?1, ?2, 0) \
                 ON CONFLICT(id) DO UPDATE SET \
                 last_vacuum_time=excluded.last_vacuum_time, \
                 last_vacuum_size_bytes=excluded.last_vacuum_size_bytes;",
                params![self.last_vacuum_time_seconds as i64, self.last_vacuum_size_bytes as i64],
            );
        }
        true
    }

    pub fn analyze_database_file<F>(db_path_utf8: &str, should_abort: Option<F>) -> bool
    where
        F: Fn() -> bool + Send + 'static,
    {
        if db_path_utf8.is_empty() || should_abort.as_ref().is_some_and(|f| f()) {
            return false;
        }
        let Ok(mut conn) =
            Connection::open_with_flags(db_path_utf8, OpenFlags::SQLITE_OPEN_READ_WRITE)
        else {
            return false;
        };
        let _ = conn.busy_timeout(Duration::from_millis(250));
        let guard = ProgressGuard::install(&mut conn, should_abort);
        exec_sql(guard.conn, "ANALYZE;")
    }

    pub fn optimize_database_file<F>(db_path_utf8: &str, should_abort: Option<F>) -> bool
    where
        F: Fn() -> bool + Send + 'static,
    {
        if db_path_utf8.is_empty() || should_abort.as_ref().is_some_and(|f| f()) {
            return false;
        }
        let Ok(mut conn) =
            Connection::open_with_flags(db_path_utf8, OpenFlags::SQLITE_OPEN_READ_WRITE)
        else {
            return false;
        };
        let _ = conn.busy_timeout(Duration::from_millis(250));
        let guard = ProgressGuard::install(&mut conn, should_abort);
        exec_sql(guard.conn, "PRAGMA optimize;")
    }

    pub fn vacuum_database_file_if_due<F>(
        db_path_utf8: &str,
        now_epoch_seconds: u64,
        interval_hours: u64,
        size_growth_percent: u64,
        last_vacuum_time_seconds: &mut u64,
        last_vacuum_size_bytes: &mut u64,
        should_abort: Option<F>,
    ) -> bool
    where
        F: Fn() -> bool + Send + 'static,
    {
        if db_path_utf8.is_empty() || should_abort.as_ref().is_some_and(|f| f()) {
            return false;
        }
        let interval_seconds = interval_hours.saturating_mul(3600);
        if now_epoch_seconds < *last_vacuum_time_seconds
            || now_epoch_seconds - *last_vacuum_time_seconds < interval_seconds
        {
            return false;
        }
        let current_size = database_file_size(db_path_utf8);
        if current_size <= *last_vacuum_size_bytes {
            return false;
        }
        let growth = current_size - *last_vacuum_size_bytes;
        if size_growth_percent != 0 {
            let Some(scaled) = last_vacuum_size_bytes.checked_mul(size_growth_percent) else {
                return false;
            };
            if growth <= scaled / 100 {
                return false;
            }
        }
        let Ok(mut conn) =
            Connection::open_with_flags(db_path_utf8, OpenFlags::SQLITE_OPEN_READ_WRITE)
        else {
            return false;
        };
        let _ = conn.busy_timeout(Duration::from_millis(250));
        {
            let guard = ProgressGuard::install(&mut conn, should_abort);
            if !exec_sql(guard.conn, "VACUUM;") {
                return false;
            }
        }
        *last_vacuum_time_seconds = now_epoch_seconds;
        *last_vacuum_size_bytes = database_file_size(db_path_utf8);
        let _ = conn.execute(
            "INSERT INTO store_maintenance_meta (id, last_vacuum_time, last_vacuum_size_bytes, compact_mutation_seq) \
             VALUES (1, ?1, ?2, 0) \
             ON CONFLICT(id) DO UPDATE SET \
             last_vacuum_time=excluded.last_vacuum_time, \
             last_vacuum_size_bytes=excluded.last_vacuum_size_bytes;",
            params![*last_vacuum_time_seconds as i64, *last_vacuum_size_bytes as i64],
        );
        true
    }

    // --- Volume metadata CRUD ---

    pub fn get_or_create_volume(&self, key: &VolumeKey) -> Option<(VolumeRowId, bool)> {
        let conn = self.conn.as_ref()?;
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM volumes WHERE volume_guid=?1 AND serial_number=?2;",
                params![key.volume_guid.as_slice(), i64::from(key.serial_number)],
                |row| row.get(0),
            )
            .optional()
            .ok()?;
        if let Some(id) = existing {
            return Some((VolumeRowId(id), false));
        }

        if !exec_sql(conn, "BEGIN IMMEDIATE;") {
            return None;
        }
        let inserted = conn
            .execute(
                "INSERT INTO volumes(volume_guid, serial_number, available, last_seen_time) VALUES (?1,?2,1,0);",
                params![key.volume_guid.as_slice(), i64::from(key.serial_number)],
            )
            .is_ok();
        let row_id = if inserted {
            conn.last_insert_rowid()
        } else {
            0
        };
        if inserted && bump_compact_mutation_seq(conn) && exec_sql(conn, "COMMIT;") {
            Some((VolumeRowId(row_id), true))
        } else {
            let _ = exec_sql(conn, "ROLLBACK;");
            None
        }
    }

    pub fn get_volume_metadata(&self, volume_row_id: VolumeRowId) -> Option<VolumeMetadata> {
        let conn = self.conn.as_ref()?;
        let sql = format!("SELECT {K_VOLUME_COLUMNS} FROM volumes WHERE id=?1;");
        let mut meta = conn
            .query_row(&sql, params![volume_row_id.0], read_volume_metadata_row)
            .optional()
            .ok()??;
        meta.entry_count = self.count_entries(volume_row_id);
        Some(meta)
    }

    pub fn get_all_volumes(&self) -> Vec<VolumeMetadata> {
        self.get_all_volumes_impl(true)
    }

    pub fn get_all_volumes_without_entry_counts(&self) -> Vec<VolumeMetadata> {
        self.get_all_volumes_impl(false)
    }

    fn get_all_volumes_impl(&self, include_entry_counts: bool) -> Vec<VolumeMetadata> {
        let Some(conn) = self.conn.as_ref() else {
            return Vec::new();
        };
        let sql = format!("SELECT {K_VOLUME_COLUMNS} FROM volumes ORDER BY id;");
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        let Ok(mut rows) = stmt.query([]) else {
            return Vec::new();
        };
        let mut result = Vec::new();
        while let Ok(Some(row)) = rows.next() {
            if let Ok(mut meta) = read_volume_metadata_row(row) {
                if include_entry_counts {
                    meta.entry_count = self.count_entries(meta.row_id);
                }
                result.push(meta);
            }
        }
        result
    }

    pub fn set_volume_available(
        &self,
        volume_row_id: VolumeRowId,
        available: bool,
        now_timestamp: u64,
    ) -> Option<bool> {
        let conn = self.conn.as_ref()?;
        let current_avail: i32 = conn
            .query_row(
                "SELECT available FROM volumes WHERE id=?1;",
                params![volume_row_id.0],
                |row| row.get(0),
            )
            .ok()?;
        let visibility_changed = (current_avail != 0) != available;
        if visibility_changed {
            if !exec_sql(conn, "BEGIN IMMEDIATE;") {
                return None;
            }
            let ok = conn
                .execute(
                    "UPDATE volumes SET available=?1, last_seen_time=?2 WHERE id=?3;",
                    params![i32::from(available), now_timestamp as i64, volume_row_id.0],
                )
                .is_ok()
                && bump_compact_mutation_seq(conn);
            if ok && exec_sql(conn, "COMMIT;") {
                return Some(true);
            }
            let _ = exec_sql(conn, "ROLLBACK;");
            return None;
        }
        conn.execute(
            "UPDATE volumes SET available=?1, last_seen_time=?2 WHERE id=?3;",
            params![i32::from(available), now_timestamp as i64, volume_row_id.0],
        )
        .ok()?;
        Some(false)
    }

    pub fn set_journal_position(
        &self,
        volume_row_id: VolumeRowId,
        journal_id: u64,
        resume_usn: u64,
    ) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        conn.execute(
            "UPDATE volumes SET journal_id=?1, resume_usn=?2 WHERE id=?3;",
            params![journal_id as i64, resume_usn as i64, volume_row_id.0],
        )
        .is_ok()
    }

    /// Durably clears scan completion and journal cursor metadata before starting a
    /// reconciliation pass (e.g. after journal identity replacement or resume invalidation)
    /// so an interrupted reconciliation can never be mistaken for completed coverage on restart.
    /// The recorded recovery stays pending until [`Self::complete_reconciliation_metadata`].
    pub fn invalidate_volume_for_reconciliation(&self, volume_row_id: VolumeRowId) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        conn.execute(
            "UPDATE volumes SET scan_complete=0, scan_cursor=NULL, journal_id=NULL, resume_usn=0, \
             recovery_pending=1 WHERE id=?1;",
            params![volume_row_id.0],
        )
        .is_ok()
    }

    /// The folder rules in force when the scan began that the volume's coverage comes from.
    pub fn scanned_rules(&self, volume_row_id: VolumeRowId) -> Option<String> {
        self.conn
            .as_ref()?
            .query_row(
                "SELECT scanned_rules FROM volumes WHERE id=?1;",
                params![volume_row_id.0],
                |row| row.get(0),
            )
            .ok()?
    }

    pub fn set_scanned_rules(&self, volume_row_id: VolumeRowId, rules: &str) -> bool {
        self.conn.as_ref().is_some_and(|conn| {
            conn.execute(
                "UPDATE volumes SET scanned_rules=?1 WHERE id=?2;",
                params![rules, volume_row_id.0],
            )
            .is_ok()
        })
    }

    /// Atomically marks reconciliation complete and optionally persists the reconciled
    /// `(journal_id, resume_usn)` baseline in a single SQLite transaction.
    pub fn complete_reconciliation_metadata(
        &self,
        volume_row_id: VolumeRowId,
        now_timestamp: u64,
        journal_baseline: Option<(u64, u64)>,
    ) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        if !exec_sql(conn, "BEGIN IMMEDIATE;") {
            return false;
        }
        let ok = if let Some((journal_id, resume_usn)) = journal_baseline {
            conn.execute(
                "UPDATE volumes SET scan_complete=1, scan_cursor=NULL, last_reconciliation_time=?1, journal_id=?2, resume_usn=?3, recovery_pending=0 WHERE id=?4;",
                params![
                    now_timestamp as i64,
                    journal_id as i64,
                    resume_usn as i64,
                    volume_row_id.0
                ],
            )
            .is_ok()
        } else {
            conn.execute(
                "UPDATE volumes SET scan_complete=1, scan_cursor=NULL, last_reconciliation_time=?1, recovery_pending=0 WHERE id=?2;",
                params![now_timestamp as i64, volume_row_id.0],
            )
            .is_ok()
        };
        if ok && exec_sql(conn, "COMMIT;") {
            true
        } else {
            let _ = exec_sql(conn, "ROLLBACK;");
            false
        }
    }

    /// Records first-scan progress. A volume in recovery keeps no cursor: rows scanned before a
    /// restart are no longer proven present, so recovery always starts from the beginning.
    pub fn set_scan_cursor(&self, volume_row_id: VolumeRowId, cursor: &[u8]) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        let cursor_opt: Option<&[u8]> = if cursor.is_empty() {
            None
        } else {
            Some(cursor)
        };
        conn.execute(
            "UPDATE volumes SET scan_cursor=?1 WHERE id=?2 AND recovery_pending=0;",
            params![cursor_opt, volume_row_id.0],
        )
        .is_ok()
    }

    /// Marks a first scan complete. Refused while recovery is pending, because a scan alone does not
    /// remove rows that disappeared before it.
    pub fn mark_scan_complete(&self, volume_row_id: VolumeRowId) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        conn.execute(
            "UPDATE volumes SET scan_complete=1, scan_cursor=NULL WHERE id=?1 AND recovery_pending=0;",
            params![volume_row_id.0],
        )
        .is_ok_and(|updated| updated == 1)
    }

    pub fn set_last_reconciliation_time(
        &self,
        volume_row_id: VolumeRowId,
        now_timestamp: u64,
    ) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        conn.execute(
            "UPDATE volumes SET last_reconciliation_time=?1 WHERE id=?2;",
            params![now_timestamp as i64, volume_row_id.0],
        )
        .is_ok()
    }

    pub fn forget_volume(&self, volume_row_id: VolumeRowId) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        if !exec_sql(conn, "BEGIN IMMEDIATE;") {
            return false;
        }

        let eligible = conn
            .query_row(
                "SELECT available FROM volumes WHERE id=?1;",
                params![volume_row_id.0],
                |row| row.get::<_, i32>(0),
            )
            .ok()
            == Some(0);
        if !eligible {
            let _ = exec_sql(conn, "ROLLBACK;");
            return false;
        }

        let mut ok = conn
            .execute(
                "DELETE FROM entries WHERE volume_id=?1;",
                params![volume_row_id.0],
            )
            .is_ok();
        if ok {
            ok = candidate_index_remove_volume(conn, volume_row_id.0);
        }
        if ok {
            ok = conn
                .execute("DELETE FROM volumes WHERE id=?1;", params![volume_row_id.0])
                .is_ok();
        }
        if ok {
            ok = bump_compact_mutation_seq(conn);
        }
        if ok && exec_sql(conn, "COMMIT;") {
            true
        } else {
            let _ = exec_sql(conn, "ROLLBACK;");
            false
        }
    }

    // --- Entries ---

    pub fn apply_batch(&self, volume_row_id: VolumeRowId, changes: &[EntryChange]) -> bool {
        self.apply_batch_detailed(volume_row_id, changes).is_some()
    }

    /// Applies `changes` atomically inside one `BEGIN IMMEDIATE` transaction and returns exact
    /// committed effective-change counts (`inserted`, `renamed`, `metadata_changed`, `removed`,
    /// `unchanged`, `candidate_term_updates`). Skips redundant SQLite writes, FTS5 term rewrites,
    /// and `compact_mutation_seq` bumps for logically identical rows under their field masks.
    pub fn apply_batch_detailed(
        &self,
        volume_row_id: VolumeRowId,
        changes: &[EntryChange],
    ) -> Option<BatchApplyStats> {
        let conn = self.conn.as_ref()?;
        if changes.is_empty() {
            return Some(BatchApplyStats::default());
        }
        if !exec_sql(conn, "BEGIN IMMEDIATE;") {
            return None;
        }

        let Some(stats) = apply_batch_inner(conn, volume_row_id, changes) else {
            let _ = exec_sql(conn, "ROLLBACK;");
            return None;
        };
        if stats.effective_changes() > 0 && !bump_compact_mutation_seq(conn) {
            let _ = exec_sql(conn, "ROLLBACK;");
            return None;
        }
        if !exec_sql(conn, "COMMIT;") {
            let _ = exec_sql(conn, "ROLLBACK;");
            return None;
        }
        Some(stats)
    }

    /// Explicitly rebuilds and repairs the FTS5 candidate-name index (`entry_name_terms`,
    /// `entry_name_index_map`, `entry_name_exceptions`) from authoritative `entries`.
    pub fn repair_candidate_index(&self) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        rebuild_candidate_index(conn, None)
    }

    pub fn for_each_entry(
        &self,
        volume_row_id: VolumeRowId,
        mut visitor: impl FnMut(&EntryRecord),
    ) -> bool {
        self.for_each_entry_until(volume_row_id, |rec| {
            visitor(rec);
            true
        })
    }

    pub fn for_each_entry_until(
        &self,
        volume_row_id: VolumeRowId,
        mut visitor: impl FnMut(&EntryRecord) -> bool,
    ) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, \
             allocated_size_bytes, creation_time, last_modified_time, last_access_time, attributes \
             FROM entries WHERE volume_id=?1;",
        ) else {
            return false;
        };
        let Ok(mut rows) = stmt.query(params![volume_row_id.0]) else {
            return false;
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    let Ok(record) = read_entry_record(row) else {
                        return false;
                    };
                    if !visitor(&record) {
                        return true;
                    }
                }
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }

    /// Streams every entry on `volume_row_id` as a borrowed zero-allocation UTF-8 view
    /// directly from SQLite without intermediate UTF-16 `Vec<u16>` allocations.
    pub fn for_each_entry_utf8(
        &self,
        volume_row_id: VolumeRowId,
        mut visitor: impl FnMut(&EntryUtf8View<'_>),
    ) -> bool {
        self.for_each_entry_utf8_until(volume_row_id, |view| {
            visitor(view);
            true
        })
    }

    /// Streams entries on `volume_row_id` as borrowed UTF-8 views until `visitor` returns `false`.
    pub fn for_each_entry_utf8_until(
        &self,
        volume_row_id: VolumeRowId,
        visitor: impl FnMut(&EntryUtf8View<'_>) -> bool,
    ) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        stream_entries_utf8_on_conn(conn, volume_row_id, None, visitor)
    }

    #[doc(hidden)]
    pub fn for_each_entry_utf8_until_with_fault(
        &self,
        volume_row_id: VolumeRowId,
        fault: Option<&(dyn Fn(VolumeRowId, usize) -> bool + Send + Sync)>,
        visitor: impl FnMut(&EntryUtf8View<'_>) -> bool,
    ) -> bool {
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        stream_entries_utf8_on_conn(conn, volume_row_id, fault, visitor)
    }

    pub fn find_entry(&self, volume_row_id: VolumeRowId, frn: FileId) -> Option<EntryRecord> {
        let conn = self.conn.as_ref()?;
        conn.query_row(
            "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, \
             allocated_size_bytes, creation_time, last_modified_time, last_access_time, attributes \
             FROM entries WHERE volume_id=?1 AND frn_low=?2 AND frn_high=?3;",
            params![volume_row_id.0, frn.low as i64, frn.high as i64],
            read_entry_record,
        )
        .optional()
        .ok()?
    }

    pub fn list_entry_ids(&self, volume_row_id: VolumeRowId) -> (Vec<FileId>, bool) {
        let Some(conn) = self.conn.as_ref() else {
            return (Vec::new(), false);
        };
        let Ok(mut stmt) =
            conn.prepare("SELECT frn_low, frn_high FROM entries WHERE volume_id=?1;")
        else {
            return (Vec::new(), false);
        };
        let Ok(mut rows) = stmt.query(params![volume_row_id.0]) else {
            return (Vec::new(), false);
        };
        let mut result = Vec::new();
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    let Ok(low) = row.get::<_, i64>(0) else {
                        return (result, false);
                    };
                    let Ok(high) = row.get::<_, i64>(1) else {
                        return (result, false);
                    };
                    result.push(FileId::new(low as u64, high as u64));
                }
                Ok(None) => return (result, true),
                Err(_) => return (result, false),
            }
        }
    }

    /// Keyset-paginated entry ID scan in SQLite's clustered primary-key order
    /// `(frn_low ASC, frn_high ASC)` using signed `i64` tuple ordering.
    /// Reuses `out`, writing at most `limit` IDs and returning `(has_more, ok)`.
    pub fn list_entry_ids_page_into(
        &self,
        volume_row_id: VolumeRowId,
        after: Option<FileId>,
        limit: usize,
        out: &mut Vec<FileId>,
    ) -> (bool, bool) {
        out.clear();
        let Some(conn) = self.conn.as_ref() else {
            return (false, false);
        };
        if limit == 0 {
            return (false, true);
        }
        let fetch_limit = (limit.saturating_add(1)).min(i64::MAX as usize) as i64;
        let mut stmt = match after {
            None => match conn.prepare(
                "SELECT frn_low, frn_high FROM entries \
                 WHERE volume_id=?1 \
                 ORDER BY frn_low ASC, frn_high ASC \
                 LIMIT ?2;",
            ) {
                Ok(s) => s,
                Err(_) => return (false, false),
            },
            Some(_) => match conn.prepare(
                "SELECT frn_low, frn_high FROM entries \
                 WHERE volume_id=?1 AND (frn_low, frn_high) > (?2, ?3) \
                 ORDER BY frn_low ASC, frn_high ASC \
                 LIMIT ?4;",
            ) {
                Ok(s) => s,
                Err(_) => return (false, false),
            },
        };
        let mut rows = match after {
            None => match stmt.query(params![volume_row_id.0, fetch_limit]) {
                Ok(r) => r,
                Err(_) => return (false, false),
            },
            Some(cursor) => match stmt.query(params![
                volume_row_id.0,
                cursor.low as i64,
                cursor.high as i64,
                fetch_limit
            ]) {
                Ok(r) => r,
                Err(_) => return (false, false),
            },
        };
        let mut has_more = false;
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    if out.len() >= limit {
                        has_more = true;
                        break;
                    }
                    let Ok(low) = row.get::<_, i64>(0) else {
                        return (false, false);
                    };
                    let Ok(high) = row.get::<_, i64>(1) else {
                        return (false, false);
                    };
                    out.push(FileId::new(low as u64, high as u64));
                }
                Ok(None) => break,
                Err(_) => return (false, false),
            }
        }
        (has_more, true)
    }

    /// Convenience allocating wrapper around [`Self::list_entry_ids_page_into`].
    pub fn list_entry_ids_page(
        &self,
        volume_row_id: VolumeRowId,
        after: Option<FileId>,
        limit: usize,
    ) -> (Vec<FileId>, bool, bool) {
        let mut out = Vec::with_capacity(limit.min(4096));
        let (has_more, ok) = self.list_entry_ids_page_into(volume_row_id, after, limit, &mut out);
        (out, has_more, ok)
    }

    pub fn count_entries(&self, volume_row_id: VolumeRowId) -> u64 {
        let Some(conn) = self.conn.as_ref() else {
            return 0;
        };
        conn.query_row(
            "SELECT COUNT(*) FROM entries WHERE volume_id=?1;",
            params![volume_row_id.0],
            |row| row.get::<_, i64>(0),
        )
        .map(|v| v.max(0) as u64)
        .unwrap_or(0)
    }

    pub fn count_entries_up_to(&self, volume_row_id: VolumeRowId, limit: u64) -> u64 {
        let Some(conn) = self.conn.as_ref() else {
            return 0;
        };
        if limit == 0 {
            return 0;
        }
        let clamped = limit.min(i64::MAX as u64) as i64;
        conn.query_row(
            "SELECT COUNT(*) FROM (SELECT 1 FROM entries WHERE volume_id=?1 LIMIT ?2);",
            params![volume_row_id.0, clamped],
            |row| row.get::<_, i64>(0),
        )
        .map(|v| v.max(0) as u64)
        .unwrap_or(0)
    }

    pub fn get_folder_aggregate(
        &self,
        volume_row_id: VolumeRowId,
        parent_frn: FileId,
    ) -> FolderAggregateResult {
        let Some(conn) = self.conn.as_ref() else {
            return FolderAggregateResult::default();
        };
        query_folder_aggregate(conn, volume_row_id, parent_frn).0
    }

    pub fn get_folder_aggregate_with_stats(
        &self,
        volume_row_id: VolumeRowId,
        parent_frn: FileId,
    ) -> (FolderAggregateResult, FolderAggregateTraversalStats) {
        let Some(conn) = self.conn.as_ref() else {
            return (
                FolderAggregateResult::default(),
                FolderAggregateTraversalStats::default(),
            );
        };
        let (res, _ok, stats) =
            query_folder_aggregate_until(conn, volume_row_id, parent_frn, &mut || false, None);
        (res, stats)
    }
}

// --- Shared internal helpers for `Store` and `StoreReadSession` ---

const K_VOLUME_COLUMNS: &str = "id, volume_guid, serial_number, available, last_seen_time, \
     journal_id, resume_usn, scan_cursor, scan_complete, last_reconciliation_time, recovery_pending";

fn read_volume_metadata_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VolumeMetadata> {
    let row_id = VolumeRowId(row.get::<_, i64>(0)?);
    let guid_blob: Vec<u8> = row.get(1)?;
    let mut volume_guid = [0u8; 16];
    if guid_blob.len() == 16 {
        volume_guid.copy_from_slice(&guid_blob);
    }
    let serial_number = row.get::<_, i64>(2)? as u32;
    let available = row.get::<_, i32>(3)? != 0;
    let last_seen_time = row.get::<_, i64>(4)? as u64;
    let journal_id: Option<i64> = row.get(5)?;
    let resume_usn = row.get::<_, i64>(6)? as u64;
    let scan_cursor: Option<Vec<u8>> = row.get(7)?;
    let scan_complete = row.get::<_, i32>(8)? != 0;
    let last_reconciliation_time = row.get::<_, i64>(9)? as u64;
    let recovery_pending = row.get::<_, i32>(10)? != 0;

    Ok(VolumeMetadata {
        row_id,
        key: VolumeKey {
            volume_guid,
            serial_number,
        },
        available,
        last_seen_time,
        journal_id: journal_id.map(|v| v as u64),
        resume_usn,
        scan_cursor: scan_cursor.unwrap_or_default(),
        scan_complete,
        entry_count: 0,
        last_reconciliation_time,
        recovery_pending,
    })
}

/// Older databases did not record that recovery was under way. An incomplete volume that already has
/// rows may hold stale ones, so it is treated as pending. Every other volume keeps its progress.
fn add_recovery_pending_column(conn: &Connection) -> bool {
    let ok = exec_sql(conn, "BEGIN IMMEDIATE;")
        && exec_sql(
            conn,
            "ALTER TABLE volumes ADD COLUMN recovery_pending INTEGER NOT NULL DEFAULT 0;",
        )
        && exec_sql(
            conn,
            "UPDATE volumes SET recovery_pending=1, scan_cursor=NULL WHERE scan_complete=0 \
             AND EXISTS (SELECT 1 FROM entries WHERE entries.volume_id=volumes.id);",
        )
        && exec_sql(conn, "COMMIT;");
    if !ok {
        let _ = exec_sql(conn, "ROLLBACK;");
    }
    ok
}

/// Returns digest 0, which no caller accepts as fresh, when any of the evidence cannot be read.
pub(crate) fn compute_compact_freshness_digest_and_counts_on_conn(
    conn: &Connection,
) -> (u64, std::collections::HashMap<VolumeRowId, u64>) {
    read_compact_freshness_evidence(conn).unwrap_or_default()
}

fn read_compact_freshness_evidence(
    conn: &Connection,
) -> rusqlite::Result<(u64, std::collections::HashMap<VolumeRowId, u64>)> {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x0100_0000_01b3);
    };
    let read = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0));

    let mutation_seq = read("SELECT compact_mutation_seq FROM store_maintenance_meta WHERE id=1;")?;

    let mut counts_by_vol = std::collections::HashMap::new();
    let mut total_entries: u64 = 0;
    {
        let mut stmt =
            conn.prepare("SELECT volume_id, COUNT(*) FROM entries GROUP BY volume_id;")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let cnt = row.get::<_, i64>(1)?.max(0) as u64;
            counts_by_vol.insert(VolumeRowId(row.get(0)?), cnt);
            total_entries = total_entries.saturating_add(cnt);
        }
    }

    mix(&mut h, mutation_seq as u64);
    mix(&mut h, total_entries);
    mix(
        &mut h,
        read("SELECT COALESCE(MAX(term_rowid), 0) FROM entry_name_index_map;")? as u64,
    );
    mix(&mut h, read("PRAGMA user_version;")? as u64);

    let mut stmt = conn.prepare(
        "SELECT id, serial_number, available, journal_id, resume_usn, \
         scan_complete, last_reconciliation_time FROM volumes ORDER BY id;",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        for column in 0..7 {
            mix(
                &mut h,
                row.get::<_, Option<i64>>(column)?.unwrap_or(0) as u64,
            );
        }
    }
    // Never return 0 for a readable DB so 0 unambiguously means "not known to be fresh".
    Ok((if h == 0 { 1 } else { h }, counts_by_vol))
}

pub(crate) fn stream_entries_utf8_on_conn(
    conn: &Connection,
    volume_row_id: VolumeRowId,
    fault: Option<&(dyn Fn(VolumeRowId, usize) -> bool + Send + Sync)>,
    mut visitor: impl FnMut(&EntryUtf8View<'_>) -> bool,
) -> bool {
    let Ok(mut stmt) = conn.prepare(
        "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, \
         allocated_size_bytes, creation_time, last_modified_time, last_access_time, attributes \
         FROM entries WHERE volume_id=?1;",
    ) else {
        return false;
    };
    let Ok(mut rows) = stmt.query(params![volume_row_id.0]) else {
        return false;
    };
    let mut yielded = 0usize;
    loop {
        if fault.is_some_and(|f| f(volume_row_id, yielded)) {
            return false;
        }
        match rows.next() {
            Ok(Some(row)) => {
                let Ok(frn_low) = row.get::<_, i64>(0) else {
                    return false;
                };
                let Ok(frn_high) = row.get::<_, i64>(1) else {
                    return false;
                };
                let Ok(parent_low) = row.get::<_, i64>(2) else {
                    return false;
                };
                let Ok(parent_high) = row.get::<_, i64>(3) else {
                    return false;
                };
                let Ok(name_ref) = row.get_ref(4) else {
                    return false;
                };
                let name_bytes = match name_ref {
                    rusqlite::types::ValueRef::Text(b) => b,
                    rusqlite::types::ValueRef::Blob(b) => b,
                    _ => &[],
                };
                let Ok(size_bytes) = row.get::<_, i64>(5) else {
                    return false;
                };
                let Ok(alloc_col) = row.get::<_, Option<i64>>(6) else {
                    return false;
                };
                let (allocated_size_known, allocated_size_bytes) = match alloc_col {
                    Some(v) => (true, v as u64),
                    None => (false, 0),
                };
                let Ok(creation_time) = row.get::<_, i64>(7) else {
                    return false;
                };
                let Ok(last_modified_time) = row.get::<_, i64>(8) else {
                    return false;
                };
                let Ok(last_access_time) = row.get::<_, i64>(9) else {
                    return false;
                };
                let Ok(attributes) = row.get::<_, i64>(10) else {
                    return false;
                };

                let view = EntryUtf8View {
                    id: FileId::new(frn_low as u64, frn_high as u64),
                    parent_id: FileId::new(parent_low as u64, parent_high as u64),
                    name_bytes,
                    size_bytes: size_bytes as u64,
                    allocated_size_bytes,
                    allocated_size_known,
                    creation_time: creation_time as u64,
                    last_modified_time: last_modified_time as u64,
                    last_access_time: last_access_time as u64,
                    attributes: attributes as u32,
                };
                yielded += 1;
                if !visitor(&view) {
                    return true;
                }
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

pub(crate) fn read_entry_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<EntryRecord> {
    let id = FileId::new(row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64);
    let parent_id = FileId::new(row.get::<_, i64>(2)? as u64, row.get::<_, i64>(3)? as u64);
    let name_ref = row.get_ref(4)?;
    let name_bytes = match name_ref {
        rusqlite::types::ValueRef::Text(b) => b,
        rusqlite::types::ValueRef::Blob(b) => b,
        _ => &[],
    };
    let name = utf8_bytes_to_utf16(name_bytes);
    let size_bytes = row.get::<_, i64>(5)? as u64;
    let alloc_col: Option<i64> = row.get(6)?;
    let (allocated_size_known, allocated_size_bytes) = match alloc_col {
        Some(v) => (true, v as u64),
        None => (false, 0),
    };
    let creation_time = row.get::<_, i64>(7)? as u64;
    let last_modified_time = row.get::<_, i64>(8)? as u64;
    let last_access_time = row.get::<_, i64>(9)? as u64;
    let attributes = row.get::<_, i64>(10)? as u32;

    Ok(EntryRecord {
        id,
        parent_id,
        name,
        size_bytes,
        allocated_size_bytes,
        allocated_size_known,
        creation_time,
        last_modified_time,
        last_access_time,
        attributes,
    })
}

fn utf16_into_utf8(units: &[u16], out: &mut String) {
    out.clear();
    if units.iter().all(|&u| u <= 0x7F) {
        out.reserve(units.len());
        // SAFETY: Every code unit is `<= 0x7F`, so writing each low byte yields valid UTF-8.
        let buf = unsafe { out.as_mut_vec() };
        buf.extend(units.iter().map(|&u| u as u8));
        return;
    }
    for decoded in char::decode_utf16(units.iter().copied()) {
        out.push(decoded.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
}

pub(crate) fn utf8_bytes_to_utf16(bytes: &[u8]) -> Vec<u16> {
    if bytes.iter().all(|&b| b < 0x80) {
        return bytes.iter().map(|&b| u16::from(b)).collect();
    }
    String::from_utf8_lossy(bytes).encode_utf16().collect()
}

#[inline]
fn fold_ascii_utf8_cow(utf8: &str) -> Cow<'_, str> {
    if !utf8.bytes().any(|b| b.is_ascii_uppercase()) {
        return Cow::Borrowed(utf8);
    }
    let bytes: Vec<u8> = utf8
        .bytes()
        .map(|b| if b.is_ascii_uppercase() { b + 0x20 } else { b })
        .collect();
    // SAFETY: Transforming ASCII `A..=Z` (`0x41..=0x5A`) to `a..=z` (`0x61..=0x7A`)
    // preserves all multi-byte UTF-8 sequences verbatim and produces valid UTF-8.
    Cow::Owned(unsafe { String::from_utf8_unchecked(bytes) })
}

pub(crate) fn fold_ascii_utf8(utf8: &str) -> String {
    fold_ascii_utf8_cow(utf8).into_owned()
}

pub(crate) fn exec_sql(conn: &Connection, sql: &str) -> bool {
    conn.execute_batch(sql).is_ok()
}

fn bump_compact_mutation_seq(conn: &Connection) -> bool {
    conn.execute(
        "INSERT INTO store_maintenance_meta (id, compact_mutation_seq) VALUES (1, 1) \
         ON CONFLICT(id) DO UPDATE SET compact_mutation_seq = compact_mutation_seq + 1;",
        [],
    )
    .is_ok()
}

pub(crate) fn is_in_memory_database_path(path: &str) -> bool {
    path.is_empty()
        || path == ":memory:"
        || path.starts_with("file::memory:")
        || path.contains("mode=memory")
}

pub(crate) fn query_sqlite_mmap_size(conn: Option<&Connection>) -> i64 {
    let Some(c) = conn else {
        return -1;
    };
    c.query_row("PRAGMA mmap_size;", [], |row| row.get::<_, i64>(0))
        .unwrap_or(-1)
}

const K_AGGREGATE_SQL_BATCH_SIZE: usize = 64;

pub(crate) fn query_folder_aggregate(
    conn: &Connection,
    volume_row_id: VolumeRowId,
    parent_frn: FileId,
) -> (FolderAggregateResult, bool) {
    let (res, ok, _stats) =
        query_folder_aggregate_until(conn, volume_row_id, parent_frn, &mut || false, None);
    (res, ok)
}

pub(crate) fn query_folder_aggregate_until(
    conn: &Connection,
    volume_row_id: VolumeRowId,
    parent_frn: FileId,
    cancelled: &mut dyn FnMut() -> bool,
    mut on_batch: Option<&mut dyn FnMut(usize)>,
) -> (FolderAggregateResult, bool, FolderAggregateTraversalStats) {
    let mut result = FolderAggregateResult::default();
    let mut stats = FolderAggregateTraversalStats::default();
    if cancelled() {
        stats.cancelled = true;
        return (result, false, stats);
    }

    stats.sql_statements += 1;
    let exists: Option<i32> = match conn
        .query_row(
            "SELECT 1 FROM entries WHERE volume_id=?1 AND frn_low=?2 AND frn_high=?3;",
            params![
                volume_row_id.0,
                parent_frn.low as i64,
                parent_frn.high as i64
            ],
            |row| row.get(0),
        )
        .optional()
    {
        Ok(v) => v,
        Err(_) => return (result, false, stats),
    };
    if exists.is_none() {
        return (result, true, stats);
    }

    let Ok(mut single_stmt) = conn.prepare(
        "SELECT frn_low, frn_high, parent_frn_low, size_bytes, allocated_size_bytes, attributes \
         FROM entries INDEXED BY idx_entries_parent \
         WHERE volume_id=?1 AND parent_frn_low=?2 AND parent_frn_high=?3;",
    ) else {
        return (result, false, stats);
    };
    let mut batch_stmt: Option<rusqlite::Statement<'_>> = None;

    let mut frontier = std::collections::VecDeque::new();
    frontier.push_back((parent_frn, 0usize));
    let mut visited_dirs: HashSet<FileId> = HashSet::new();
    visited_dirs.insert(parent_frn);
    stats.peak_visited_dirs = 1;
    stats.peak_frontier_dirs = 1;

    let mut overflowed = false;
    let mut cycle_or_depth_exceeded = false;
    let mut batch_lows: Vec<i64> = Vec::with_capacity(K_AGGREGATE_SQL_BATCH_SIZE);
    let mut batch_params_buf: Vec<i64> = Vec::with_capacity(K_AGGREGATE_SQL_BATCH_SIZE + 2);

    while let Some((first_frn, batch_depth)) = frontier.pop_front() {
        if cancelled() {
            stats.cancelled = true;
            return (FolderAggregateResult::default(), false, stats);
        }

        let batch_high = first_frn.high;
        batch_lows.clear();
        batch_lows.push(first_frn.low as i64);
        while batch_lows.len() < K_AGGREGATE_SQL_BATCH_SIZE {
            if let Some(&(next_frn, next_depth)) = frontier.front()
                && next_depth == batch_depth
                && next_frn.high == batch_high
            {
                frontier.pop_front();
                batch_lows.push(next_frn.low as i64);
            } else {
                break;
            }
        }

        if let Some(ref mut hook) = on_batch {
            hook(stats.sql_statements);
            if cancelled() {
                stats.cancelled = true;
                return (FolderAggregateResult::default(), false, stats);
            }
        }

        stats.sql_statements += 1;
        let rows_res = if batch_lows.len() == 1 {
            single_stmt.query(params![volume_row_id.0, batch_lows[0], batch_high as i64])
        } else {
            if batch_stmt.is_none() {
                let mut sql = String::from(
                    "SELECT frn_low, frn_high, parent_frn_low, size_bytes, allocated_size_bytes, attributes \
                     FROM entries INDEXED BY idx_entries_parent \
                     WHERE volume_id=?1 AND parent_frn_high=?2 AND parent_frn_low IN (",
                );
                for idx in 0..K_AGGREGATE_SQL_BATCH_SIZE {
                    if idx > 0 {
                        sql.push(',');
                    }
                    sql.push('?');
                    sql.push_str(&(idx + 3).to_string());
                }
                sql.push_str(");");
                let Ok(stmt) = conn.prepare(&sql) else {
                    return (FolderAggregateResult::default(), false, stats);
                };
                batch_stmt = Some(stmt);
            }
            batch_params_buf.clear();
            batch_params_buf.push(volume_row_id.0);
            batch_params_buf.push(batch_high as i64);
            batch_params_buf.extend_from_slice(&batch_lows);
            let pad = batch_lows[0];
            batch_params_buf.resize(K_AGGREGATE_SQL_BATCH_SIZE + 2, pad);
            batch_stmt
                .as_mut()
                .expect("batch_stmt prepared")
                .query(rusqlite::params_from_iter(batch_params_buf.iter()))
        };

        let Ok(mut rows) = rows_res else {
            return (FolderAggregateResult::default(), false, stats);
        };

        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    let Ok(low) = row.get::<_, i64>(0) else {
                        return (FolderAggregateResult::default(), false, stats);
                    };
                    let Ok(high) = row.get::<_, i64>(1) else {
                        return (FolderAggregateResult::default(), false, stats);
                    };
                    let Ok(parent_low) = row.get::<_, i64>(2) else {
                        return (FolderAggregateResult::default(), false, stats);
                    };
                    let child_frn = FileId::new(low as u64, high as u64);
                    let row_parent = FileId::new(parent_low as u64, batch_high);
                    if child_frn == row_parent {
                        continue;
                    }
                    let size_bytes = row.get::<_, i64>(3).unwrap_or(0) as u64;
                    let alloc_opt = row.get::<_, Option<i64>>(4).unwrap_or(None);
                    let attributes = row.get::<_, i64>(5).unwrap_or(0) as u32;
                    let is_dir_candidate =
                        (attributes & K_FILE_ATTRIBUTE_DIRECTORY) != 0 || attributes == 0;

                    if is_dir_candidate {
                        if !visited_dirs.insert(child_frn) {
                            cycle_or_depth_exceeded = true;
                            continue;
                        }
                    } else if child_frn == parent_frn {
                        cycle_or_depth_exceeded = true;
                        continue;
                    }

                    result.item_count += 1;
                    saturating_add_assign(
                        &mut result.total_size_bytes,
                        size_bytes,
                        &mut overflowed,
                    );
                    result.allocated_bytes_total_count += 1;
                    if let Some(alloc_val) = alloc_opt {
                        saturating_add_assign(
                            &mut result.total_allocated_size_bytes,
                            alloc_val as u64,
                            &mut overflowed,
                        );
                        result.allocated_bytes_known_count += 1;
                    }
                    if is_dir_candidate {
                        if batch_depth + 1 >= K_MAX_FOLDER_AGGREGATE_DEPTH {
                            cycle_or_depth_exceeded = true;
                        } else {
                            frontier.push_back((child_frn, batch_depth + 1));
                        }
                    }
                }
                Ok(None) => break,
                Err(_) => return (FolderAggregateResult::default(), false, stats),
            }
        }
        stats.peak_visited_dirs = stats.peak_visited_dirs.max(visited_dirs.len());
        stats.peak_frontier_dirs = stats.peak_frontier_dirs.max(frontier.len());
    }

    result.truncated_or_overflowed = overflowed || cycle_or_depth_exceeded;
    result.complete = !result.truncated_or_overflowed
        && result.allocated_bytes_known_count == result.allocated_bytes_total_count;
    (result, true, stats)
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

fn classify_rusqlite_error(err: &rusqlite::Error) -> IntegrityVerdict {
    match err {
        rusqlite::Error::SqliteFailure(ffi_err, _) => {
            Store::classify_integrity_step(ffi_err.extended_code.get())
        }
        _ => IntegrityVerdict::Inconclusive,
    }
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let sql = format!("PRAGMA table_info({table});");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

struct CandidateStatements<'conn, 't> {
    map_upsert: rusqlite::Statement<'conn>,
    terms_insert: rusqlite::Statement<'conn>,
    lookup: Option<rusqlite::Statement<'conn>>,
    terms_lookup: Option<rusqlite::Statement<'conn>>,
    terms_update: Option<rusqlite::Statement<'conn>>,
    exception_exists: Option<rusqlite::Statement<'conn>>,
    mark_exception: Option<rusqlite::Statement<'conn>>,
    clear_exception: Option<rusqlite::Statement<'conn>>,
    clear_term: Option<rusqlite::Statement<'conn>>,
    clear_map: Option<rusqlite::Statement<'conn>>,
    timings: Option<&'t mut OpenPhaseTimings>,
}

impl<'conn, 't> CandidateStatements<'conn, 't> {
    fn prepare(
        conn: &'conn Connection,
        timings: Option<&'t mut OpenPhaseTimings>,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            map_upsert: conn.prepare(
                "INSERT INTO entry_name_index_map(volume_id, frn_low, frn_high) VALUES(?1,?2,?3) \
                 ON CONFLICT(volume_id, frn_low, frn_high) DO NOTHING;",
            )?,
            terms_insert: conn
                .prepare("INSERT INTO entry_name_terms(rowid, name_folded) VALUES(?1,?2);")?,
            lookup: None,
            terms_lookup: None,
            terms_update: None,
            exception_exists: None,
            mark_exception: None,
            clear_exception: None,
            clear_term: None,
            clear_map: None,
            timings,
        })
    }

    fn lookup_stmt(
        &mut self,
        conn: &'conn Connection,
    ) -> rusqlite::Result<&mut rusqlite::Statement<'conn>> {
        if self.lookup.is_none() {
            self.lookup = Some(conn.prepare(
                "SELECT term_rowid FROM entry_name_index_map \
                 WHERE volume_id=?1 AND frn_low=?2 AND frn_high=?3;",
            )?);
        }
        Ok(self.lookup.as_mut().expect("prepared"))
    }

    fn terms_lookup_stmt(
        &mut self,
        conn: &'conn Connection,
    ) -> rusqlite::Result<&mut rusqlite::Statement<'conn>> {
        if self.terms_lookup.is_none() {
            self.terms_lookup =
                Some(conn.prepare("SELECT name_folded FROM entry_name_terms WHERE rowid=?1;")?);
        }
        Ok(self.terms_lookup.as_mut().expect("prepared"))
    }

    fn terms_update_stmt(
        &mut self,
        conn: &'conn Connection,
    ) -> rusqlite::Result<&mut rusqlite::Statement<'conn>> {
        if self.terms_update.is_none() {
            self.terms_update =
                Some(conn.prepare("UPDATE entry_name_terms SET name_folded=?1 WHERE rowid=?2;")?);
        }
        Ok(self.terms_update.as_mut().expect("prepared"))
    }

    fn exception_exists_stmt(
        &mut self,
        conn: &'conn Connection,
    ) -> rusqlite::Result<&mut rusqlite::Statement<'conn>> {
        if self.exception_exists.is_none() {
            self.exception_exists =
                Some(conn.prepare("SELECT 1 FROM entry_name_exceptions WHERE term_rowid=?1;")?);
        }
        Ok(self.exception_exists.as_mut().expect("prepared"))
    }

    fn mark_exception_stmt(
        &mut self,
        conn: &'conn Connection,
    ) -> rusqlite::Result<&mut rusqlite::Statement<'conn>> {
        if self.mark_exception.is_none() {
            self.mark_exception =
                Some(conn.prepare(
                    "INSERT OR IGNORE INTO entry_name_exceptions(term_rowid) VALUES(?1);",
                )?);
        }
        Ok(self.mark_exception.as_mut().expect("prepared"))
    }

    fn clear_exception_stmt(
        &mut self,
        conn: &'conn Connection,
    ) -> rusqlite::Result<&mut rusqlite::Statement<'conn>> {
        if self.clear_exception.is_none() {
            self.clear_exception =
                Some(conn.prepare("DELETE FROM entry_name_exceptions WHERE term_rowid=?1;")?);
        }
        Ok(self.clear_exception.as_mut().expect("prepared"))
    }

    fn clear_term_stmt(
        &mut self,
        conn: &'conn Connection,
    ) -> rusqlite::Result<&mut rusqlite::Statement<'conn>> {
        if self.clear_term.is_none() {
            self.clear_term = Some(conn.prepare("DELETE FROM entry_name_terms WHERE rowid=?1;")?);
        }
        Ok(self.clear_term.as_mut().expect("prepared"))
    }

    fn clear_map_stmt(
        &mut self,
        conn: &'conn Connection,
    ) -> rusqlite::Result<&mut rusqlite::Statement<'conn>> {
        if self.clear_map.is_none() {
            self.clear_map =
                Some(conn.prepare("DELETE FROM entry_name_index_map WHERE term_rowid=?1;")?);
        }
        Ok(self.clear_map.as_mut().expect("prepared"))
    }
}

fn candidate_index_upsert<'conn>(
    conn: &'conn Connection,
    stmts: &mut CandidateStatements<'conn, '_>,
    key: EntryKey,
    name_utf8: &str,
    name_utf16: &[u16],
    update_name: bool,
) -> CandidateUpsertOutcome {
    if TESTING_CANDIDATE_MAINTENANCE_DISABLED.with(|v| v.load(Ordering::Acquire)) {
        return CandidateUpsertOutcome::Unchanged;
    }
    if candidate_fault_fire() {
        return CandidateUpsertOutcome::Failed;
    }

    let volume_row_id = key.volume_row_id.0;
    let frn_low = key.frn.low;
    let frn_high = key.frn.high;

    let map_start = stmts.timings.as_ref().map(|_| Instant::now());
    let inserted =
        match stmts
            .map_upsert
            .execute(params![volume_row_id, frn_low as i64, frn_high as i64])
        {
            Ok(n) => n,
            Err(_) => return CandidateUpsertOutcome::Failed,
        };
    let (term_rowid, is_fresh_map_row) = if inserted > 0 {
        (conn.last_insert_rowid(), true)
    } else {
        let Ok(lookup) = stmts.lookup_stmt(conn) else {
            return CandidateUpsertOutcome::Failed;
        };
        let rowid: Option<i64> = match lookup
            .query_row(
                params![volume_row_id, frn_low as i64, frn_high as i64],
                |row| row.get(0),
            )
            .optional()
        {
            Ok(v) => v,
            Err(_) => return CandidateUpsertOutcome::Failed,
        };
        let Some(rowid) = rowid else {
            return CandidateUpsertOutcome::Failed;
        };
        (rowid, false)
    };
    if let (Some(t), Some(t0)) = (stmts.timings.as_deref_mut(), map_start) {
        t.candidate_map_ms += elapsed_ms(t0);
        t.candidate_rows_processed += 1;
    }
    if !update_name {
        return if is_fresh_map_row {
            CandidateUpsertOutcome::Inserted
        } else {
            CandidateUpsertOutcome::Unchanged
        };
    }

    let terms_start = stmts.timings.as_ref().map(|_| Instant::now());
    let folded = fold_ascii_utf8_cow(name_utf8);
    let exceptional = name_requires_candidate_side_set(name_utf16);

    if is_fresh_map_row {
        if stmts
            .terms_insert
            .execute(params![term_rowid, folded.as_ref()])
            .is_err()
        {
            return CandidateUpsertOutcome::Failed;
        }
        if let (Some(t), Some(t0)) = (stmts.timings.as_deref_mut(), terms_start) {
            t.candidate_terms_ms += elapsed_ms(t0);
        }
        let exception_start = stmts.timings.as_ref().map(|_| Instant::now());
        if exceptional {
            let Ok(mark_exception) = stmts.mark_exception_stmt(conn) else {
                return CandidateUpsertOutcome::Failed;
            };
            if mark_exception.execute(params![term_rowid]).is_err() {
                return CandidateUpsertOutcome::Failed;
            }
        }
        if let (Some(t), Some(t0)) = (stmts.timings.as_deref_mut(), exception_start) {
            t.candidate_exception_ms += elapsed_ms(t0);
        }
        return CandidateUpsertOutcome::Inserted;
    }

    // Existing row: check current folded term & exception membership so metadata-only
    // updates (e.g. size/mtime/allocation) never rewrite identical FTS5 inverted postings.
    let existing_folded: Option<String> = {
        let Ok(terms_lookup) = stmts.terms_lookup_stmt(conn) else {
            return CandidateUpsertOutcome::Failed;
        };
        match terms_lookup
            .query_row(params![term_rowid], |row| row.get(0))
            .optional()
        {
            Ok(v) => v,
            Err(_) => return CandidateUpsertOutcome::Failed,
        }
    };
    let had_exception: bool = {
        let Ok(ex_stmt) = stmts.exception_exists_stmt(conn) else {
            return CandidateUpsertOutcome::Failed;
        };
        match ex_stmt
            .query_row(params![term_rowid], |row| row.get::<_, i32>(0))
            .optional()
        {
            Ok(v) => v.is_some(),
            Err(_) => return CandidateUpsertOutcome::Failed,
        }
    };

    if existing_folded.as_deref() == Some(folded.as_ref()) && had_exception == exceptional {
        return CandidateUpsertOutcome::Unchanged;
    }

    if existing_folded.as_deref() != Some(folded.as_ref()) {
        if existing_folded.is_some() {
            let Ok(terms_update) = stmts.terms_update_stmt(conn) else {
                return CandidateUpsertOutcome::Failed;
            };
            if terms_update
                .execute(params![folded.as_ref(), term_rowid])
                .is_err()
            {
                return CandidateUpsertOutcome::Failed;
            }
        } else if stmts
            .terms_insert
            .execute(params![term_rowid, folded.as_ref()])
            .is_err()
        {
            return CandidateUpsertOutcome::Failed;
        }
    }
    if let (Some(t), Some(t0)) = (stmts.timings.as_deref_mut(), terms_start) {
        t.candidate_terms_ms += elapsed_ms(t0);
    }

    let exception_start = stmts.timings.as_ref().map(|_| Instant::now());
    if had_exception != exceptional {
        if exceptional {
            let Ok(mark_exception) = stmts.mark_exception_stmt(conn) else {
                return CandidateUpsertOutcome::Failed;
            };
            if mark_exception.execute(params![term_rowid]).is_err() {
                return CandidateUpsertOutcome::Failed;
            }
        } else {
            let Ok(clear_exception) = stmts.clear_exception_stmt(conn) else {
                return CandidateUpsertOutcome::Failed;
            };
            if clear_exception.execute(params![term_rowid]).is_err() {
                return CandidateUpsertOutcome::Failed;
            }
        }
    }
    if let (Some(t), Some(t0)) = (stmts.timings.as_deref_mut(), exception_start) {
        t.candidate_exception_ms += elapsed_ms(t0);
    }
    CandidateUpsertOutcome::Updated
}

fn candidate_index_remove<'conn>(
    conn: &'conn Connection,
    stmts: &mut CandidateStatements<'conn, '_>,
    volume_row_id: i64,
    frn_low: u64,
    frn_high: u64,
) -> bool {
    if TESTING_CANDIDATE_MAINTENANCE_DISABLED.with(|v| v.load(Ordering::Acquire)) {
        return true;
    }
    if candidate_fault_fire() {
        return false;
    }
    let Ok(lookup) = stmts.lookup_stmt(conn) else {
        return false;
    };
    let term_rowid: Option<i64> = match lookup
        .query_row(
            params![volume_row_id, frn_low as i64, frn_high as i64],
            |row| row.get(0),
        )
        .optional()
    {
        Ok(v) => v,
        Err(_) => return false,
    };
    let Some(term_rowid) = term_rowid else {
        return true;
    };
    let Ok(clear_exception) = stmts.clear_exception_stmt(conn) else {
        return false;
    };
    if clear_exception.execute(params![term_rowid]).is_err() {
        return false;
    }
    let Ok(clear_term) = stmts.clear_term_stmt(conn) else {
        return false;
    };
    if clear_term.execute(params![term_rowid]).is_err() {
        return false;
    }
    let Ok(clear_map) = stmts.clear_map_stmt(conn) else {
        return false;
    };
    clear_map.execute(params![term_rowid]).is_ok()
}

fn candidate_index_remove_volume(conn: &Connection, volume_row_id: i64) -> bool {
    let mut rowids = Vec::new();
    {
        let Ok(mut stmt) =
            conn.prepare("SELECT term_rowid FROM entry_name_index_map WHERE volume_id=?1;")
        else {
            return false;
        };
        let Ok(mut rows) = stmt.query(params![volume_row_id]) else {
            return false;
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => match row.get::<_, i64>(0) {
                    Ok(id) => rowids.push(id),
                    Err(_) => return false,
                },
                Ok(None) => break,
                Err(_) => return false,
            }
        }
    }

    let Ok(mut clear_term) = conn.prepare("DELETE FROM entry_name_terms WHERE rowid=?1;") else {
        return false;
    };
    for rowid in rowids {
        if clear_term.execute(params![rowid]).is_err() {
            return false;
        }
    }
    if conn
        .execute(
            "DELETE FROM entry_name_exceptions WHERE term_rowid IN \
             (SELECT term_rowid FROM entry_name_index_map WHERE volume_id=?1);",
            params![volume_row_id],
        )
        .is_err()
    {
        return false;
    }
    conn.execute(
        "DELETE FROM entry_name_index_map WHERE volume_id=?1;",
        params![volume_row_id],
    )
    .is_ok()
}

fn rebuild_candidate_index(conn: &Connection, mut timings: Option<&mut OpenPhaseTimings>) -> bool {
    if !exec_sql(conn, "BEGIN IMMEDIATE;") {
        return false;
    }
    let cleared = exec_sql(conn, "DELETE FROM entry_name_exceptions;")
        && exec_sql(conn, "DELETE FROM entry_name_terms;")
        && exec_sql(conn, "DELETE FROM entry_name_index_map;")
        && exec_sql(conn, "DELETE FROM entry_name_index_meta;")
        && exec_sql(
            conn,
            "INSERT INTO entry_name_index_meta(volume_id, state) VALUES(1, 0) \
             ON CONFLICT(volume_id) DO UPDATE SET state=0;",
        );
    if !cleared || !exec_sql(conn, "COMMIT;") {
        let _ = exec_sql(conn, "ROLLBACK;");
        return false;
    }

    let mut volumes = Vec::new();
    {
        let Ok(mut stmt) = conn.prepare("SELECT id FROM volumes;") else {
            return false;
        };
        let Ok(mut rows) = stmt.query([]) else {
            return false;
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => match row.get::<_, i64>(0) {
                    Ok(id) => volumes.push(id),
                    Err(_) => return false,
                },
                Ok(None) => break,
                Err(_) => return false,
            }
        }
    }

    for volume_row_id in volumes {
        if !exec_sql(conn, "BEGIN IMMEDIATE;") {
            return false;
        }
        let ok = {
            let Ok(mut candidate_stmts) =
                CandidateStatements::prepare(conn, timings.as_deref_mut())
            else {
                let _ = exec_sql(conn, "ROLLBACK;");
                return false;
            };
            let Ok(mut rows_stmt) =
                conn.prepare("SELECT frn_low, frn_high, name FROM entries WHERE volume_id=?1;")
            else {
                let _ = exec_sql(conn, "ROLLBACK;");
                return false;
            };
            let Ok(mut rows) = rows_stmt.query(params![volume_row_id]) else {
                let _ = exec_sql(conn, "ROLLBACK;");
                return false;
            };
            let mut vol_ok = true;
            let mut u16_scratch: Vec<u16> = Vec::with_capacity(64);
            loop {
                match rows.next() {
                    Ok(Some(row)) => {
                        let frn_low = row.get::<_, i64>(0).unwrap_or(0) as u64;
                        let frn_high = row.get::<_, i64>(1).unwrap_or(0) as u64;
                        let name_bytes = match row.get_ref(2) {
                            Ok(rusqlite::types::ValueRef::Text(b)) => b,
                            Ok(rusqlite::types::ValueRef::Blob(b)) => b,
                            _ => &[],
                        };
                        let ok_row = if name_bytes.is_ascii() {
                            // SAFETY: `name_bytes.is_ascii()` guarantees valid UTF-8 and zero
                            // units `> 0x7F`, so `name_requires_candidate_side_set` is false.
                            let name_utf8 = unsafe { std::str::from_utf8_unchecked(name_bytes) };
                            candidate_index_upsert(
                                conn,
                                &mut candidate_stmts,
                                EntryKey::new(
                                    VolumeRowId(volume_row_id),
                                    FileId::new(frn_low, frn_high),
                                ),
                                name_utf8,
                                &[],
                                true,
                            ) != CandidateUpsertOutcome::Failed
                        } else {
                            let name_utf8 = String::from_utf8_lossy(name_bytes);
                            u16_scratch.clear();
                            u16_scratch.extend(name_utf8.encode_utf16());
                            candidate_index_upsert(
                                conn,
                                &mut candidate_stmts,
                                EntryKey::new(
                                    VolumeRowId(volume_row_id),
                                    FileId::new(frn_low, frn_high),
                                ),
                                &name_utf8,
                                &u16_scratch,
                                true,
                            ) != CandidateUpsertOutcome::Failed
                        };
                        if !ok_row {
                            vol_ok = false;
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        vol_ok = false;
                        break;
                    }
                }
            }
            vol_ok
        };
        if !ok || !exec_sql(conn, "COMMIT;") {
            let _ = exec_sql(conn, "ROLLBACK;");
            return false;
        }
    }

    if !exec_sql(conn, "BEGIN IMMEDIATE;") {
        return false;
    }
    let counts_match = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM entry_name_index_map) = (SELECT COUNT(*) FROM entries);",
            [],
            |row| row.get::<_, i32>(0),
        )
        .unwrap_or(0)
        == 1;
    let mut final_ok = counts_match;
    if final_ok {
        let fold_start = Instant::now();
        let host_sig = host_fold_signature();
        if let Some(t) = timings {
            t.host_fold_signature_ms += elapsed_ms(fold_start);
            t.host_fold_signature = host_sig;
        }
        let os_build = current_windows_os_build();
        final_ok = conn
            .execute(
                "UPDATE entry_name_index_meta SET state=1, fold_signature=?1, os_build=?2 WHERE volume_id=1;",
                params![host_sig as i64, os_build],
            )
            .is_ok();
    }
    if !final_ok || !exec_sql(conn, "COMMIT;") {
        let _ = exec_sql(conn, "ROLLBACK;");
        return false;
    }
    true
}

fn apply_batch_inner(
    conn: &Connection,
    volume_row_id: VolumeRowId,
    changes: &[EntryChange],
) -> Option<BatchApplyStats> {
    // Null-safe `IS NOT` WHERE predicate skips redundant SQLite page writes and WAL frames
    // when all masked fields match the existing row (while accurately treating `NULL IS NOT 0`
    // as a real transition from unknown to known-zero allocation).
    let Ok(mut upsert) = conn.prepare(
        "INSERT INTO entries(volume_id, frn_low, frn_high, parent_frn_low, parent_frn_high, \
         name, size_bytes, allocated_size_bytes, creation_time, last_modified_time, \
         last_access_time, attributes) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12) \
         ON CONFLICT(volume_id, frn_low, frn_high) DO UPDATE SET \
         parent_frn_low=CASE WHEN (?13 & 1) != 0 THEN excluded.parent_frn_low ELSE entries.parent_frn_low END, \
         parent_frn_high=CASE WHEN (?13 & 1) != 0 THEN excluded.parent_frn_high ELSE entries.parent_frn_high END, \
         name=CASE WHEN (?13 & 2) != 0 THEN excluded.name ELSE entries.name END, \
         size_bytes=CASE WHEN (?13 & 4) != 0 THEN excluded.size_bytes ELSE entries.size_bytes END, \
         allocated_size_bytes=CASE WHEN (?13 & 128) != 0 THEN excluded.allocated_size_bytes ELSE entries.allocated_size_bytes END, \
         creation_time=CASE WHEN (?13 & 8) != 0 THEN excluded.creation_time ELSE entries.creation_time END, \
         last_modified_time=CASE WHEN (?13 & 16) != 0 THEN excluded.last_modified_time ELSE entries.last_modified_time END, \
         last_access_time=CASE WHEN (?13 & 32) != 0 THEN excluded.last_access_time ELSE entries.last_access_time END, \
         attributes=CASE WHEN (?13 & 64) != 0 THEN excluded.attributes ELSE entries.attributes END \
         WHERE \
         ((?13 & 1) != 0 AND (entries.parent_frn_low IS NOT excluded.parent_frn_low OR entries.parent_frn_high IS NOT excluded.parent_frn_high)) \
         OR ((?13 & 2) != 0 AND entries.name IS NOT excluded.name) \
         OR ((?13 & 4) != 0 AND entries.size_bytes IS NOT excluded.size_bytes) \
         OR ((?13 & 8) != 0 AND entries.creation_time IS NOT excluded.creation_time) \
         OR ((?13 & 16) != 0 AND entries.last_modified_time IS NOT excluded.last_modified_time) \
         OR ((?13 & 32) != 0 AND entries.last_access_time IS NOT excluded.last_access_time) \
         OR ((?13 & 64) != 0 AND entries.attributes IS NOT excluded.attributes) \
         OR ((?13 & 128) != 0 AND entries.allocated_size_bytes IS NOT excluded.allocated_size_bytes);",
    ) else {
        return None;
    };
    let mut remove: Option<rusqlite::Statement<'_>> = None;
    let Ok(mut candidate_stmts) = CandidateStatements::prepare(conn, None) else {
        return None;
    };

    let mut stats = BatchApplyStats::default();
    let mut name_utf8_buf = String::with_capacity(128);
    for change in changes {
        match change.kind {
            EntryChangeKind::Upsert => {
                let record = &change.record;
                let fields = change.fields;
                let has_parent = fields.has(EntryFieldMask::PARENT_ID);
                let has_name = fields.has(EntryFieldMask::NAME);
                let has_size = fields.has(EntryFieldMask::SIZE_BYTES);
                let has_allocated = fields.has(EntryFieldMask::ALLOCATED_SIZE_BYTES);
                let has_creation = fields.has(EntryFieldMask::CREATION_TIME);
                let has_modified = fields.has(EntryFieldMask::LAST_MODIFIED_TIME);
                let has_access = fields.has(EntryFieldMask::LAST_ACCESS_TIME);
                let has_attributes = fields.has(EntryFieldMask::ATTRIBUTES);

                if has_name {
                    utf16_into_utf8(&record.name, &mut name_utf8_buf);
                } else {
                    name_utf8_buf.clear();
                }
                let alloc_param: Option<i64> = if has_allocated && record.allocated_size_known {
                    Some(record.allocated_size_bytes as i64)
                } else {
                    None
                };

                let rows_changed = match upsert.execute(params![
                    volume_row_id.0,
                    record.id.low as i64,
                    record.id.high as i64,
                    if has_parent {
                        record.parent_id.low as i64
                    } else {
                        0
                    },
                    if has_parent {
                        record.parent_id.high as i64
                    } else {
                        0
                    },
                    name_utf8_buf.as_str(),
                    if has_size {
                        record.size_bytes as i64
                    } else {
                        0
                    },
                    alloc_param,
                    if has_creation {
                        record.creation_time as i64
                    } else {
                        0
                    },
                    if has_modified {
                        record.last_modified_time as i64
                    } else {
                        0
                    },
                    if has_access {
                        record.last_access_time as i64
                    } else {
                        0
                    },
                    if has_attributes {
                        i64::from(record.attributes)
                    } else {
                        0
                    },
                    i64::from(fields.bits()),
                ]) {
                    Ok(n) => n,
                    Err(_) => return None,
                };
                if rows_changed == 0 {
                    stats.unchanged += 1;
                    continue;
                }
                match candidate_index_upsert(
                    conn,
                    &mut candidate_stmts,
                    EntryKey::new(volume_row_id, record.id),
                    name_utf8_buf.as_str(),
                    &record.name,
                    has_name,
                ) {
                    CandidateUpsertOutcome::Failed => return None,
                    CandidateUpsertOutcome::Inserted => {
                        stats.inserted += 1;
                        if has_name {
                            stats.candidate_term_updates += 1;
                        }
                    }
                    CandidateUpsertOutcome::Updated => {
                        stats.renamed += 1;
                        stats.candidate_term_updates += 1;
                    }
                    CandidateUpsertOutcome::Unchanged => {
                        stats.metadata_changed += 1;
                    }
                }
            }
            EntryChangeKind::Remove => {
                let remove_stmt = match remove.as_mut() {
                    Some(s) => s,
                    None => {
                        let Ok(s) = conn.prepare(
                            "DELETE FROM entries WHERE volume_id=?1 AND frn_low=?2 AND frn_high=?3;",
                        ) else {
                            return None;
                        };
                        remove.insert(s)
                    }
                };
                let deleted = match remove_stmt.execute(params![
                    volume_row_id.0,
                    change.record.id.low as i64,
                    change.record.id.high as i64,
                ]) {
                    Ok(n) => n,
                    Err(_) => return None,
                };
                if deleted == 0 {
                    continue;
                }
                stats.removed += deleted;
                if !candidate_index_remove(
                    conn,
                    &mut candidate_stmts,
                    volume_row_id.0,
                    change.record.id.low,
                    change.record.id.high,
                ) {
                    return None;
                }
                stats.candidate_term_updates += 1;
            }
        }
    }
    Some(stats)
}

struct ProgressGuard<'conn> {
    conn: &'conn mut Connection,
    installed: bool,
}

impl<'conn> ProgressGuard<'conn> {
    fn install<F>(conn: &'conn mut Connection, should_abort: Option<F>) -> Self
    where
        F: Fn() -> bool + Send + 'static,
    {
        let installed = if let Some(pred) = should_abort {
            conn.progress_handler(K_MAINTENANCE_PROGRESS_OPS_PER_CHECK, Some(pred))
                .is_ok()
        } else {
            false
        };
        Self { conn, installed }
    }
}

impl Drop for ProgressGuard<'_> {
    fn drop(&mut self) {
        if self.installed {
            let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        }
    }
}

#[inline]
fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn now_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn database_file_size(path_utf8: &str) -> u64 {
    if is_in_memory_database_path(path_utf8) {
        return 0;
    }
    std::fs::metadata(Path::new(path_utf8))
        .map(|m| m.len())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn fold_ascii_utf8_preserves_multibyte_and_folds_ascii() {
        assert_eq!(fold_ascii_utf8("already_lower.rs"), "already_lower.rs");
        assert_eq!(fold_ascii_utf8("MixedCase_FILE.TXT"), "mixedcase_file.txt");
        assert_eq!(fold_ascii_utf8("Café_REPORT.md"), "café_report.md");
    }

    #[test]
    fn for_each_entry_utf8_matches_for_each_entry_and_updates_candidate_index() {
        let tmp = TempDir::new().expect("tempdir");
        let db = tmp.path().join("utf8_stream.db");
        let mut store = Store::new();
        assert!(store.open(&db.to_string_lossy()).opened);
        let (vol, created) = store
            .get_or_create_volume(&VolumeKey::new([0x11; 16], 123))
            .expect("vol");
        assert!(created);

        let batch = vec![
            EntryChange::upsert(EntryRecord {
                id: FileId::from_ntfs(5),
                parent_id: FileId::from_ntfs(5),
                name: "C:".encode_utf16().collect(),
                size_bytes: 0,
                allocated_size_bytes: 0,
                allocated_size_known: false,
                attributes: K_FILE_ATTRIBUTE_DIRECTORY,
                ..Default::default()
            }),
            EntryChange::upsert(EntryRecord {
                id: FileId::from_ntfs(10),
                parent_id: FileId::from_ntfs(5),
                name: "Alpha_Report.TXT".encode_utf16().collect(),
                size_bytes: 1234,
                allocated_size_bytes: 0,
                allocated_size_known: true,
                creation_time: 10,
                last_modified_time: 20,
                last_access_time: 30,
                attributes: 0x20,
            }),
            EntryChange::upsert(EntryRecord {
                id: FileId::from_ntfs(11),
                parent_id: FileId::from_ntfs(5),
                name: "Café_Notes.md".encode_utf16().collect(),
                size_bytes: 5678,
                allocated_size_bytes: 8192,
                allocated_size_known: true,
                creation_time: 11,
                last_modified_time: 21,
                last_access_time: 31,
                attributes: 0x20,
            }),
        ];
        assert!(store.apply_batch(vol, &batch));

        // Update existing entry (exercises conflict path in candidate_index_upsert).
        let update = vec![EntryChange::upsert(EntryRecord {
            id: FileId::from_ntfs(10),
            parent_id: FileId::from_ntfs(5),
            name: "Renamed_Report.rs".encode_utf16().collect(),
            size_bytes: 4321,
            allocated_size_bytes: 4096,
            allocated_size_known: true,
            creation_time: 10,
            last_modified_time: 25,
            last_access_time: 35,
            attributes: 0x20,
        })];
        assert!(store.apply_batch(vol, &update));

        let mut via_u16 = Vec::new();
        assert!(store.for_each_entry(vol, |r| via_u16.push(r.clone())));

        let mut via_utf8 = Vec::new();
        assert!(store.for_each_entry_utf8(vol, |v| {
            via_utf8.push(EntryRecord {
                id: v.id,
                parent_id: v.parent_id,
                name: utf8_bytes_to_utf16(v.name_bytes),
                size_bytes: v.size_bytes,
                allocated_size_bytes: v.allocated_size_bytes,
                allocated_size_known: v.allocated_size_known,
                creation_time: v.creation_time,
                last_modified_time: v.last_modified_time,
                last_access_time: v.last_access_time,
                attributes: v.attributes,
            });
        }));
        assert_eq!(via_utf8, via_u16);

        // Early termination check.
        let mut seen = 0usize;
        assert!(store.for_each_entry_utf8_until(vol, |_| {
            seen += 1;
            false
        }));
        assert_eq!(seen, 1);

        // Candidate search on renamed row via read session.
        let mut session = store.open_read_session().expect("read session");
        let mut cands = Vec::new();
        assert!(
            session.for_each_entry_with_ascii_name_until(vol, "renamed_report", |rec| {
                cands.push(rec.id);
                true
            },)
        );
        assert_eq!(cands, vec![FileId::from_ntfs(10)]);
    }

    #[test]
    fn b2_mutation_sensitive_batch_masks_null_zero_unicode_rename_duplicates_rollback_and_repair() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let db_path = tmp.path().join("b2_store.db");
        let mut store = Store::new();
        assert!(store.open(&db_path.to_string_lossy()).opened);

        let key = VolumeKey::new([0xB2; 16], 0xBEEF_00B2);
        let (vol, _) = store.get_or_create_volume(&key).unwrap();
        assert!(store.set_volume_available(vol, true, 1).is_some());

        let make_rec =
            |frn: u64, name: &str, size: u64, alloc_known: bool, alloc: u64| EntryRecord {
                id: FileId::from_ntfs(frn),
                parent_id: FileId::from_ntfs(5),
                name: name.encode_utf16().collect(),
                size_bytes: size,
                allocated_size_bytes: alloc,
                allocated_size_known: alloc_known,
                creation_time: 100,
                last_modified_time: 200,
                last_access_time: 300,
                attributes: 0x20,
            };

        // 1. Initial insert + duplicate identical record in the SAME batch.
        let r1 = make_rec(10, "alpha.txt", 128, false, 0);
        let r2 = make_rec(11, "beta.txt", 256, true, 4096);
        let initial = vec![
            EntryChange::upsert(r1.clone()),
            EntryChange::upsert(r1.clone()), // exact duplicate in same batch
            EntryChange::upsert(r2.clone()),
        ];
        let s1 = store
            .apply_batch_detailed(vol, &initial)
            .expect("initial batch");
        assert_eq!(s1.inserted, 2);
        assert_eq!(s1.unchanged, 1);
        assert_eq!(s1.candidate_term_updates, 2);
        let seq_after_init = store.compact_mutation_seq();
        assert!(store.checkpoint_truncate());
        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let wal_before_repeat = std::fs::metadata(&wal_path).map_or(0, |m| m.len());

        // 2. Identical repeat batch: 0 effective changes, 0 term updates, 0 seq bump, 0 WAL growth!
        let repeat = vec![
            EntryChange::upsert(r1.clone()),
            EntryChange::upsert(r2.clone()),
        ];
        let s2 = store
            .apply_batch_detailed(vol, &repeat)
            .expect("repeat batch");
        assert_eq!(s2.effective_changes(), 0);
        assert_eq!(s2.unchanged, 2);
        assert_eq!(s2.candidate_term_updates, 0);
        assert_eq!(store.compact_mutation_seq(), seq_after_init);
        let wal_after_repeat = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert_eq!(wal_after_repeat, wal_before_repeat);

        // 3. Masked update changing ONLY allocation from unknown (NULL) to known zero (0), plus
        //    a Unicode rename on record 2 in the SAME batch!
        let mut r1_alloc_zero = make_rec(10, "IGNORED_UNMASKED.txt", 999_999, true, 0);
        r1_alloc_zero.creation_time = 999_999;
        let r2_unicode = make_rec(11, "café_résumé.txt", 256, true, 4096);
        let masked_and_rename = vec![
            EntryChange::upsert_partial(r1_alloc_zero, EntryFieldMask::ALLOCATED_SIZE_BYTES),
            EntryChange::upsert(r2_unicode),
        ];
        let s3 = store
            .apply_batch_detailed(vol, &masked_and_rename)
            .expect("masked + rename");
        assert_eq!(s3.metadata_changed, 1);
        assert_eq!(s3.renamed, 1);
        assert_eq!(s3.candidate_term_updates, 1); // ONLY renamed record updated FTS5!

        // Verify untouched fields on r1 survived and allocation became known zero.
        let stored_r1 = store.find_entry(vol, FileId::from_ntfs(10)).unwrap();
        assert_eq!(String::from_utf16_lossy(&stored_r1.name), "alpha.txt");
        assert_eq!(stored_r1.size_bytes, 128);
        assert_eq!(stored_r1.creation_time, 100);
        assert!(stored_r1.allocated_size_known);
        assert_eq!(stored_r1.allocated_size_bytes, 0);

        // Re-sending known-zero allocation is now unchanged (0 == 0).
        let s3_repeat = store
            .apply_batch_detailed(
                vol,
                &[EntryChange::upsert_partial(
                    make_rec(10, "", 0, true, 0),
                    EntryFieldMask::ALLOCATED_SIZE_BYTES,
                )],
            )
            .unwrap();
        assert_eq!(s3_repeat.effective_changes(), 0);
        assert_eq!(s3_repeat.unchanged, 1);

        // 4. Transaction rollback: inject candidate fault on 2nd entry so entire transaction rolls back.
        let seq_before_rb = store.compact_mutation_seq();
        set_testing_candidate_maintenance_fault(1, false);
        let rb_batch = vec![
            EntryChange::upsert(make_rec(12, "rollback_a.txt", 10, true, 4096)),
            EntryChange::upsert(make_rec(13, "rollback_b.txt", 20, true, 4096)),
        ];
        let rb_res = store.apply_batch_detailed(vol, &rb_batch);
        set_testing_candidate_maintenance_fault(-1, false);
        assert!(rb_res.is_none(), "injected candidate fault must roll back");
        assert!(store.find_entry(vol, FileId::from_ntfs(12)).is_none());
        assert!(store.find_entry(vol, FileId::from_ntfs(13)).is_none());
        assert_eq!(store.compact_mutation_seq(), seq_before_rb);

        // Replay after rollback converges cleanly.
        let replay = store.apply_batch_detailed(vol, &rb_batch).unwrap();
        assert_eq!(replay.inserted, 2);
        assert!(store.find_entry(vol, FileId::from_ntfs(12)).is_some());
        assert!(store.find_entry(vol, FileId::from_ntfs(13)).is_some());

        // 5. Explicit candidate repair works cleanly.
        assert!(store.repair_candidate_index());
        let mut session = store.open_read_session().unwrap();
        let mut hits = Vec::new();
        assert!(
            session.for_each_entry_with_ascii_name_until(vol, "rollback_a", |rec| {
                hits.push(rec.id);
                true
            })
        );
        assert_eq!(hits, vec![FileId::from_ntfs(12)]);
        session.close();
        store.close(true);
    }
}

#[cfg(test)]
mod freshness_evidence_tests {
    use super::*;

    #[test]
    fn unreadable_evidence_is_never_fresh() {
        for table in ["store_maintenance_meta", "entry_name_index_map", "volumes"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut store = Store::new();
            let opened = store.open(&dir.path().join("index.db").to_string_lossy());
            assert!(opened.opened);
            assert_ne!(store.compute_compact_freshness_digest(), 0);
            let conn = store.conn.as_ref().expect("connection");
            conn.execute_batch(&format!(
                "PRAGMA foreign_keys=OFF; ALTER TABLE {table} RENAME TO unreadable;"
            ))
            .expect("hide table");
            assert_eq!(store.compute_compact_freshness_digest(), 0, "{table}");
        }
    }
}
