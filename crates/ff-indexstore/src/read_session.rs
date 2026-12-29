//! Independent `READONLY` WAL read snapshot (`StoreReadSession`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::entry_record::{EntryRecord, FolderAggregateResult, FolderAggregateTraversalStats};
use crate::fold_classification::{current_windows_os_build, host_fold_signature};
use crate::identity::{FileId, VolumeRowId};
use crate::reconciliation_seen::file_id_to_sqlite_key;
use crate::store::{
    EntryUtf8View, candidate_fallback_cap, compute_compact_freshness_digest_and_counts_on_conn,
    exec_sql, fold_ascii_utf8, is_in_memory_database_path, query_folder_aggregate_until,
    query_sqlite_mmap_size, read_entry_record, stream_entries_utf8_on_conn,
    testing_global_admission, testing_staged_delivery,
};

const K_MMAP_SIZE_BYTES: i64 = 268_435_456;
const K_MAX_PATH_DEPTH: usize = 4096;
/// Default bounded batch size for resumable cold-search candidate evaluation (M1).
pub const K_COLD_SEARCH_BATCH_ROWS: usize = 512;

static READ_SESSION_REVISION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Snapshot-bound, resumable batch cursor over a single volume in [`StoreReadSession`].
///
/// Uses clustered SQLite primary-key keyset continuation (`(frn_low, frn_high)`) for
/// canonical scans and lightweight 16-byte `FileId` staging for atomic FTS5 candidate
/// admission so live `EntryRecord` memory stays strictly bounded per batch.
#[derive(Debug)]
pub struct StoreEntryBatchCursor {
    volume_row_id: VolumeRowId,
    read_revision: u64,
    mode: BatchCursorMode,
    done: bool,
}

#[derive(Debug)]
enum BatchCursorMode {
    FullScan {
        after: Option<FileId>,
    },
    AsciiLikeScan {
        pattern: String,
        after: Option<FileId>,
    },
    StagedKeys {
        keys: Vec<FileId>,
        offset: usize,
    },
}

impl StoreEntryBatchCursor {
    #[inline]
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }

    #[inline]
    #[must_use]
    pub fn read_revision(&self) -> u64 {
        self.read_revision
    }

    #[inline]
    #[must_use]
    pub fn staged_key_count(&self) -> usize {
        match &self.mode {
            BatchCursorMode::StagedKeys { keys, .. } => keys.len(),
            _ => 0,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ReadSessionFaultPoint {
    Open,
    BeginSnapshot,
    Busy,
    DatabaseClosed,
    Stream,
    FindEntry,
    Aggregate,
    CandidateStreamError,
}

pub type ReadSessionFaultInjector = Box<dyn Fn(ReadSessionFaultPoint) -> bool + Send + Sync>;
pub type CandidatePlannerProbe = Box<dyn Fn(bool, usize) + Send + Sync>;

#[derive(Default)]
pub struct StoreReadSessionOptions {
    pub fault_injector: Option<ReadSessionFaultInjector>,
    pub candidate_planner_probe: Option<CandidatePlannerProbe>,
    /// Disables 256 MiB mmap and caps SQLite page cache to 2 MiB for low-RSS cold compact builds.
    pub low_memory_mode: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReconstructPathResult {
    pub path: Vec<u16>,
    pub reached_root: bool,
}

/// Independent, query-only WAL read snapshot pinned via `BEGIN; SELECT id FROM volumes LIMIT 1;`.
pub struct StoreReadSession {
    conn: Option<Connection>,
    db_path_utf8: String,
    options: StoreReadSessionOptions,
    transaction_active: bool,
    failed: bool,
    read_revision: u64,
    find_entry_sql_probes: u64,
    batch_sql_queries: u64,
    candidate_readiness_checked: bool,
    candidate_index_usable: bool,
}

impl Drop for StoreReadSession {
    fn drop(&mut self) {
        self.close();
    }
}

impl StoreReadSession {
    pub(crate) fn open_internal(
        db_path_utf8: &str,
        options: StoreReadSessionOptions,
    ) -> Option<Self> {
        let mut session = Self {
            conn: None,
            db_path_utf8: db_path_utf8.to_owned(),
            options,
            transaction_active: false,
            failed: false,
            read_revision: 0,
            find_entry_sql_probes: 0,
            batch_sql_queries: 0,
            candidate_readiness_checked: false,
            candidate_index_usable: false,
        };
        if session.open() { Some(session) } else { None }
    }

    fn open(&mut self) -> bool {
        if self.should_fail(ReadSessionFaultPoint::Open) {
            return false;
        }
        let Ok(conn) =
            Connection::open_with_flags(&self.db_path_utf8, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            self.close();
            return false;
        };
        if conn.busy_timeout(Duration::from_millis(250)).is_err()
            || self.should_fail(ReadSessionFaultPoint::Busy)
            || !exec_sql(&conn, "PRAGMA query_only=ON;")
        {
            self.conn = Some(conn);
            self.failed = true;
            self.close();
            return false;
        }
        if !is_in_memory_database_path(&self.db_path_utf8) {
            if self.options.low_memory_mode {
                let _ = exec_sql(&conn, "PRAGMA mmap_size=0;");
                let _ = exec_sql(&conn, "PRAGMA cache_size=-2048;");
            } else {
                let _ = exec_sql(&conn, &format!("PRAGMA mmap_size={K_MMAP_SIZE_BYTES};"));
            }
        }
        if self.should_fail(ReadSessionFaultPoint::BeginSnapshot) || !exec_sql(&conn, "BEGIN;") {
            self.conn = Some(conn);
            self.failed = true;
            self.close();
            return false;
        }
        self.transaction_active = true;

        // Pin the WAL snapshot before the caller releases its pipeline mutex.
        let snapshot_ok = match conn.prepare("SELECT id FROM volumes LIMIT 1;") {
            Ok(mut stmt) => match stmt.query([]) {
                Ok(mut rows) => matches!(rows.next(), Ok(Some(_)) | Ok(None)),
                Err(_) => false,
            },
            Err(_) => false,
        };
        self.conn = Some(conn);
        if !snapshot_ok {
            self.failed = true;
            self.close();
            return false;
        }
        self.read_revision = READ_SESSION_REVISION_SEQ.fetch_add(1, Ordering::Relaxed);
        true
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.conn.is_some() && self.transaction_active
    }

    #[inline]
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Unique non-zero snapshot revision identity for this pinned read transaction.
    #[inline]
    #[must_use]
    pub fn read_revision(&self) -> u64 {
        self.read_revision
    }

    /// Number of SQL `find_entry` primary-key probes executed on this read session.
    #[inline]
    #[must_use]
    pub fn find_entry_sql_probes(&self) -> u64 {
        self.find_entry_sql_probes
    }

    /// Number of batched SQL cursor queries executed on this read session.
    #[inline]
    #[must_use]
    pub fn batch_sql_queries(&self) -> u64 {
        self.batch_sql_queries
    }

    pub fn query_mmap_size(&self) -> i64 {
        query_sqlite_mmap_size(self.conn.as_ref())
    }

    pub fn close(&mut self) {
        if let Some(conn) = self.conn.take() {
            if self.transaction_active {
                let _ = exec_sql(&conn, "ROLLBACK;");
            }
            drop(conn);
        }
        self.transaction_active = false;
        self.read_revision = 0;
        self.db_path_utf8.clear();
        self.candidate_readiness_checked = false;
        self.candidate_index_usable = false;
    }

    fn should_fail(&self, point: ReadSessionFaultPoint) -> bool {
        self.options
            .fault_injector
            .as_ref()
            .is_some_and(|f| f(point))
    }

    fn candidate_index_usable(&mut self) -> bool {
        if self.candidate_readiness_checked {
            return self.candidate_index_usable;
        }
        self.candidate_readiness_checked = true;
        self.candidate_index_usable = false;
        let Some(conn) = self.conn.as_ref() else {
            return false;
        };
        if !self.transaction_active {
            return false;
        }
        let meta: Option<(i32, i64, String)> = conn
            .query_row(
                "SELECT state, fold_signature, os_build FROM entry_name_index_meta WHERE volume_id=1;",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .unwrap_or(None);
        let Some((state, fold_sig, stored_os_build)) = meta else {
            return false;
        };
        if state != 1 || fold_sig == 0 {
            return false;
        }
        if !stored_os_build.is_empty() {
            let current_os_build = current_windows_os_build();
            if current_os_build.is_empty() || stored_os_build != current_os_build {
                return false;
            }
        }
        let host_sig = host_fold_signature() as i64;
        self.candidate_index_usable = fold_sig == host_sig;
        self.candidate_index_usable
    }

    /// Computes the deterministic freshness digest and exact per-volume entry counts on
    /// this pinned WAL read snapshot in a single `GROUP BY volume_id` pass.
    pub fn compute_compact_freshness_digest_and_counts(
        &mut self,
    ) -> Option<(u64, HashMap<VolumeRowId, u64>)> {
        if !self.is_open() {
            self.failed = true;
            return None;
        }
        if self.should_fail(ReadSessionFaultPoint::DatabaseClosed) {
            self.failed = true;
            self.close();
            return None;
        }
        let conn = self.conn.as_ref()?;
        let evidence = compute_compact_freshness_digest_and_counts_on_conn(conn);
        if evidence.0 == 0 {
            self.failed = true;
            return None;
        }
        Some(evidence)
    }

    /// Streams entries on `volume_row_id` as zero-allocation UTF-8 views from this pinned
    /// WAL read snapshot until `visitor` returns `false`.
    pub fn for_each_entry_utf8_until_with_fault(
        &mut self,
        volume_row_id: VolumeRowId,
        fault: Option<&(dyn Fn(VolumeRowId, usize) -> bool + Send + Sync)>,
        visitor: impl FnMut(&EntryUtf8View<'_>) -> bool,
    ) -> bool {
        if !self.is_open() {
            self.failed = true;
            return false;
        }
        if self.should_fail(ReadSessionFaultPoint::DatabaseClosed) {
            self.failed = true;
            self.close();
            return false;
        }
        let Some(conn) = self.conn.as_ref() else {
            self.failed = true;
            return false;
        };
        let ok = stream_entries_utf8_on_conn(conn, volume_row_id, fault, visitor);
        if !ok {
            self.failed = true;
        }
        ok
    }

    pub fn for_each_entry_until(
        &mut self,
        volume_row_id: VolumeRowId,
        mut visitor: impl FnMut(&EntryRecord) -> bool,
    ) -> bool {
        if !self.is_open() {
            self.failed = true;
            return false;
        }
        if self.should_fail(ReadSessionFaultPoint::DatabaseClosed) {
            self.failed = true;
            self.close();
            return false;
        }
        let Some(conn) = self.conn.as_ref() else {
            self.failed = true;
            return false;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, \
             allocated_size_bytes, creation_time, last_modified_time, last_access_time, attributes \
             FROM entries WHERE volume_id=?1;",
        ) else {
            self.failed = true;
            return false;
        };
        let Ok(mut rows) = stmt.query(params![volume_row_id.0]) else {
            self.failed = true;
            return false;
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    if self.should_fail(ReadSessionFaultPoint::Stream) {
                        self.failed = true;
                        return false;
                    }
                    let Ok(record) = read_entry_record(row) else {
                        self.failed = true;
                        return false;
                    };
                    if !visitor(&record) {
                        return true;
                    }
                }
                Ok(None) => return true,
                Err(_) => {
                    self.failed = true;
                    return false;
                }
            }
        }
    }

    /// Opens a snapshot-bound, resumable batch cursor for `volume_row_id`.
    ///
    /// When `ascii_folded_needle` is `Some`, runs 2-stage FTS5 candidate admission and
    /// atomically stages only lightweight 16-byte `FileId` keys (`<= cap`) so any
    /// `CandidateStreamError` falls back cleanly to canonical keyset `LIKE/GLOB` with
    /// zero partial deliveries and zero duplicate rows.
    pub fn open_entry_batch_cursor(
        &mut self,
        volume_row_id: VolumeRowId,
        ascii_folded_needle: Option<&str>,
    ) -> Option<StoreEntryBatchCursor> {
        if !self.is_open() {
            self.failed = true;
            return None;
        }
        if self.should_fail(ReadSessionFaultPoint::DatabaseClosed) {
            self.failed = true;
            self.close();
            return None;
        }
        let rev = self.read_revision;
        let Some(needle) = ascii_folded_needle else {
            return Some(StoreEntryBatchCursor {
                volume_row_id,
                read_revision: rev,
                mode: BatchCursorMode::FullScan { after: None },
                done: false,
            });
        };

        let folded_needle = fold_ascii_utf8(needle);
        let needle_eligible = folded_needle.len() >= 3 && folded_needle.bytes().all(|b| b < 0x80);
        let candidate_route_available = needle_eligible && self.candidate_index_usable();

        if !candidate_route_available
            && let Some(probe) = self.options.candidate_planner_probe.as_ref()
        {
            probe(false, 0);
        }

        if candidate_route_available {
            let cap = candidate_fallback_cap();
            let mut match_expr = String::with_capacity(folded_needle.len() + 2);
            match_expr.push('"');
            for ch in folded_needle.chars() {
                if ch == '"' {
                    match_expr.push('"');
                }
                match_expr.push(ch);
            }
            match_expr.push('"');

            let mut candidate_hits = 0usize;
            let mut admission_known = false;
            let limit_param = (cap + 1) as i64;

            if let Some(conn) = self.conn.as_ref() {
                if testing_global_admission() {
                    if let Ok(cnt) = conn.query_row(
                        "SELECT COUNT(*) FROM (SELECT 1 FROM entry_name_terms WHERE entry_name_terms MATCH ?1 LIMIT ?2);",
                        params![&match_expr, limit_param],
                        |row| row.get::<_, i64>(0),
                    ) {
                        candidate_hits = cnt.max(0) as usize;
                        admission_known = true;
                    }
                } else {
                    // Stage 1: cheap global bound.
                    let g_terms = conn.query_row(
                        "SELECT COUNT(*) FROM (SELECT 1 FROM entry_name_terms WHERE entry_name_terms MATCH ?1 LIMIT ?2);",
                        params![&match_expr, limit_param],
                        |row| row.get::<_, i64>(0),
                    );
                    let g_exc = conn.query_row(
                        "SELECT COUNT(*) FROM (SELECT 1 FROM entry_name_exceptions LIMIT ?1);",
                        params![limit_param],
                        |row| row.get::<_, i64>(0),
                    );
                    if let (Ok(t), Ok(e)) = (g_terms, g_exc) {
                        candidate_hits = (t.max(0) as usize).saturating_add(e.max(0) as usize);
                        admission_known = true;
                    }

                    // Stage 2: volume-scoped `CROSS JOIN` plan pin (only for globally broad needles).
                    if !admission_known || candidate_hits > cap {
                        candidate_hits = 0;
                        admission_known = false;
                        let v_terms = conn.query_row(
                            "SELECT COUNT(*) FROM (\
                             SELECT 1 FROM (SELECT rowid AS rid FROM entry_name_terms \
                             WHERE entry_name_terms MATCH ?1) t \
                             CROSS JOIN entry_name_index_map m ON m.term_rowid = t.rid \
                             WHERE m.volume_id = ?2 LIMIT ?3);",
                            params![&match_expr, volume_row_id.0, limit_param],
                            |row| row.get::<_, i64>(0),
                        );
                        let v_exc = conn.query_row(
                            "SELECT COUNT(*) FROM (\
                             SELECT 1 FROM entry_name_exceptions x \
                             CROSS JOIN entry_name_index_map m ON m.term_rowid = x.term_rowid \
                             WHERE m.volume_id = ?1 LIMIT ?2);",
                            params![volume_row_id.0, limit_param],
                            |row| row.get::<_, i64>(0),
                        );
                        if let (Ok(t), Ok(e)) = (v_terms, v_exc) {
                            candidate_hits = (t.max(0) as usize).saturating_add(e.max(0) as usize);
                            admission_known = true;
                        }
                    }
                }
            }

            let use_candidate_route = admission_known && candidate_hits <= cap;
            if let Some(probe) = self.options.candidate_planner_probe.as_ref() {
                probe(use_candidate_route, candidate_hits);
            }

            if use_candidate_route {
                let mut keys: Vec<FileId> = Vec::with_capacity(candidate_hits.min(cap));
                let mut candidate_run_ok = true;
                let mut fatal_stream_err = false;

                if let Some(conn) = self.conn.as_ref() {
                    let sql = "SELECT m.frn_low, m.frn_high \
                        FROM (SELECT rowid AS rid FROM entry_name_terms WHERE entry_name_terms MATCH ?2 \
                              UNION SELECT term_rowid FROM entry_name_exceptions) t \
                        CROSS JOIN entry_name_index_map m ON m.term_rowid = t.rid \
                        WHERE m.volume_id=?1;";
                    match conn.prepare(sql) {
                        Err(_) => candidate_run_ok = false,
                        Ok(mut stmt) => match stmt.query(params![volume_row_id.0, &match_expr]) {
                            Err(_) => candidate_run_ok = false,
                            Ok(mut rows) => loop {
                                match rows.next() {
                                    Ok(Some(row)) => {
                                        if self.should_fail(ReadSessionFaultPoint::Stream) {
                                            fatal_stream_err = true;
                                            break;
                                        }
                                        if self.should_fail(
                                            ReadSessionFaultPoint::CandidateStreamError,
                                        ) {
                                            candidate_run_ok = false;
                                            break;
                                        }
                                        let (Ok(low), Ok(high)) =
                                            (row.get::<_, i64>(0), row.get::<_, i64>(1))
                                        else {
                                            candidate_run_ok = false;
                                            break;
                                        };
                                        if keys.len() >= cap {
                                            candidate_run_ok = false;
                                            break;
                                        }
                                        keys.push(FileId::new(low as u64, high as u64));
                                    }
                                    Ok(None) => break,
                                    Err(_) => {
                                        candidate_run_ok = false;
                                        break;
                                    }
                                }
                            },
                        },
                    }
                } else {
                    candidate_run_ok = false;
                }

                if fatal_stream_err {
                    self.failed = true;
                    return None;
                }
                if candidate_run_ok {
                    keys.sort_unstable_by_key(|&id| file_id_to_sqlite_key(id));
                    keys.dedup();
                    let done = keys.is_empty();
                    return Some(StoreEntryBatchCursor {
                        volume_row_id,
                        read_revision: rev,
                        mode: BatchCursorMode::StagedKeys { keys, offset: 0 },
                        done,
                    });
                }
            }
        }

        Some(StoreEntryBatchCursor {
            volume_row_id,
            read_revision: rev,
            mode: BatchCursorMode::AsciiLikeScan {
                pattern: like_pattern_for_literal_needle(needle),
                after: None,
            },
            done: false,
        })
    }

    /// Reads the next bounded batch (at most `max_rows`) into `out` from `cursor` on this
    /// pinned snapshot. Returns `false` on fatal read/snapshot error (clearing `out` and
    /// setting `self.failed()`), or `true` on success (with `out.is_empty()` when exhausted).
    pub fn next_entry_batch_into(
        &mut self,
        cursor: &mut StoreEntryBatchCursor,
        max_rows: usize,
        out: &mut Vec<EntryRecord>,
    ) -> bool {
        out.clear();
        if !self.is_open() || self.read_revision != cursor.read_revision {
            self.failed = true;
            return false;
        }
        if self.should_fail(ReadSessionFaultPoint::DatabaseClosed) {
            self.failed = true;
            self.close();
            return false;
        }
        if cursor.done || max_rows == 0 {
            return true;
        }
        let Some(conn) = self.conn.as_ref() else {
            self.failed = true;
            return false;
        };

        let limit = max_rows.min(i64::MAX as usize - 1);
        let fetch_limit = (limit + 1) as i64;
        let vol_id = cursor.volume_row_id;

        match &mut cursor.mode {
            BatchCursorMode::FullScan { after } => {
                self.batch_sql_queries = self.batch_sql_queries.saturating_add(1);
                let mut stmt = match after {
                    None => match conn.prepare(
                        "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, \
                         size_bytes, allocated_size_bytes, creation_time, last_modified_time, \
                         last_access_time, attributes \
                         FROM entries WHERE volume_id=?1 \
                         ORDER BY frn_low ASC, frn_high ASC LIMIT ?2;",
                    ) {
                        Ok(s) => s,
                        Err(_) => {
                            self.failed = true;
                            return false;
                        }
                    },
                    Some(_) => match conn.prepare(
                        "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, \
                         size_bytes, allocated_size_bytes, creation_time, last_modified_time, \
                         last_access_time, attributes \
                         FROM entries WHERE volume_id=?1 AND (frn_low, frn_high) > (?2, ?3) \
                         ORDER BY frn_low ASC, frn_high ASC LIMIT ?4;",
                    ) {
                        Ok(s) => s,
                        Err(_) => {
                            self.failed = true;
                            return false;
                        }
                    },
                };
                let mut rows = match after {
                    None => match stmt.query(params![vol_id.0, fetch_limit]) {
                        Ok(r) => r,
                        Err(_) => {
                            self.failed = true;
                            return false;
                        }
                    },
                    Some(last) => match stmt.query(params![
                        vol_id.0,
                        last.low as i64,
                        last.high as i64,
                        fetch_limit
                    ]) {
                        Ok(r) => r,
                        Err(_) => {
                            self.failed = true;
                            return false;
                        }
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
                            if self.should_fail(ReadSessionFaultPoint::Stream) {
                                out.clear();
                                self.failed = true;
                                return false;
                            }
                            let Ok(record) = read_entry_record(row) else {
                                out.clear();
                                self.failed = true;
                                return false;
                            };
                            out.push(record);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            out.clear();
                            self.failed = true;
                            return false;
                        }
                    }
                }
                *after = out.last().map(|r| r.id);
                cursor.done = !has_more || out.is_empty();
                true
            }
            BatchCursorMode::AsciiLikeScan { pattern, after } => {
                self.batch_sql_queries = self.batch_sql_queries.saturating_add(1);
                let mut stmt = match after {
                    None => match conn.prepare(
                        "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, \
                         size_bytes, allocated_size_bytes, creation_time, last_modified_time, \
                         last_access_time, attributes \
                         FROM entries WHERE volume_id=?1 \
                         AND (name LIKE ?2 ESCAPE '\\' OR name GLOB '*[^ -~]*') \
                         ORDER BY frn_low ASC, frn_high ASC LIMIT ?3;",
                    ) {
                        Ok(s) => s,
                        Err(_) => {
                            self.failed = true;
                            return false;
                        }
                    },
                    Some(_) => match conn.prepare(
                        "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, \
                         size_bytes, allocated_size_bytes, creation_time, last_modified_time, \
                         last_access_time, attributes \
                         FROM entries WHERE volume_id=?1 AND (frn_low, frn_high) > (?2, ?3) \
                         AND (name LIKE ?4 ESCAPE '\\' OR name GLOB '*[^ -~]*') \
                         ORDER BY frn_low ASC, frn_high ASC LIMIT ?5;",
                    ) {
                        Ok(s) => s,
                        Err(_) => {
                            self.failed = true;
                            return false;
                        }
                    },
                };
                let mut rows = match after {
                    None => match stmt.query(params![vol_id.0, pattern.as_str(), fetch_limit]) {
                        Ok(r) => r,
                        Err(_) => {
                            self.failed = true;
                            return false;
                        }
                    },
                    Some(last) => match stmt.query(params![
                        vol_id.0,
                        last.low as i64,
                        last.high as i64,
                        pattern.as_str(),
                        fetch_limit
                    ]) {
                        Ok(r) => r,
                        Err(_) => {
                            self.failed = true;
                            return false;
                        }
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
                            if self.should_fail(ReadSessionFaultPoint::Stream) {
                                out.clear();
                                self.failed = true;
                                return false;
                            }
                            let Ok(record) = read_entry_record(row) else {
                                out.clear();
                                self.failed = true;
                                return false;
                            };
                            out.push(record);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            out.clear();
                            self.failed = true;
                            return false;
                        }
                    }
                }
                *after = out.last().map(|r| r.id);
                cursor.done = !has_more || out.is_empty();
                true
            }
            BatchCursorMode::StagedKeys { keys, offset } => {
                self.batch_sql_queries = self.batch_sql_queries.saturating_add(1);
                let Ok(mut stmt) = conn.prepare(
                    "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, \
                     size_bytes, allocated_size_bytes, creation_time, last_modified_time, \
                     last_access_time, attributes \
                     FROM entries WHERE volume_id=?1 AND frn_low=?2 AND frn_high=?3;",
                ) else {
                    self.failed = true;
                    return false;
                };
                while *offset < keys.len() && out.len() < limit {
                    let key = keys[*offset];
                    *offset += 1;
                    if self.should_fail(ReadSessionFaultPoint::Stream) {
                        out.clear();
                        self.failed = true;
                        return false;
                    }
                    match stmt
                        .query_row(
                            params![vol_id.0, key.low as i64, key.high as i64],
                            read_entry_record,
                        )
                        .optional()
                    {
                        Ok(Some(record)) => out.push(record),
                        Ok(None) => {}
                        Err(_) => {
                            out.clear();
                            self.failed = true;
                            return false;
                        }
                    }
                }
                if *offset >= keys.len() {
                    cursor.done = true;
                }
                true
            }
        }
    }

    /// Conservative-superset prefilter for a pure-ASCII literal needle (`len >= 3`).
    /// Uses 2-stage FTS5 trigram candidate admission (`cap = 16384`) with a
    /// `CROSS JOIN` plan pin and atomic key-staged batched delivery before falling back to
    /// canonical `LIKE ... ESCAPE '\' OR name GLOB '*[^ -~]*'`.
    pub fn for_each_entry_with_ascii_name_until(
        &mut self,
        volume_row_id: VolumeRowId,
        ascii_folded_needle: &str,
        mut visitor: impl FnMut(&EntryRecord) -> bool,
    ) -> bool {
        if testing_staged_delivery() {
            let Some(mut cursor) =
                self.open_entry_batch_cursor(volume_row_id, Some(ascii_folded_needle))
            else {
                return false;
            };
            let mut batch = Vec::with_capacity(K_COLD_SEARCH_BATCH_ROWS);
            while !cursor.is_done() {
                if !self.next_entry_batch_into(&mut cursor, K_COLD_SEARCH_BATCH_ROWS, &mut batch) {
                    return false;
                }
                if batch.is_empty() {
                    break;
                }
                for rec in &batch {
                    if !visitor(rec) {
                        return true;
                    }
                }
            }
            return true;
        }

        // Legacy non-staged testing mode (only when `set_testing_candidate_staged_delivery(false)`).
        if !self.is_open() {
            self.failed = true;
            return false;
        }
        if self.should_fail(ReadSessionFaultPoint::DatabaseClosed) {
            self.failed = true;
            self.close();
            return false;
        }

        let folded_needle = fold_ascii_utf8(ascii_folded_needle);
        let needle_eligible = folded_needle.len() >= 3 && folded_needle.bytes().all(|b| b < 0x80);
        let candidate_route_available = needle_eligible && self.candidate_index_usable();

        if !candidate_route_available
            && let Some(probe) = self.options.candidate_planner_probe.as_ref()
        {
            probe(false, 0);
        }

        if candidate_route_available {
            let cap = candidate_fallback_cap();
            let mut match_expr = String::with_capacity(folded_needle.len() + 2);
            match_expr.push('"');
            for ch in folded_needle.chars() {
                if ch == '"' {
                    match_expr.push('"');
                }
                match_expr.push(ch);
            }
            match_expr.push('"');

            let mut candidate_hits = 0usize;
            let mut admission_known = false;
            let limit_param = (cap + 1) as i64;

            if let Some(conn) = self.conn.as_ref() {
                let g_terms = conn.query_row(
                    "SELECT COUNT(*) FROM (SELECT 1 FROM entry_name_terms WHERE entry_name_terms MATCH ?1 LIMIT ?2);",
                    params![&match_expr, limit_param],
                    |row| row.get::<_, i64>(0),
                );
                let g_exc = conn.query_row(
                    "SELECT COUNT(*) FROM (SELECT 1 FROM entry_name_exceptions LIMIT ?1);",
                    params![limit_param],
                    |row| row.get::<_, i64>(0),
                );
                if let (Ok(t), Ok(e)) = (g_terms, g_exc) {
                    candidate_hits = (t.max(0) as usize).saturating_add(e.max(0) as usize);
                    admission_known = true;
                }
            }

            let use_candidate_route = admission_known && candidate_hits <= cap;
            if let Some(probe) = self.options.candidate_planner_probe.as_ref() {
                probe(use_candidate_route, candidate_hits);
            }

            if use_candidate_route {
                let mut legacy_completed = false;
                if let Some(conn) = self.conn.as_ref() {
                    let sql = "SELECT e.frn_low, e.frn_high, e.parent_frn_low, e.parent_frn_high, \
                        e.name, e.size_bytes, e.allocated_size_bytes, e.creation_time, \
                        e.last_modified_time, e.last_access_time, e.attributes \
                        FROM (SELECT rowid AS rid FROM entry_name_terms WHERE entry_name_terms MATCH ?2 \
                              UNION SELECT term_rowid FROM entry_name_exceptions) t \
                        CROSS JOIN entry_name_index_map m ON m.term_rowid = t.rid \
                        CROSS JOIN entries e ON e.volume_id=m.volume_id AND e.frn_low=m.frn_low AND e.frn_high=m.frn_high \
                        WHERE e.volume_id=?1;";
                    if let Ok(mut stmt) = conn.prepare(sql)
                        && let Ok(mut rows) = stmt.query(params![volume_row_id.0, &match_expr])
                    {
                        loop {
                            match rows.next() {
                                Ok(Some(row)) => {
                                    if self.should_fail(ReadSessionFaultPoint::Stream) {
                                        self.failed = true;
                                        return false;
                                    }
                                    if self.should_fail(ReadSessionFaultPoint::CandidateStreamError)
                                    {
                                        break;
                                    }
                                    let Ok(rec) = read_entry_record(row) else {
                                        break;
                                    };
                                    if !visitor(&rec) {
                                        return true;
                                    }
                                }
                                Ok(None) => {
                                    legacy_completed = true;
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                    }
                }
                if legacy_completed {
                    return true;
                }
            }
        }

        // Canonical SQL fallback.
        let Some(conn) = self.conn.as_ref() else {
            self.failed = true;
            return false;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, \
             allocated_size_bytes, creation_time, last_modified_time, last_access_time, attributes \
             FROM entries WHERE volume_id=?1 AND (name LIKE ?2 ESCAPE '\\' OR name GLOB '*[^ -~]*');",
        ) else {
            self.failed = true;
            return false;
        };
        let pattern = like_pattern_for_literal_needle(ascii_folded_needle);
        let Ok(mut rows) = stmt.query(params![volume_row_id.0, &pattern]) else {
            self.failed = true;
            return false;
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    if self.should_fail(ReadSessionFaultPoint::Stream) {
                        self.failed = true;
                        return false;
                    }
                    let Ok(record) = read_entry_record(row) else {
                        self.failed = true;
                        return false;
                    };
                    if !visitor(&record) {
                        return true;
                    }
                }
                Ok(None) => return true,
                Err(_) => {
                    self.failed = true;
                    return false;
                }
            }
        }
    }

    pub fn find_entry(&mut self, volume_row_id: VolumeRowId, frn: FileId) -> Option<EntryRecord> {
        if !self.is_open() {
            self.failed = true;
            return None;
        }
        if self.should_fail(ReadSessionFaultPoint::FindEntry) {
            self.failed = true;
            return None;
        }
        self.find_entry_sql_probes = self.find_entry_sql_probes.saturating_add(1);
        let conn = self.conn.as_ref()?;
        match conn
            .query_row(
                "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, \
                 allocated_size_bytes, creation_time, last_modified_time, last_access_time, attributes \
                 FROM entries WHERE volume_id=?1 AND frn_low=?2 AND frn_high=?3;",
                params![volume_row_id.0, frn.low as i64, frn.high as i64],
                read_entry_record,
            )
            .optional()
        {
            Ok(opt) => opt,
            Err(_) => {
                self.failed = true;
                None
            }
        }
    }

    pub fn for_each_root_directory(
        &mut self,
        volume_row_id: VolumeRowId,
        mut visitor: impl FnMut(&EntryRecord) -> bool,
    ) -> bool {
        if !self.is_open() {
            self.failed = true;
            return false;
        }
        let Some(conn) = self.conn.as_ref() else {
            self.failed = true;
            return false;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, \
             allocated_size_bytes, creation_time, last_modified_time, last_access_time, attributes \
             FROM entries WHERE volume_id=?1 AND parent_frn_low=frn_low AND parent_frn_high=frn_high \
             AND (attributes & 16) != 0;",
        ) else {
            self.failed = true;
            return false;
        };
        let Ok(mut rows) = stmt.query(params![volume_row_id.0]) else {
            self.failed = true;
            return false;
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    let Ok(record) = read_entry_record(row) else {
                        self.failed = true;
                        return false;
                    };
                    if !visitor(&record) {
                        return true;
                    }
                }
                Ok(None) => return true,
                Err(_) => {
                    self.failed = true;
                    return false;
                }
            }
        }
    }

    pub fn for_each_direct_child_until(
        &mut self,
        volume_row_id: VolumeRowId,
        parent_frn: FileId,
        mut visitor: impl FnMut(&EntryRecord) -> bool,
    ) -> bool {
        if !self.is_open() {
            self.failed = true;
            return false;
        }
        let Some(conn) = self.conn.as_ref() else {
            self.failed = true;
            return false;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT frn_low, frn_high, parent_frn_low, parent_frn_high, name, size_bytes, \
             allocated_size_bytes, creation_time, last_modified_time, last_access_time, attributes \
             FROM entries WHERE volume_id=?1 AND parent_frn_low=?2 AND parent_frn_high=?3;",
        ) else {
            self.failed = true;
            return false;
        };
        let Ok(mut rows) = stmt.query(params![
            volume_row_id.0,
            parent_frn.low as i64,
            parent_frn.high as i64
        ]) else {
            self.failed = true;
            return false;
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    let Ok(record) = read_entry_record(row) else {
                        self.failed = true;
                        return false;
                    };
                    if !visitor(&record) {
                        return true;
                    }
                }
                Ok(None) => return true,
                Err(_) => {
                    self.failed = true;
                    return false;
                }
            }
        }
    }

    pub fn get_folder_aggregate(
        &mut self,
        volume_row_id: VolumeRowId,
        parent_frn: FileId,
    ) -> FolderAggregateResult {
        self.get_folder_aggregate_until(volume_row_id, parent_frn, &mut || false, None)
            .0
    }

    pub fn get_folder_aggregate_until(
        &mut self,
        volume_row_id: VolumeRowId,
        parent_frn: FileId,
        cancelled: &mut dyn FnMut() -> bool,
        on_batch: Option<&mut dyn FnMut(usize)>,
    ) -> (FolderAggregateResult, FolderAggregateTraversalStats) {
        if !self.is_open() {
            self.failed = true;
            return (
                FolderAggregateResult::default(),
                FolderAggregateTraversalStats::default(),
            );
        }
        if self.should_fail(ReadSessionFaultPoint::Aggregate) {
            self.failed = true;
            return (
                FolderAggregateResult::default(),
                FolderAggregateTraversalStats::default(),
            );
        }
        let Some(conn) = self.conn.as_ref() else {
            self.failed = true;
            return (
                FolderAggregateResult::default(),
                FolderAggregateTraversalStats::default(),
            );
        };
        let (res, ok, stats) =
            query_folder_aggregate_until(conn, volume_row_id, parent_frn, cancelled, on_batch);
        if !ok && !stats.cancelled {
            self.failed = true;
        }
        (res, stats)
    }

    pub fn reconstruct_path(
        &mut self,
        volume_row_id: VolumeRowId,
        frn: FileId,
    ) -> ReconstructPathResult {
        self.reconstruct_path_until(volume_row_id, frn, || false)
    }

    pub fn reconstruct_path_until(
        &mut self,
        volume_row_id: VolumeRowId,
        frn: FileId,
        mut cancelled: impl FnMut() -> bool,
    ) -> ReconstructPathResult {
        let mut result = ReconstructPathResult::default();
        let mut parts_reversed: Vec<Vec<u16>> = Vec::new();
        let mut visited: HashSet<FileId> = HashSet::new();

        let mut current = frn;
        for _depth in 0..K_MAX_PATH_DEPTH {
            if cancelled() {
                break;
            }
            if !visited.insert(current) {
                break;
            }
            let Some(entry) = self.find_entry(volume_row_id, current) else {
                break;
            };
            let is_root = entry.parent_id == current;
            let parent = entry.parent_id;
            parts_reversed.push(entry.name);
            if is_root {
                result.reached_root = true;
                break;
            }
            current = parent;
        }

        for part in parts_reversed.iter().rev() {
            if cancelled() {
                result.reached_root = false;
                break;
            }
            if !result.path.is_empty() {
                result.path.push(u16::from(b'\\'));
            }
            result.path.extend_from_slice(part);
        }
        result
    }
}

fn like_pattern_for_literal_needle(needle: &str) -> String {
    let mut pattern = String::with_capacity(needle.len() + 2 + needle.len() / 4);
    pattern.push('%');
    for ch in needle.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}
