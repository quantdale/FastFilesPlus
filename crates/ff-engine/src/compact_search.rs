//! Lock-free, multi-core UFFS-inspired search execution over [`CompactSearchIndex`].
//!
//! Executes filename, metadata (`size:`, `ondisk:`, `dm:`, `created:`, `is:`), extension
//! (`ext:`, `kind:`), glob, regex, and folder-scoped queries directly on `CompactRecord` and
//! UTF-8 byte arenas using a persistent worker pool, O(1) DFS `subtree_end` slicing,
//! SWAR substring scanning, and exact worker-local top-K cutoffs.

use std::collections::HashMap;
use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;

use ff_indexstore::compact_index::{
    CompactRecord, CompactSearchIndex, ExtLookupRef, TrigramLookupRef, compute_needle_char_mask,
    intersect_sorted_gallop,
};
use ff_protocol::ui_protocol::{
    IndexedSearchCandidate, IndexedSearchRequest, IndexedSearchResponse, IndexedSearchStatus,
    K_MAX_INDEXED_SEARCH_RESULT_COUNT,
};
use ff_search::query::{
    Candidate, CandidateView, CompiledRegexFilter, DateFilter, FilterRegistry, Query, SizeFilter,
    eval_date_filter, eval_size_filter, fuzzy_subsequence_score_bytes, kind_extensions_for,
    normalize_kind_name, parse_date_filter_value, parse_query, parse_size_filter_value,
    split_extensions,
};
use ff_search::search::{SearchScope, SortField};

const K_MAX_TRIGRAM_CANDIDATES: usize = 65_536;
const K_MAX_EXT_CANDIDATES: usize = 131_072;
const K_PARALLEL_THRESHOLD: usize = 8_192;

// --- Persistent lightweight worker pool (eliminates per-query OS thread spawn overhead) ---

const K_MAX_CONCURRENT_FALLBACK_SCOPES: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchExecutionError {
    WorkerPanicked,
}

#[derive(Clone, Copy)]
struct ScopedTaskPtr(*const (dyn Fn(usize) + Sync + 'static));

// SAFETY: `ScopedTaskPtr` references a `Sync` closure alive on the dispatcher's stack strictly
// while `DispatchGuard` is live; `DispatchGuard::drop` blocks until `active_readers == 0`
// before returning or unwinding.
unsafe impl Send for ScopedTaskPtr {}
// SAFETY: Underlying closure is `Sync` and only called while `DispatchGuard` pins its lifetime.
unsafe impl Sync for ScopedTaskPtr {}

impl ScopedTaskPtr {
    fn erase<'a>(f: &'a (dyn Fn(usize) + Sync + 'a)) -> Self {
        let raw: *const (dyn Fn(usize) + Sync + 'a) = f;
        // SAFETY: Lifetime erasure only; `DispatchGuard` enforces that no worker
        // dereferences this pointer after `'a` ends (including on caller or worker panic).
        let static_raw: *const (dyn Fn(usize) + Sync + 'static) =
            unsafe { std::mem::transmute(raw) };
        Self(static_raw)
    }

    /// # Safety
    /// Caller must be an admitted worker holding an increment of `PoolJob::active_readers`.
    unsafe fn call(self, task_idx: usize) {
        // SAFETY: Enforced by `DispatchGuard` blocking until `active_readers == 0`.
        unsafe { (&*self.0)(task_idx) }
    }
}

struct PoolJob {
    task: Option<ScopedTaskPtr>,
    next_task: usize,
    task_limit: usize,
    live_workers: usize,
    active_readers: usize,
    worker_panicked: bool,
    generation: u64,
    shutdown: bool,
}

struct PoolShared {
    job: Mutex<PoolJob>,
    work_cvar: Condvar,
    done_cvar: Condvar,
    /// Fast-path mirror of remaining background work (0 once all tasks completed or failed).
    pending_fast: AtomicUsize,
}

struct WorkerDeathGuard {
    shared: Arc<PoolShared>,
}

impl Drop for WorkerDeathGuard {
    fn drop(&mut self) {
        let mut guard = self
            .shared
            .job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.live_workers = guard.live_workers.saturating_sub(1);
        if guard.live_workers == 0 {
            self.shared.pending_fast.store(0, Ordering::Release);
            self.shared.done_cvar.notify_all();
        }
    }
}

struct DispatchGuard<'a> {
    shared: &'a PoolShared,
    _lock: parking_lot::MutexGuard<'a, ()>,
    finished: bool,
}

impl<'a> DispatchGuard<'a> {
    fn wait_and_finish(
        mut self,
        bg_fn: &(dyn Fn(usize) + Sync),
    ) -> Result<(), SearchExecutionError> {
        // Brief spin avoids kernel sleep overhead on fast 0.2–2 ms queries.
        for _ in 0..256 {
            if self.shared.pending_fast.load(Ordering::Acquire) == 0 {
                break;
            }
            std::hint::spin_loop();
        }

        let panicked = {
            let mut guard = self
                .shared
                .job
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if guard.active_readers == 0
                    && (guard.next_task >= guard.task_limit || guard.worker_panicked)
                {
                    break;
                }
                if guard.live_workers == 0
                    && guard.next_task < guard.task_limit
                    && !guard.worker_panicked
                {
                    // All background workers exited; drain remaining tasks serially on caller.
                    let task_idx = guard.next_task;
                    guard.next_task += 1;
                    drop(guard);
                    bg_fn(task_idx);
                    guard = self
                        .shared
                        .job
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    continue;
                }
                guard = self
                    .shared
                    .done_cvar
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            let panicked = guard.worker_panicked;
            guard.task = None;
            guard.next_task = 0;
            guard.task_limit = 0;
            self.shared.pending_fast.store(0, Ordering::Release);
            panicked
        };
        self.finished = true;
        if panicked {
            Err(SearchExecutionError::WorkerPanicked)
        } else {
            Ok(())
        }
    }
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // Unwind path (e.g., `caller_fn` panicked): stop admitting new tasks and wait
        // unconditionally until every admitted reader has completely left `task.call`.
        let mut guard = self
            .shared
            .job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.next_task = guard.task_limit;
        while guard.active_readers > 0 {
            guard = self
                .shared
                .done_cvar
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        guard.task = None;
        guard.next_task = 0;
        guard.task_limit = 0;
        self.shared.pending_fast.store(0, Ordering::Release);
    }
}

struct FallbackScopeTicket<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for FallbackScopeTicket<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SearchWorkerPool {
    dispatch_lock: parking_lot::Mutex<()>,
    active_fallback_scopes: AtomicUsize,
    shared: Arc<PoolShared>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl SearchWorkerPool {
    fn global() -> &'static Self {
        static POOL: OnceLock<SearchWorkerPool> = OnceLock::new();
        POOL.get_or_init(Self::new)
    }

    fn new() -> Self {
        let requested_workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(4)
            .clamp(1, 8);
        Self::with_spawner(requested_workers, |worker_id, body| {
            std::thread::Builder::new()
                .name(format!("ff-search-w{worker_id}"))
                .spawn(body)
        })
    }

    fn with_spawner<F>(requested_workers: usize, mut spawner: F) -> Self
    where
        F: FnMut(usize, Box<dyn FnOnce() + Send + 'static>) -> io::Result<JoinHandle<()>>,
    {
        let requested_bg = requested_workers.saturating_sub(1);
        let shared = Arc::new(PoolShared {
            job: Mutex::new(PoolJob {
                task: None,
                next_task: 0,
                task_limit: 0,
                live_workers: 0,
                active_readers: 0,
                worker_panicked: false,
                generation: 0,
                shutdown: false,
            }),
            work_cvar: Condvar::new(),
            done_cvar: Condvar::new(),
            pending_fast: AtomicUsize::new(0),
        });

        let mut handles = Vec::with_capacity(requested_bg);
        for worker_id in 1..=requested_bg {
            let shared_ref = Arc::clone(&shared);
            let body: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
                let _death_guard = WorkerDeathGuard {
                    shared: Arc::clone(&shared_ref),
                };
                let mut guard = shared_ref
                    .job
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                loop {
                    while !guard.shutdown
                        && (guard.task.is_none() || guard.next_task >= guard.task_limit)
                    {
                        guard = shared_ref
                            .work_cvar
                            .wait(guard)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    if guard.shutdown {
                        break;
                    }
                    let task_idx = guard.next_task;
                    guard.next_task += 1;
                    let task = guard.task.expect("task checked Some");
                    guard.active_readers += 1;
                    drop(guard);

                    let panicked = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        // SAFETY: `DispatchGuard` on the dispatcher's stack holds `task`
                        // alive until `active_readers == 0`.
                        unsafe { task.call(task_idx) };
                    }))
                    .is_err();

                    guard = shared_ref
                        .job
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.active_readers = guard.active_readers.saturating_sub(1);
                    if panicked {
                        guard.worker_panicked = true;
                        guard.next_task = guard.task_limit;
                        shared_ref.pending_fast.store(0, Ordering::Release);
                    } else {
                        shared_ref.pending_fast.fetch_sub(1, Ordering::AcqRel);
                    }
                    if guard.active_readers == 0
                        && (guard.next_task >= guard.task_limit || guard.worker_panicked)
                    {
                        shared_ref.pending_fast.store(0, Ordering::Release);
                        shared_ref.done_cvar.notify_all();
                    }
                }
            });
            if let Ok(handle) = spawner(worker_id, body) {
                let mut guard = shared
                    .job
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.live_workers += 1;
                handles.push(handle);
            }
        }

        Self {
            dispatch_lock: parking_lot::Mutex::new(()),
            active_fallback_scopes: AtomicUsize::new(0),
            shared,
            handles: Mutex::new(handles),
        }
    }

    #[inline]
    fn worker_count(&self) -> usize {
        let live_bg = self
            .shared
            .job
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_workers;
        1 + live_bg
    }

    fn try_acquire_fallback_ticket(&self) -> Option<FallbackScopeTicket<'_>> {
        let mut cur = self.active_fallback_scopes.load(Ordering::Acquire);
        loop {
            if cur >= K_MAX_CONCURRENT_FALLBACK_SCOPES {
                return None;
            }
            match self.active_fallback_scopes.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(FallbackScopeTicket {
                        counter: &self.active_fallback_scopes,
                    });
                }
                Err(next) => cur = next,
            }
        }
    }

    /// Runs `caller_fn` on the calling thread (chunk 0) concurrently with `bg_fn(1..num_tasks)`
    /// across live persistent background workers. Falls back to a bounded `std::thread::scope`
    /// if another concurrent search holds the pool lock, or serially if capacity is unavailable.
    ///
    /// Guarantees all admitted readers finish before returning (even if `caller_fn` or a worker
    /// panics) and returns `Err(SearchExecutionError::WorkerPanicked)` if any background worker
    /// fails.
    fn execute(
        &self,
        num_tasks: usize,
        caller_fn: impl FnOnce(),
        bg_fn: &(dyn Fn(usize) + Sync),
    ) -> Result<(), SearchExecutionError> {
        self.execute_with_fallback_spawner(num_tasks, caller_fn, bg_fn, |scope, w, bg| {
            std::thread::Builder::new()
                .name(format!("ff-search-fb{w}"))
                .spawn_scoped(scope, move || bg(w))
        })
    }

    fn execute_with_fallback_spawner<S>(
        &self,
        num_tasks: usize,
        caller_fn: impl FnOnce(),
        bg_fn: &(dyn Fn(usize) + Sync),
        mut fallback_spawner: S,
    ) -> Result<(), SearchExecutionError>
    where
        S: for<'s, 'env> FnMut(
            &'s std::thread::Scope<'s, 'env>,
            usize,
            &'env (dyn Fn(usize) + Sync + 'env),
        ) -> io::Result<std::thread::ScopedJoinHandle<'s, ()>>,
    {
        if num_tasks <= 1 {
            caller_fn();
            return Ok(());
        }

        if let Some(dispatch_guard) = self.dispatch_lock.try_lock() {
            let live_bg = {
                let mut guard = self
                    .shared
                    .job
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.live_workers == 0 || guard.shutdown {
                    0
                } else {
                    let bg_tasks = num_tasks - 1;
                    self.shared.pending_fast.store(bg_tasks, Ordering::Release);
                    guard.task = Some(ScopedTaskPtr::erase(bg_fn));
                    guard.next_task = 1;
                    guard.task_limit = num_tasks;
                    guard.active_readers = 0;
                    guard.worker_panicked = false;
                    guard.generation = guard.generation.wrapping_add(1);
                    guard.live_workers
                }
            };

            if live_bg == 0 {
                drop(dispatch_guard);
                caller_fn();
                for t in 1..num_tasks {
                    bg_fn(t);
                }
                return Ok(());
            }

            let scope_guard = DispatchGuard {
                shared: &self.shared,
                _lock: dispatch_guard,
                finished: false,
            };
            self.shared.work_cvar.notify_all();

            // Calling thread executes chunk 0. If `caller_fn` panics, `scope_guard`'s `Drop`
            // blocks until all admitted workers exit before stack inputs unwind.
            caller_fn();

            return scope_guard.wait_and_finish(bg_fn);
        }

        // Concurrent caller fallback: bounded `std::thread::scope` with serial fallback on
        // oversubscription or individual spawn failure, and strict join error propagation.
        let live_cap = self.worker_count();
        let Some(_ticket) = self.try_acquire_fallback_ticket() else {
            caller_fn();
            for t in 1..num_tasks {
                bg_fn(t);
            }
            return Ok(());
        };
        if live_cap <= 1 {
            caller_fn();
            for t in 1..num_tasks {
                bg_fn(t);
            }
            return Ok(());
        }

        let active_tasks = num_tasks.min(live_cap);
        let mut any_panicked = false;
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(active_tasks - 1);
            let mut serial_tasks = Vec::new();
            for w in 1..active_tasks {
                match fallback_spawner(scope, w, bg_fn) {
                    Ok(h) => handles.push(h),
                    Err(_) => serial_tasks.push(w),
                }
            }
            for w in active_tasks..num_tasks {
                serial_tasks.push(w);
            }
            caller_fn();
            for w in serial_tasks {
                bg_fn(w);
            }
            for h in handles {
                if h.join().is_err() {
                    any_panicked = true;
                }
            }
        });
        if any_panicked {
            Err(SearchExecutionError::WorkerPanicked)
        } else {
            Ok(())
        }
    }
}

impl Drop for SearchWorkerPool {
    fn drop(&mut self) {
        {
            let mut guard = self
                .shared
                .job
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.shutdown = true;
        }
        self.shared.work_cvar.notify_all();
        let handles: Vec<JoinHandle<()>> = {
            let mut h = self
                .handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *h)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

// --- Byte-native CompactQueryPlan ---

struct ExtClause {
    allowed_ids: Vec<bool>,
    exts_lower: Vec<Vec<u8>>,
    files_only: bool,
    negated: bool,
}

struct CompactQueryPlan {
    impossible: bool,
    require_dir: Option<bool>,
    size_filters: Vec<(SizeFilter, bool)>,
    alloc_filters: Vec<(SizeFilter, bool)>,
    mod_filters: Vec<(DateFilter, bool)>,
    cre_filters: Vec<(DateFilter, bool)>,
    empty_filters: Vec<bool>,
    ext_clauses: Vec<ExtClause>,
    literals: Vec<(Vec<u8>, bool)>,
    globs: Vec<(Vec<u8>, bool)>,
    regexes: Vec<(CompiledRegexFilter, bool)>,
    fuzzy_terms: Vec<(Vec<u8>, bool)>,
    /// Primary display/ranking term (lowercase ASCII bytes).
    primary_lower_bytes: Vec<u8>,
    /// Positive folded ASCII literal terms (as UTF-16 slices for `CsrTrigramIndex` + `char_mask`).
    folded_ascii_literal_terms: Vec<Vec<u16>>,
    /// Additional required 64-bit `char_mask` bits (from `fuzzy:` terms and short regex runs).
    extra_char_mask: u64,
    /// True when the plan has only metadata + extension checks (no name byte scan needed).
    metadata_only: bool,
    /// True when the single positive literal needle is the sole predicate (fastest path).
    single_ascii_literal: Option<Vec<u8>>,
}

struct RawToken {
    text: String,
    quoted: bool,
    starts_quoted: bool,
}

fn tokenize_query(text: &str) -> Vec<RawToken> {
    let mut tokens = Vec::with_capacity(8);
    let mut current = String::with_capacity(text.len());
    let mut quoted = false;
    let mut token_had_quotes = false;
    let mut token_starts_quoted = false;
    for ch in text.chars() {
        if ch == '"' {
            if !quoted && current.is_empty() && !token_had_quotes {
                token_starts_quoted = true;
            }
            quoted = !quoted;
            token_had_quotes = true;
            continue;
        }
        if !quoted && ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(RawToken {
                    text: std::mem::take(&mut current),
                    quoted: token_had_quotes,
                    starts_quoted: token_starts_quoted,
                });
                token_had_quotes = false;
                token_starts_quoted = false;
            }
            continue;
        }
        if !quoted && ch == '|' {
            if !current.is_empty() {
                tokens.push(RawToken {
                    text: std::mem::take(&mut current),
                    quoted: token_had_quotes,
                    starts_quoted: token_starts_quoted,
                });
                token_had_quotes = false;
                token_starts_quoted = false;
            }
            tokens.push(RawToken {
                text: "|".to_string(),
                quoted: false,
                starts_quoted: false,
            });
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(RawToken {
            text: current,
            quoted: token_had_quotes,
            starts_quoted: token_starts_quoted,
        });
    }
    tokens
}

fn is_drive_prefixed_token(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn is_bare_drive_token(token: &str) -> bool {
    let b = token.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn make_ext_clause(
    index: &CompactSearchIndex,
    exts: &[&str],
    files_only: bool,
    negated: bool,
) -> Option<ExtClause> {
    if !exts.iter().all(|e| e.is_ascii()) {
        return None;
    }
    let mut allowed_ids = vec![false; index.extensions.ext_names.len() + 1];
    let mut exts_lower = Vec::with_capacity(exts.len());
    for &ext in exts {
        let low = ext.to_ascii_lowercase();
        if let Some(id) = index.extensions.ext_id_of(&low) {
            allowed_ids[id as usize] = true;
        }
        exts_lower.push(low.into_bytes());
    }
    Some(ExtClause {
        allowed_ids,
        exts_lower,
        files_only,
        negated,
    })
}

impl CompactQueryPlan {
    fn set_require_dir(&mut self, want_dir: bool) {
        match self.require_dir {
            None => self.require_dir = Some(want_dir),
            Some(prev) if prev != want_dir => self.impossible = true,
            Some(_) => {}
        }
    }

    /// Compiles a byte-native plan directly from `query_str` without running `parse_query`
    /// (avoiding redundant regex compilation and `Arc<dyn Fn>` closure allocations on the fast path).
    /// Returns `None` for queries requiring folder resolution, OR branches, non-ASCII literals,
    /// or unrecognized/invalid filter edge cases (which safely fall back to `parse_query`).
    fn compile_direct(query_str: &str, index: &CompactSearchIndex) -> Option<Self> {
        let reg = FilterRegistry::with_defaults();
        let tokens = tokenize_query(query_str);
        let branch_len = tokens.len();

        let mut plan = Self {
            impossible: false,
            require_dir: None,
            size_filters: Vec::new(),
            alloc_filters: Vec::new(),
            mod_filters: Vec::new(),
            cre_filters: Vec::new(),
            empty_filters: Vec::new(),
            ext_clauses: Vec::new(),
            literals: Vec::new(),
            globs: Vec::new(),
            regexes: Vec::new(),
            fuzzy_terms: Vec::new(),
            primary_lower_bytes: Vec::new(),
            folded_ascii_literal_terms: Vec::new(),
            extra_char_mask: 0,
            metadata_only: false,
            single_ascii_literal: None,
        };

        for raw_tok in tokens {
            if !raw_tok.quoted && (raw_tok.text == "|" || raw_tok.text == "OR") {
                return None;
            }
            let mut token = raw_tok.text;
            let mut negated = false;
            if !raw_tok.starts_quoted
                && token.len() >= 2
                && (token.starts_with('!') || token.starts_with('-'))
            {
                let explicit_bang = token.starts_with('!');
                let rest = &token[1..];
                let is_negated_filter = rest.find(':').is_some_and(|idx| {
                    reg.find(&rest[..idx]).is_some()
                        || is_bare_drive_token(rest)
                        || is_drive_prefixed_token(rest)
                });
                if explicit_bang || branch_len > 1 || is_negated_filter {
                    negated = true;
                    token.remove(0);
                }
            }

            if (!raw_tok.quoted && is_bare_drive_token(&token)) || is_drive_prefixed_token(&token) {
                return None;
            }

            if let Some((key, value)) = token.split_once(':') {
                // Unrecognized key (e.g. `foo:bar`) -> fall back to canonical parser.
                reg.find(key)?;
                let norm_key = key.to_ascii_lowercase();
                match norm_key.as_str() {
                    "size" => {
                        let f = parse_size_filter_value(value)?;
                        plan.size_filters.push((f, negated));
                    }
                    "ondisk" | "allocated" => {
                        let f = parse_size_filter_value(value)?;
                        plan.alloc_filters.push((f, negated));
                    }
                    "modified" | "dm" | "date" => {
                        let f = parse_date_filter_value(value)?;
                        plan.mod_filters.push((f, negated));
                    }
                    "created" => {
                        let f = parse_date_filter_value(value)?;
                        plan.cre_filters.push((f, negated));
                    }
                    "is" => match value.to_ascii_lowercase().as_str() {
                        "folder" | "dir" => plan.set_require_dir(!negated),
                        "file" => plan.set_require_dir(negated),
                        "empty" => {
                            if !negated {
                                plan.set_require_dir(false);
                            }
                            plan.empty_filters.push(negated);
                        }
                        _ => return None,
                    },
                    "ext" => {
                        let exts = split_extensions(value);
                        if exts.is_empty() {
                            return None;
                        }
                        if !negated && exts.len() == 1 && exts[0].is_ascii() {
                            let dot_ext = format!(".{}", exts[0].to_ascii_lowercase());
                            if dot_ext.len() >= 3 {
                                plan.folded_ascii_literal_terms
                                    .push(dot_ext.bytes().map(u16::from).collect());
                            }
                        }
                        let refs: Vec<&str> = exts.iter().map(String::as_str).collect();
                        plan.ext_clauses
                            .push(make_ext_clause(index, &refs, false, negated)?);
                    }
                    "kind" => {
                        let canonical = normalize_kind_name(value)?;
                        match canonical {
                            "folder" => plan.set_require_dir(!negated),
                            "file" => plan.set_require_dir(negated),
                            other => {
                                let exts = kind_extensions_for(other)?;
                                if !negated {
                                    plan.set_require_dir(false);
                                }
                                plan.ext_clauses
                                    .push(make_ext_clause(index, exts, true, negated)?);
                            }
                        }
                    }
                    "folder" => {
                        if !value.is_empty() {
                            return None;
                        }
                        plan.set_require_dir(!negated);
                    }
                    "dir" => {
                        if value.is_empty() {
                            plan.set_require_dir(!negated);
                        } else if !negated {
                            plan.set_require_dir(true);
                            plan.push_ascii_name_term(value, false)?;
                        } else {
                            return None;
                        }
                    }
                    "file" => {
                        if value.is_empty() {
                            plan.set_require_dir(negated);
                        } else if !negated {
                            plan.set_require_dir(false);
                            plan.push_ascii_name_term(value, false)?;
                        } else {
                            return None;
                        }
                    }
                    "name" => {
                        if value.is_empty() || !value.is_ascii() {
                            return None;
                        }
                        let lower = value.to_ascii_lowercase().into_bytes();
                        if !negated {
                            if plan.primary_lower_bytes.is_empty() {
                                plan.primary_lower_bytes = lower.clone();
                            }
                            plan.folded_ascii_literal_terms
                                .push(lower.iter().map(|&b| u16::from(b)).collect());
                        }
                        plan.literals.push((lower, negated));
                    }
                    "regex" => {
                        let compiled = CompiledRegexFilter::compile(value)?;
                        if !negated {
                            let pf = compiled.prefilter();
                            let mut push_run = |run: &[u8]| {
                                if !run.is_empty() {
                                    plan.extra_char_mask |= compute_needle_char_mask(run);
                                    if run.len() >= 3 {
                                        plan.folded_ascii_literal_terms
                                            .push(run.iter().map(|&b| u16::from(b)).collect());
                                    }
                                }
                            };
                            push_run(&pf.prefix_folded);
                            for lit in &pf.required_literals {
                                push_run(lit);
                            }
                            push_run(&pf.suffix_folded);
                        }
                        plan.regexes.push((compiled, negated));
                    }
                    "fuzzy" => {
                        if value.is_empty() || value.len() > 128 || !value.is_ascii() {
                            return None;
                        }
                        let lower = value.to_ascii_lowercase().into_bytes();
                        if !negated {
                            plan.extra_char_mask |= compute_needle_char_mask(&lower);
                        }
                        plan.fuzzy_terms.push((lower, negated));
                    }
                    "video" | "pic" | "image" | "audio" | "doc" | "code" | "zip" | "archive"
                    | "exe" => {
                        let canonical = normalize_kind_name(&norm_key)?;
                        let exts = kind_extensions_for(canonical)?;
                        if value.is_empty() {
                            if !negated {
                                plan.set_require_dir(false);
                            }
                            plan.ext_clauses
                                .push(make_ext_clause(index, exts, true, negated)?);
                        } else if !negated {
                            plan.set_require_dir(false);
                            plan.ext_clauses
                                .push(make_ext_clause(index, exts, true, false)?);
                            plan.push_ascii_name_term(value, false)?;
                        } else {
                            return None;
                        }
                    }
                    _ => return None,
                }
                continue;
            }

            if token.contains(['\\', '/']) {
                return None;
            }
            plan.push_ascii_name_term(&token, negated)?;
        }

        plan.metadata_only = plan.literals.is_empty()
            && plan.globs.is_empty()
            && plan.regexes.is_empty()
            && plan.fuzzy_terms.is_empty();

        if plan.require_dir.is_none()
            && plan.size_filters.is_empty()
            && plan.alloc_filters.is_empty()
            && plan.mod_filters.is_empty()
            && plan.cre_filters.is_empty()
            && plan.empty_filters.is_empty()
            && plan.ext_clauses.is_empty()
            && plan.globs.is_empty()
            && plan.regexes.is_empty()
            && plan.fuzzy_terms.is_empty()
            && plan.literals.len() == 1
            && !plan.literals[0].1
        {
            plan.single_ascii_literal = Some(plan.literals[0].0.clone());
        }

        Some(plan)
    }

    fn push_ascii_name_term(&mut self, term: &str, negated: bool) -> Option<()> {
        if !term.is_ascii() {
            return None;
        }
        let lower = term.to_ascii_lowercase().into_bytes();
        if lower.contains(&b'*') || lower.contains(&b'?') {
            if !negated {
                let mut best_primary: &[u8] = &[];
                for run in lower.split(|&b| b == b'*' || b == b'?') {
                    if run.is_empty() || run == b"." {
                        continue;
                    }
                    if run.len() >= 3 {
                        self.folded_ascii_literal_terms
                            .push(run.iter().map(|&b| u16::from(b)).collect());
                    }
                    let run_dot = run.starts_with(b".");
                    let best_dot = best_primary.starts_with(b".");
                    if best_primary.is_empty()
                        || (!run_dot && best_dot)
                        || (run_dot == best_dot && run.len() > best_primary.len())
                    {
                        best_primary = run;
                    }
                }
                if self.primary_lower_bytes.is_empty() && !best_primary.is_empty() {
                    self.primary_lower_bytes = best_primary.to_vec();
                }
            }
            self.globs.push((lower, negated));
        } else {
            if !negated && !lower.is_empty() {
                if self.primary_lower_bytes.is_empty() {
                    self.primary_lower_bytes = lower.clone();
                }
                self.folded_ascii_literal_terms
                    .push(lower.iter().map(|&b| u16::from(b)).collect());
            }
            self.literals.push((lower, negated));
        }
        Some(())
    }

    #[inline]
    fn matches_metadata(&self, rec: &CompactRecord) -> bool {
        if let Some(want_dir) = self.require_dir
            && rec.is_dir() != want_dir
        {
            return false;
        }
        for &(filter, neg) in &self.size_filters {
            if eval_size_filter(filter, rec.size_bytes) == neg {
                return false;
            }
        }
        for &(filter, neg) in &self.alloc_filters {
            let ok = rec.allocated_known() && eval_size_filter(filter, rec.allocated_size_bytes);
            if ok == neg {
                return false;
            }
        }
        for &(filter, neg) in &self.mod_filters {
            if eval_date_filter(filter, rec.modified_time) == neg {
                return false;
            }
        }
        for &(filter, neg) in &self.cre_filters {
            if eval_date_filter(filter, rec.created_time) == neg {
                return false;
            }
        }
        for &neg in &self.empty_filters {
            let is_empty = !rec.is_dir() && rec.size_bytes == 0;
            if is_empty == neg {
                return false;
            }
        }
        true
    }

    #[inline]
    fn matches_extensions(&self, index: &CompactSearchIndex, rec: &CompactRecord) -> bool {
        for clause in &self.ext_clauses {
            let matched = if clause.files_only && rec.is_dir() {
                false
            } else if rec.ext_id != 0 {
                let eid = rec.ext_id as usize;
                eid < clause.allowed_ids.len() && clause.allowed_ids[eid]
            } else if clause.files_only {
                // Files with valid ASCII kind extensions always have `ext_id != 0`, except dotfiles
                // like `.rs` or rare non-alphanumeric extensions.
                let folded = index.name_folded_bytes_at(rec);
                has_ascii_extension_bytes(folded, &clause.exts_lower)
            } else {
                // `ext:` also matches directories like `foo.rs` or dotfiles `.rs`.
                let folded = index.name_folded_bytes_at(rec);
                has_ascii_extension_bytes(folded, &clause.exts_lower)
            };
            if matched == clause.negated {
                return false;
            }
        }
        true
    }
}

#[inline]
fn has_ascii_extension_bytes(folded: &[u8], exts_lower: &[Vec<u8>]) -> bool {
    let Some(dot) = folded.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let tail = &folded[dot + 1..];
    exts_lower.iter().any(|ext| tail == ext.as_slice())
}

// --- Hit scoring, top-K cutoff, and comparison ---

#[derive(Clone, Copy)]
struct ScoredHit {
    rec_idx: u32,
    tier: u8,
    name_u64: u64,
    sort_u64: u64,
}

/// Packs the first up-to-8 bytes of `folded` in big-endian order (zero-padded on the right).
/// Since filenames contain no NUL bytes, `name_prefix_u64(a) > name_prefix_u64(b)` strictly implies
/// `a > b` lexicographically, and `name_prefix_u64(a) < name_prefix_u64(b)` strictly implies `a < b`.
#[inline(always)]
fn name_prefix_u64(folded: &[u8]) -> u64 {
    let len = folded.len();
    if len >= 8 {
        return u64::from_be_bytes([
            folded[0], folded[1], folded[2], folded[3], folded[4], folded[5], folded[6], folded[7],
        ]);
    }
    let mut buf = [0u8; 8];
    buf[..len].copy_from_slice(folded);
    u64::from_be_bytes(buf)
}

#[derive(Clone, Copy)]
struct WorkerCutoff {
    active: bool,
    worst_tier: u8,
    worst_name_u64: u64,
    worst_sort_u64: u64,
}

impl WorkerCutoff {
    const fn inactive() -> Self {
        Self {
            active: false,
            worst_tier: u8::MAX,
            worst_name_u64: u64::MAX,
            worst_sort_u64: u64::MAX,
        }
    }

    #[inline]
    fn update(&mut self, worst: ScoredHit) {
        self.active = true;
        self.worst_tier = worst.tier;
        self.worst_name_u64 = worst.name_u64;
        self.worst_sort_u64 = worst.sort_u64;
    }

    /// Returns `true` iff a record with `(tier, name_u64, sort_u64)` is strictly worse than the
    /// `max_results`-th hit already retained by this worker.
    #[inline(always)]
    fn rejects_hit(
        &self,
        tier: u8,
        name_u64: u64,
        sort_u64: u64,
        sort_field: SortField,
        descending: bool,
    ) -> bool {
        if !self.active {
            return false;
        }
        match sort_field {
            SortField::Relevance => {
                tier > self.worst_tier
                    || (tier == self.worst_tier && name_u64 > self.worst_name_u64)
            }
            SortField::Name | SortField::Path => {
                if descending {
                    name_u64 < self.worst_name_u64
                } else {
                    name_u64 > self.worst_name_u64
                }
            }
            SortField::Size
            | SortField::Modified
            | SortField::Created
            | SortField::AllocatedSize => {
                if descending {
                    sort_u64 < self.worst_sort_u64
                } else {
                    sort_u64 > self.worst_sort_u64
                }
            }
        }
    }

    /// Pre-name rejection using ONLY `CompactRecord` numeric sort fields (before touching names).
    #[inline(always)]
    fn rejects_record_before_name(
        &self,
        rec: &CompactRecord,
        sort_field: SortField,
        descending: bool,
    ) -> bool {
        if !self.active {
            return false;
        }
        match sort_field {
            SortField::Size
            | SortField::Modified
            | SortField::Created
            | SortField::AllocatedSize => {
                let s = sort_key_u64(rec, sort_field);
                if descending {
                    s < self.worst_sort_u64
                } else {
                    s > self.worst_sort_u64
                }
            }
            SortField::Relevance | SortField::Name | SortField::Path => false,
        }
    }
}

/// Executes `request` against an immutable `CompactSearchIndex` without touching SQLite
/// or any engine mutex.
///
/// Returns `None` if the requested folder scope is not present in `index` (so the caller
/// may fall back or report `Unavailable`).
pub fn search_compact_index(
    index: &CompactSearchIndex,
    request: &IndexedSearchRequest,
    query_str: &str,
    scope_path_str: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<IndexedSearchResponse> {
    if index.is_empty() {
        return None;
    }

    let scope = SearchScope::from_u8(request.scope).unwrap_or(SearchScope::AllIndexedLocations);
    let sort_field = SortField::from_u8(request.sort_field).unwrap_or(SortField::Relevance);
    let max_results =
        (request.max_results as usize).clamp(1, K_MAX_INDEXED_SEARCH_RESULT_COUNT as usize);

    // Determine allowed volume bitmask (supports up to 64 volumes in O(1) bit test).
    let mut vol_mask = 0u64;
    let scope_drive = extract_drive_prefix(scope_path_str);
    for (vi, vol) in index.volumes.iter().enumerate() {
        if vi >= 64 || !vol.available || vol.prefix.is_empty() {
            continue;
        }
        if scope == SearchScope::AllIndexedLocations
            || scope_drive.is_some_and(|d| vol.prefix.eq_ignore_ascii_case(d))
        {
            vol_mask |= 1u64 << vi;
        }
    }
    if vol_mask == 0 {
        return None;
    }

    // Resolve folder scope index when scoped to a folder/subtree.
    let is_folder_scoped = matches!(
        scope,
        SearchScope::CurrentFolder | SearchScope::CurrentFolderAndSubfolders
    );
    let recursive = scope == SearchScope::CurrentFolderAndSubfolders;
    let scope_dir_idx = if is_folder_scoped && !scope_path_str.is_empty() {
        Some(index.find_dir_index_by_path(scope_path_str)?)
    } else {
        None
    };

    let plan = CompactQueryPlan::compile_direct(query_str, index);

    // Instant empty short-circuit for contradictory filters (e.g. `is:folder is:file`).
    if plan.as_ref().is_some_and(|p| p.impossible) {
        return Some(IndexedSearchResponse {
            request_id: request.request_id,
            status: IndexedSearchStatus::Completed,
            truncated: false,
            candidates: Vec::new(),
        });
    }

    // Lazily build canonical `Query` only when the byte-native plan cannot handle the query
    // (OR branches, folder/path filters, non-ASCII literals) or if a fold-exceptional /
    // non-ASCII-glob record is encountered during evaluation.
    let lazy_parsed: OnceLock<Query> = OnceLock::new();
    let get_parsed = || -> &Query {
        lazy_parsed.get_or_init(|| parse_query(query_str, FilterRegistry::with_defaults()))
    };
    let parsed_if_no_plan: Option<&Query> = if plan.is_none() {
        Some(get_parsed())
    } else {
        None
    };

    let (has_or, folded_terms): (bool, &[Vec<u16>]) = match &plan {
        Some(p) => (false, &p.folded_ascii_literal_terms),
        None => {
            let p = parsed_if_no_plan.expect("parsed");
            (!p.or_branches.is_empty(), &p.folded_ascii_literal_terms)
        }
    };

    // Build required 64-bit char_mask across all positive ASCII literal terms, fuzzy terms,
    // and mandatory regex prefilter runs.
    let mut required_char_mask = plan.as_ref().map_or(0, |p| p.extra_char_mask);
    if !has_or {
        for term in folded_terms {
            if !term.is_empty() && term.iter().all(|&c| c <= 0x7f) {
                let bytes: Vec<u8> = term.iter().map(|&c| c as u8).collect();
                required_char_mask |= compute_needle_char_mask(&bytes);
            }
        }
        required_char_mask &= !(1u64 << 63);
    }

    // Extract canonical positive extensions for CSR ExtensionIndex narrowing.
    let positive_exts = if !has_or {
        extract_positive_extensions_canonical(query_str)
    } else {
        Vec::new()
    };

    let (candidate_source, scope_already_verified) = select_candidates(
        index,
        has_or,
        folded_terms,
        &positive_exts,
        scope_dir_idx,
        recursive,
    );

    if is_cancelled() {
        return Some(IndexedSearchResponse {
            request_id: request.request_id,
            status: IndexedSearchStatus::Cancelled,
            truncated: false,
            candidates: Vec::new(),
        });
    }

    let primary_lower_bytes: Vec<u8> = match &plan {
        Some(p) => p.primary_lower_bytes.clone(),
        None => parsed_if_no_plan
            .expect("parsed")
            .primary_term
            .bytes()
            .map(|b| b.to_ascii_lowercase())
            .collect(),
    };

    let eval_ctx = EvalContext {
        index,
        query_str,
        lazy_parsed: &lazy_parsed,
        plan: plan.as_ref(),
        primary_lower_bytes: &primary_lower_bytes,
        vol_mask,
        required_char_mask,
        scope_dir_idx: if scope_already_verified {
            None
        } else {
            scope_dir_idx
        },
        recursive,
        sort_field,
        descending: request.descending,
        max_results,
    };

    let (mut hits, truncated) = match candidate_source {
        CandidateSource::Empty => (Vec::new(), false),
        CandidateSource::Slice(slice) => {
            evaluate_candidate_list(&eval_ctx, slice, is_cancelled).ok()?
        }
        CandidateSource::Owned(vec) => {
            evaluate_candidate_list(&eval_ctx, &vec, is_cancelled).ok()?
        }
        CandidateSource::Range(start, end) => {
            evaluate_record_range(&eval_ctx, start, end, is_cancelled).ok()?
        }
    };

    if is_cancelled() {
        return Some(IndexedSearchResponse {
            request_id: request.request_id,
            status: IndexedSearchStatus::Cancelled,
            truncated: false,
            candidates: Vec::new(),
        });
    }

    let total_truncated = truncated || hits.len() > max_results;

    // Sort/select top `max_results` BEFORE resolving any folder paths!
    let cmp_hits = |a: &ScoredHit, b: &ScoredHit| -> std::cmp::Ordering {
        compare_hits(index, a, b, sort_field, request.descending)
    };

    if hits.len() > max_results {
        hits.select_nth_unstable_by(max_results, cmp_hits);
        hits.truncate(max_results);
    }
    hits.sort_unstable_by(cmp_hits);

    // Lazy DirCache path materialization ONLY for the final <= max_results survivors!
    let mut dir_cache: HashMap<u32, String> = HashMap::with_capacity(hits.len().min(256));
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let rec = &index.records[hit.rec_idx as usize];
        let vol = &index.volumes[rec.volume_idx as usize];
        let name_str = index.name_utf8_at(rec);
        let folder_str = index.resolve_folder_cached(hit.rec_idx, &mut dir_cache);
        let parent_frn = if rec.parent_idx != u32::MAX {
            index
                .records
                .get(rec.parent_idx as usize)
                .map_or(0, |p| p.frn_low)
        } else {
            rec.frn_low
        };
        out.push(IndexedSearchCandidate {
            name: name_str.encode_utf16().collect(),
            folder: folder_str.encode_utf16().collect(),
            size_bytes: rec.size_bytes,
            modified_time: rec.modified_time,
            is_directory: rec.is_dir(),
            created_time: rec.created_time,
            volume_id: vol.row_id.0,
            id: rec.frn_low,
            parent_id: parent_frn,
            persistent_indexed: true,
            allocated_size_bytes: rec.allocated_size_bytes,
            allocated_size_known: rec.allocated_known(),
        });
    }

    Some(IndexedSearchResponse {
        request_id: request.request_id,
        status: IndexedSearchStatus::Completed,
        truncated: total_truncated,
        candidates: out,
    })
}

enum CandidateSource<'a> {
    Empty,
    Slice(&'a [u32]),
    Owned(Vec<u32>),
    Range(usize, usize),
}

/// Narrows a sorted candidate slice to `[sub_start, sub_end)` in O(log N) via binary search.
#[inline]
fn narrow_sorted_to_range(sorted: &[u32], sub_start: usize, sub_end: usize) -> &[u32] {
    let lo = sorted.partition_point(|&id| (id as usize) < sub_start);
    let hi = sorted.partition_point(|&id| (id as usize) < sub_end);
    if lo < hi { &sorted[lo..hi] } else { &[] }
}

/// Returns `(CandidateSource, scope_already_verified)`.
fn select_candidates<'a>(
    index: &'a CompactSearchIndex,
    has_or: bool,
    folded_ascii_literal_terms: &[Vec<u16>],
    positive_exts: &[String],
    scope_dir_idx: Option<u32>,
    recursive: bool,
) -> (CandidateSource<'a>, bool) {
    // 1. Direct non-recursive folder scope -> borrow folder's children slice directly (zero alloc).
    if let Some(dir_idx) = scope_dir_idx
        && !recursive
    {
        let children = index.children_of(dir_idx);
        return if children.is_empty() {
            (CandidateSource::Empty, true)
        } else {
            (CandidateSource::Slice(children), true)
        };
    }

    // Optional contiguous DFS pre-order range for recursive folder scope.
    let dfs_subtree_range = if let Some(dir_idx) = scope_dir_idx
        && recursive
    {
        index.subtree_range(dir_idx)
    } else {
        None
    };

    // 2. Gather selective CSR Trigram candidates (borrowed when single posting).
    let trigram_cands: Option<TrigramLookupRef<'a>> =
        if !has_or && !folded_ascii_literal_terms.is_empty() {
            let term_refs: Vec<&[u16]> = folded_ascii_literal_terms
                .iter()
                .map(Vec::as_slice)
                .collect();
            match index
                .trigrams
                .lookup_terms_ref(&term_refs, K_MAX_TRIGRAM_CANDIDATES)
            {
                TrigramLookupRef::FullScan => None,
                other => Some(other),
            }
        } else {
            None
        };

    if let Some(ref tc) = trigram_cands {
        let is_empty = match tc {
            TrigramLookupRef::Borrowed(s) => s.is_empty(),
            TrigramLookupRef::Owned(v) => v.is_empty(),
            TrigramLookupRef::FullScan => false,
        };
        if is_empty {
            return (CandidateSource::Empty, true);
        }
    }

    // 3. Gather selective CSR Extension candidates (borrowed when single ext).
    let ext_cands: Option<ExtLookupRef<'a>> = if !has_or && !positive_exts.is_empty() {
        let refs: Vec<&str> = positive_exts.iter().map(String::as_str).collect();
        index
            .extensions
            .lookup_extensions_ref(&refs, K_MAX_EXT_CANDIDATES)
    } else {
        None
    };

    if let Some(ref ec) = ext_cands {
        let is_empty = match ec {
            ExtLookupRef::Borrowed(s) => s.is_empty(),
            ExtLookupRef::Owned(v) => v.is_empty(),
        };
        if is_empty {
            return (CandidateSource::Empty, true);
        }
    }

    // Combine trigram + extension postings, borrowing whenever possible.
    let combined: Option<CandidateSource<'a>> = match (trigram_cands, ext_cands) {
        (Some(tc), Some(ec)) => {
            let t_slice: &[u32] = match &tc {
                TrigramLookupRef::Borrowed(s) => s,
                TrigramLookupRef::Owned(v) => v.as_slice(),
                TrigramLookupRef::FullScan => &[],
            };
            let e_slice: &[u32] = match &ec {
                ExtLookupRef::Borrowed(s) => s,
                ExtLookupRef::Owned(v) => v.as_slice(),
            };
            let (t_scoped, e_scoped) = if let Some((s, e)) = dfs_subtree_range {
                (
                    narrow_sorted_to_range(t_slice, s, e),
                    narrow_sorted_to_range(e_slice, s, e),
                )
            } else {
                (t_slice, e_slice)
            };
            let mut inter = Vec::with_capacity(t_scoped.len().min(e_scoped.len()));
            intersect_sorted_gallop(&mut inter, t_scoped, e_scoped);
            if inter.is_empty() {
                return (CandidateSource::Empty, true);
            }
            return (CandidateSource::Owned(inter), true);
        }
        (Some(tc), None) => match tc {
            TrigramLookupRef::Borrowed(s) => Some(CandidateSource::Slice(s)),
            TrigramLookupRef::Owned(v) => Some(CandidateSource::Owned(v)),
            TrigramLookupRef::FullScan => None,
        },
        (None, Some(ec)) => match ec {
            ExtLookupRef::Borrowed(s) => Some(CandidateSource::Slice(s)),
            ExtLookupRef::Owned(v) => Some(CandidateSource::Owned(v)),
        },
        (None, None) => None,
    };

    if let Some(src) = combined {
        if let Some((sub_start, sub_end)) = dfs_subtree_range {
            // Narrow sorted posting slice directly to `[sub_start, sub_end)` in O(log N)!
            return match src {
                CandidateSource::Slice(s) => {
                    let narrowed = narrow_sorted_to_range(s, sub_start, sub_end);
                    if narrowed.is_empty() {
                        (CandidateSource::Empty, true)
                    } else {
                        (CandidateSource::Slice(narrowed), true)
                    }
                }
                CandidateSource::Owned(v) => {
                    let narrowed = narrow_sorted_to_range(&v, sub_start, sub_end).to_vec();
                    if narrowed.is_empty() {
                        (CandidateSource::Empty, true)
                    } else {
                        (CandidateSource::Owned(narrowed), true)
                    }
                }
                other => (other, false),
            };
        }
        return (src, false);
    }

    // 4. Recursive folder scope with no selective trigram/ext -> contiguous DFS slice scan!
    if let Some((sub_start, sub_end)) = dfs_subtree_range {
        if sub_start >= sub_end {
            return (CandidateSource::Empty, true);
        }
        return (CandidateSource::Range(sub_start, sub_end), true);
    }

    (CandidateSource::Range(0, index.records.len()), false)
}

struct EvalContext<'a> {
    index: &'a CompactSearchIndex,
    query_str: &'a str,
    lazy_parsed: &'a OnceLock<Query>,
    plan: Option<&'a CompactQueryPlan>,
    primary_lower_bytes: &'a [u8],
    vol_mask: u64,
    required_char_mask: u64,
    scope_dir_idx: Option<u32>,
    recursive: bool,
    sort_field: SortField,
    descending: bool,
    max_results: usize,
}

impl EvalContext<'_> {
    #[inline]
    fn parsed(&self) -> &Query {
        self.lazy_parsed
            .get_or_init(|| parse_query(self.query_str, FilterRegistry::with_defaults()))
    }
}

fn evaluate_candidate_list(
    ctx: &EvalContext<'_>,
    candidates: &[u32],
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(Vec<ScoredHit>, bool), SearchExecutionError> {
    let n = candidates.len();
    if n == 0 {
        return Ok((Vec::new(), false));
    }
    let pool = SearchWorkerPool::global();
    if n < K_PARALLEL_THRESHOLD || pool.worker_count() <= 1 {
        let mut local = Vec::with_capacity(n.min(ctx.max_results.saturating_mul(2)).min(1024));
        let mut local_truncated = false;
        let mut cutoff = WorkerCutoff::inactive();
        let prune_trigger = ctx
            .max_results
            .saturating_add((ctx.max_results / 4).max(64));
        let mut u16_buf: Vec<u16> = Vec::new();
        let mut dir_cache: HashMap<u32, String> = HashMap::new();
        let worker_regexes: Option<&[(CompiledRegexFilter, bool)]> =
            ctx.plan.map(|p| p.regexes.as_slice());

        for (step, &rec_idx) in candidates.iter().enumerate() {
            if (step & 1023) == 0 && is_cancelled() {
                break;
            }
            let Some(rec) = ctx.index.records.get(rec_idx as usize) else {
                continue;
            };
            if let Some(hit) = test_single_record(
                ctx,
                rec_idx,
                rec,
                &cutoff,
                worker_regexes,
                &mut u16_buf,
                &mut dir_cache,
            ) {
                local.push(hit);
                if local.len() >= prune_trigger {
                    prune_and_tighten(ctx, &mut local, &mut cutoff);
                    local_truncated = true;
                }
            }
        }
        return Ok((local, local_truncated));
    }

    let num_workers = pool.worker_count();
    let chunk_size = n.div_ceil(num_workers);
    let active_workers = n.div_ceil(chunk_size).min(num_workers);
    let cancel_flag = AtomicBool::new(false);
    let results: Vec<Mutex<(Vec<ScoredHit>, bool)>> = (0..active_workers)
        .map(|_| Mutex::new((Vec::new(), false)))
        .collect();
    let prune_trigger = ctx
        .max_results
        .saturating_add((ctx.max_results / 4).max(64));

    pool.execute(
        active_workers,
        || {
            let end = chunk_size.min(n);
            let mut local = Vec::with_capacity(ctx.max_results.min(256));
            let mut local_truncated = false;
            let mut cutoff = WorkerCutoff::inactive();
            let mut u16_buf: Vec<u16> = Vec::new();
            let mut dir_cache: HashMap<u32, String> = HashMap::new();
            let worker_regexes: Option<&[(CompiledRegexFilter, bool)]> =
                ctx.plan.map(|p| p.regexes.as_slice());

            for (step, &rec_idx) in candidates[0..end].iter().enumerate() {
                if (step & 2047) == 0 && is_cancelled() {
                    cancel_flag.store(true, Ordering::Relaxed);
                    break;
                }
                let Some(rec) = ctx.index.records.get(rec_idx as usize) else {
                    continue;
                };
                if let Some(hit) = test_single_record(
                    ctx,
                    rec_idx,
                    rec,
                    &cutoff,
                    worker_regexes,
                    &mut u16_buf,
                    &mut dir_cache,
                ) {
                    local.push(hit);
                    if local.len() >= prune_trigger {
                        prune_and_tighten(ctx, &mut local, &mut cutoff);
                        local_truncated = true;
                    }
                }
            }
            if local.len() > ctx.max_results {
                prune_and_tighten(ctx, &mut local, &mut cutoff);
                local_truncated = true;
            }
            let mut slot = results[0]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = (local, local_truncated);
        },
        &|w| {
            let start = w * chunk_size;
            if start >= n {
                return;
            }
            let end = (start + chunk_size).min(n);
            let mut local = Vec::with_capacity(ctx.max_results.min(256));
            let mut local_truncated = false;
            let mut cutoff = WorkerCutoff::inactive();
            let mut u16_buf: Vec<u16> = Vec::new();
            let mut dir_cache: HashMap<u32, String> = HashMap::new();
            let local_regexes: Vec<(CompiledRegexFilter, bool)> = ctx
                .plan
                .map(|p| {
                    p.regexes
                        .iter()
                        .map(|(re, neg)| (re.clone_for_worker(), *neg))
                        .collect()
                })
                .unwrap_or_default();
            let worker_regexes = if local_regexes.is_empty() {
                None
            } else {
                Some(local_regexes.as_slice())
            };

            for (step, &rec_idx) in candidates[start..end].iter().enumerate() {
                if (step & 2047) == 0 && cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let Some(rec) = ctx.index.records.get(rec_idx as usize) else {
                    continue;
                };
                if let Some(hit) = test_single_record(
                    ctx,
                    rec_idx,
                    rec,
                    &cutoff,
                    worker_regexes,
                    &mut u16_buf,
                    &mut dir_cache,
                ) {
                    local.push(hit);
                    if local.len() >= prune_trigger {
                        prune_and_tighten(ctx, &mut local, &mut cutoff);
                        local_truncated = true;
                    }
                }
            }
            if local.len() > ctx.max_results {
                prune_and_tighten(ctx, &mut local, &mut cutoff);
                local_truncated = true;
            }
            let mut slot = results[w]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = (local, local_truncated);
        },
    )?;

    Ok(merge_worker_batches(results))
}

fn evaluate_record_range(
    ctx: &EvalContext<'_>,
    range_start: usize,
    range_end: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(Vec<ScoredHit>, bool), SearchExecutionError> {
    let n = range_end.saturating_sub(range_start);
    if n == 0 {
        return Ok((Vec::new(), false));
    }
    let pool = SearchWorkerPool::global();
    let prune_trigger = ctx
        .max_results
        .saturating_add((ctx.max_results / 4).max(64));

    if n < K_PARALLEL_THRESHOLD || pool.worker_count() <= 1 {
        let mut local = Vec::with_capacity(n.min(ctx.max_results).min(512));
        let mut local_truncated = false;
        let mut cutoff = WorkerCutoff::inactive();
        let mut u16_buf: Vec<u16> = Vec::new();
        let mut dir_cache: HashMap<u32, String> = HashMap::new();
        let worker_regexes: Option<&[(CompiledRegexFilter, bool)]> =
            ctx.plan.map(|p| p.regexes.as_slice());

        for rec_idx in range_start..range_end {
            if (rec_idx & 4095) == 0 && is_cancelled() {
                break;
            }
            let rec = &ctx.index.records[rec_idx];
            if let Some(hit) = test_single_record(
                ctx,
                rec_idx as u32,
                rec,
                &cutoff,
                worker_regexes,
                &mut u16_buf,
                &mut dir_cache,
            ) {
                local.push(hit);
                if local.len() >= prune_trigger {
                    prune_and_tighten(ctx, &mut local, &mut cutoff);
                    local_truncated = true;
                }
            }
        }
        return Ok((local, local_truncated));
    }

    let num_workers = pool.worker_count();
    let chunk_size = n.div_ceil(num_workers);
    let active_workers = n.div_ceil(chunk_size).min(num_workers);
    let cancel_flag = AtomicBool::new(false);
    let results: Vec<Mutex<(Vec<ScoredHit>, bool)>> = (0..active_workers)
        .map(|_| Mutex::new((Vec::new(), false)))
        .collect();

    pool.execute(
        active_workers,
        || {
            let end = (range_start + chunk_size).min(range_end);
            let mut local = Vec::with_capacity(ctx.max_results.min(256));
            let mut local_truncated = false;
            let mut cutoff = WorkerCutoff::inactive();
            let mut u16_buf: Vec<u16> = Vec::new();
            let mut dir_cache: HashMap<u32, String> = HashMap::new();
            let worker_regexes: Option<&[(CompiledRegexFilter, bool)]> =
                ctx.plan.map(|p| p.regexes.as_slice());

            for rec_idx in range_start..end {
                if (rec_idx & 4095) == 0 && is_cancelled() {
                    cancel_flag.store(true, Ordering::Relaxed);
                    break;
                }
                let rec = &ctx.index.records[rec_idx];
                if let Some(hit) = test_single_record(
                    ctx,
                    rec_idx as u32,
                    rec,
                    &cutoff,
                    worker_regexes,
                    &mut u16_buf,
                    &mut dir_cache,
                ) {
                    local.push(hit);
                    if local.len() >= prune_trigger {
                        prune_and_tighten(ctx, &mut local, &mut cutoff);
                        local_truncated = true;
                    }
                }
            }
            if local.len() > ctx.max_results {
                prune_and_tighten(ctx, &mut local, &mut cutoff);
                local_truncated = true;
            }
            let mut slot = results[0]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = (local, local_truncated);
        },
        &|w| {
            let start = range_start + w * chunk_size;
            if start >= range_end {
                return;
            }
            let end = (start + chunk_size).min(range_end);
            let mut local = Vec::with_capacity(ctx.max_results.min(256));
            let mut local_truncated = false;
            let mut cutoff = WorkerCutoff::inactive();
            let mut u16_buf: Vec<u16> = Vec::new();
            let mut dir_cache: HashMap<u32, String> = HashMap::new();
            let local_regexes: Vec<(CompiledRegexFilter, bool)> = ctx
                .plan
                .map(|p| {
                    p.regexes
                        .iter()
                        .map(|(re, neg)| (re.clone_for_worker(), *neg))
                        .collect()
                })
                .unwrap_or_default();
            let worker_regexes = if local_regexes.is_empty() {
                None
            } else {
                Some(local_regexes.as_slice())
            };

            for rec_idx in start..end {
                if (rec_idx & 4095) == 0 && cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                let rec = &ctx.index.records[rec_idx];
                if let Some(hit) = test_single_record(
                    ctx,
                    rec_idx as u32,
                    rec,
                    &cutoff,
                    worker_regexes,
                    &mut u16_buf,
                    &mut dir_cache,
                ) {
                    local.push(hit);
                    if local.len() >= prune_trigger {
                        prune_and_tighten(ctx, &mut local, &mut cutoff);
                        local_truncated = true;
                    }
                }
            }
            if local.len() > ctx.max_results {
                prune_and_tighten(ctx, &mut local, &mut cutoff);
                local_truncated = true;
            }
            let mut slot = results[w]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = (local, local_truncated);
        },
    )?;

    Ok(merge_worker_batches(results))
}

fn merge_worker_batches(results: Vec<Mutex<(Vec<ScoredHit>, bool)>>) -> (Vec<ScoredHit>, bool) {
    let mut merged = Vec::new();
    let mut any_truncated = false;
    for cell in results {
        let (mut part, trunc) = cell
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        any_truncated |= trunc;
        if merged.is_empty() {
            merged = part;
        } else {
            merged.append(&mut part);
        }
    }
    (merged, any_truncated)
}

#[inline]
fn prune_and_tighten(ctx: &EvalContext<'_>, local: &mut Vec<ScoredHit>, cutoff: &mut WorkerCutoff) {
    let keep = ctx.max_results;
    if local.len() <= keep {
        return;
    }
    let idx = keep - 1;
    let index = ctx.index;
    let sf = ctx.sort_field;
    let desc = ctx.descending;
    local.select_nth_unstable_by(idx, |a, b| compare_hits(index, a, b, sf, desc));
    let worst = local[idx];
    local.truncate(keep);
    cutoff.update(worst);
}

#[inline]
fn compare_hits(
    index: &CompactSearchIndex,
    a: &ScoredHit,
    b: &ScoredHit,
    sort_field: SortField,
    descending: bool,
) -> std::cmp::Ordering {
    let ord = match sort_field {
        SortField::Relevance => a
            .tier
            .cmp(&b.tier)
            .then_with(|| a.name_u64.cmp(&b.name_u64))
            .then_with(|| {
                let na = index.name_folded_bytes_at(&index.records[a.rec_idx as usize]);
                let nb = index.name_folded_bytes_at(&index.records[b.rec_idx as usize]);
                na.cmp(nb)
            }),
        SortField::Name | SortField::Path => a.name_u64.cmp(&b.name_u64).then_with(|| {
            let na = index.name_folded_bytes_at(&index.records[a.rec_idx as usize]);
            let nb = index.name_folded_bytes_at(&index.records[b.rec_idx as usize]);
            na.cmp(nb)
        }),
        SortField::Size | SortField::Modified | SortField::Created | SortField::AllocatedSize => {
            a.sort_u64.cmp(&b.sort_u64)
        }
    };
    let directed = if descending && sort_field != SortField::Relevance {
        ord.reverse()
    } else {
        ord
    };
    directed.then_with(|| a.rec_idx.cmp(&b.rec_idx))
}

#[inline(always)]
fn test_single_record(
    ctx: &EvalContext<'_>,
    rec_idx: u32,
    rec: &CompactRecord,
    cutoff: &WorkerCutoff,
    worker_regexes: Option<&[(CompiledRegexFilter, bool)]>,
    u16_buf: &mut Vec<u16>,
    dir_cache: &mut HashMap<u32, String>,
) -> Option<ScoredHit> {
    if rec.is_volume_root() || rec.name_len == 0 {
        return None;
    }
    // 1. O(1) volume bitmask check
    if rec.volume_idx >= 64 || (ctx.vol_mask & (1u64 << rec.volume_idx)) == 0 {
        return None;
    }

    // 2. O(1) numeric sort-field cutoff BEFORE reading names (for Size/Modified/Created/Alloc)
    if cutoff.rejects_record_before_name(rec, ctx.sort_field, ctx.descending) {
        return None;
    }

    // 3. Fast byte-native `CompactQueryPlan` path (zero UTF-16, zero UTF-8 re-validation, zero String alloc!)
    if let Some(plan) = ctx.plan {
        // 3a. Metadata checks FIRST (pure 72-byte CompactRecord fields — zero name cache misses!)
        if !plan.matches_metadata(rec) {
            return None;
        }
        // 3b. O(1) interned extension-ID checks
        if !plan.ext_clauses.is_empty() && !plan.matches_extensions(ctx.index, rec) {
            return None;
        }
        // 3c. O(1) 64-bit character presence bitmask check
        if ctx.required_char_mask != 0
            && (rec.char_mask & (1u64 << 63)) == 0
            && (rec.char_mask & ctx.required_char_mask) != ctx.required_char_mask
        {
            return None;
        }
        // 3d. O(1) DFS subtree check if not already narrowed
        if let Some(dir_idx) = ctx.scope_dir_idx
            && !ctx.index.is_in_subtree(rec_idx, dir_idx, ctx.recursive)
        {
            return None;
        }

        let folded = ctx.index.name_folded_bytes_at(rec);
        let sort_u64 = sort_key_u64(rec, ctx.sort_field);

        // 3e. Metadata/extension-only fast path (e.g. `is:folder`, `size:>10mb`, `dm:...`, `ext:rs`, `kind:code`)
        if plan.metadata_only {
            let name_u64 = name_prefix_u64(folded);
            if cutoff.rejects_hit(2, name_u64, sort_u64, ctx.sort_field, ctx.descending) {
                return None;
            }
            return Some(ScoredHit {
                rec_idx,
                tier: 2,
                name_u64,
                sort_u64,
            });
        }

        // 3f. Single pure-ASCII literal fast path (e.g. "a", "rs", "car", "Cargo.toml")
        if let Some(ref needle) = plan.single_ascii_literal {
            if rec.name_is_ascii() || !rec.is_exceptional_fold() {
                let tier = if folded.len() >= needle.len() && folded[..needle.len()] == *needle {
                    if folded.len() == needle.len() {
                        0u8
                    } else {
                        1u8
                    }
                } else {
                    // Sound early reject: if worker already has `max_results` prefix/exact hits
                    // (`worst_tier <= 1`), a substring match (`tier = 2`) can NEVER enter top-K!
                    if cutoff.active
                        && ctx.sort_field == SortField::Relevance
                        && cutoff.worst_tier <= 1
                    {
                        return None;
                    }
                    let name_u64 = name_prefix_u64(folded);
                    if cutoff.rejects_hit(2, name_u64, sort_u64, ctx.sort_field, ctx.descending) {
                        return None;
                    }
                    if find_subslice_bytes(folded, needle) {
                        return Some(ScoredHit {
                            rec_idx,
                            tier: 2,
                            name_u64,
                            sort_u64,
                        });
                    }
                    return None;
                };
                let name_u64 = name_prefix_u64(folded);
                if cutoff.rejects_hit(tier, name_u64, sort_u64, ctx.sort_field, ctx.descending) {
                    return None;
                }
                return Some(ScoredHit {
                    rec_idx,
                    tier,
                    name_u64,
                    sort_u64,
                });
            }
            let name_u64 = name_prefix_u64(folded);
            // Fold-exceptional non-ASCII filename: verify via canonical `ParsedQuery`.
            if !matches_parsed_query_view(ctx.index, rec_idx, rec, ctx.parsed(), u16_buf, dir_cache)
            {
                return None;
            }
            let tier = if folded == needle.as_slice() {
                0u8
            } else if folded.starts_with(needle) {
                1u8
            } else {
                2u8
            };
            if cutoff.rejects_hit(tier, name_u64, sort_u64, ctx.sort_field, ctx.descending) {
                return None;
            }
            return Some(ScoredHit {
                rec_idx,
                tier,
                name_u64,
                sort_u64,
            });
        }

        // 3g. General byte-native compound plan (multi-token literals, ASCII globs, regex, fuzzy, negations)
        let name_u64 = name_prefix_u64(folded);
        // When there is no primary term and no positive fuzzy term, all hits have `tier = 2` ->
        // check name cutoff BEFORE regex/glob!
        if ctx.primary_lower_bytes.is_empty()
            && plan.fuzzy_terms.is_empty()
            && cutoff.rejects_hit(2, name_u64, sort_u64, ctx.sort_field, ctx.descending)
        {
            return None;
        }

        // Evaluate literals
        if !plan.literals.is_empty() {
            if rec.is_exceptional_fold() {
                if !matches_parsed_query_view(
                    ctx.index,
                    rec_idx,
                    rec,
                    ctx.parsed(),
                    u16_buf,
                    dir_cache,
                ) {
                    return None;
                }
                let tier = classify_tier_bytes(folded, ctx.primary_lower_bytes);
                if cutoff.rejects_hit(tier, name_u64, sort_u64, ctx.sort_field, ctx.descending) {
                    return None;
                }
                return Some(ScoredHit {
                    rec_idx,
                    tier,
                    name_u64,
                    sort_u64,
                });
            }
            for (needle, neg) in &plan.literals {
                if find_subslice_bytes(folded, needle) == *neg {
                    return None;
                }
            }
        }

        // Evaluate ASCII globs
        if !plan.globs.is_empty() {
            if !rec.name_is_ascii() {
                if !matches_parsed_query_view(
                    ctx.index,
                    rec_idx,
                    rec,
                    ctx.parsed(),
                    u16_buf,
                    dir_cache,
                ) {
                    return None;
                }
                let tier = classify_tier_bytes(folded, ctx.primary_lower_bytes);
                if cutoff.rejects_hit(tier, name_u64, sort_u64, ctx.sort_field, ctx.descending) {
                    return None;
                }
                return Some(ScoredHit {
                    rec_idx,
                    tier,
                    name_u64,
                    sort_u64,
                });
            }
            for (pat, neg) in &plan.globs {
                if glob_matches_folded_bytes(folded, pat) == *neg {
                    return None;
                }
            }
        }

        // Evaluate compiled byte regexes directly on `names_utf8` using worker-private instances
        // (zero UTF-16, zero String alloc, zero cross-thread regex Pool contention!), pre-filtered
        // by mandatory prefix/suffix/SWAR literals before invoking the regex engine.
        if let Some(regexes) = worker_regexes
            && !regexes.is_empty()
        {
            let is_ascii = rec.name_is_ascii();
            let mut raw_utf8_opt: Option<&[u8]> = None;
            for (re, neg) in regexes {
                let matched = if is_ascii && re.has_exact_folded_fast_path() {
                    re.is_match_folded_ascii_fast(folded)
                } else {
                    let raw_utf8 = *raw_utf8_opt.get_or_insert_with(|| {
                        let start = rec.name_offset as usize;
                        let end = start.saturating_add(rec.name_len as usize);
                        ctx.index.names_utf8.get(start..end).unwrap_or(&[])
                    });
                    re.is_match_folded_and_raw(folded, raw_utf8, is_ascii)
                };
                if matched == *neg {
                    return None;
                }
            }
        }

        // Evaluate `fuzzy:<term>` ordered subsequence terms (already pre-pruned via `char_mask`).
        let mut best_fuzzy_tier: Option<u8> = None;
        if !plan.fuzzy_terms.is_empty() {
            if rec.is_exceptional_fold() {
                if !matches_parsed_query_view(
                    ctx.index,
                    rec_idx,
                    rec,
                    ctx.parsed(),
                    u16_buf,
                    dir_cache,
                ) {
                    return None;
                }
            } else {
                let start = rec.name_offset as usize;
                let end = start.saturating_add(rec.name_len as usize);
                let raw_utf8 = ctx.index.names_utf8.get(start..end).unwrap_or(&[]);
                for (needle, neg) in &plan.fuzzy_terms {
                    let score = fuzzy_subsequence_score_bytes(folded, raw_utf8, needle);
                    if score.is_some() == *neg {
                        return None;
                    }
                    if !neg && let Some(s) = score {
                        best_fuzzy_tier = Some(best_fuzzy_tier.map_or(s, |prev| prev.min(s)));
                    }
                }
            }
        }

        let tier = if ctx.primary_lower_bytes.is_empty()
            && let Some(ft) = best_fuzzy_tier
        {
            ft
        } else {
            classify_tier_bytes(folded, ctx.primary_lower_bytes)
        };
        if cutoff.rejects_hit(tier, name_u64, sort_u64, ctx.sort_field, ctx.descending) {
            return None;
        }
        return Some(ScoredHit {
            rec_idx,
            tier,
            name_u64,
            sort_u64,
        });
    }

    // 4. Fallback path (OR branches, folder/path filters, non-ASCII literals)
    if ctx.required_char_mask != 0
        && (rec.char_mask & (1u64 << 63)) == 0
        && (rec.char_mask & ctx.required_char_mask) != ctx.required_char_mask
    {
        return None;
    }
    if let Some(dir_idx) = ctx.scope_dir_idx
        && !ctx.index.is_in_subtree(rec_idx, dir_idx, ctx.recursive)
    {
        return None;
    }
    if !matches_parsed_query_view(ctx.index, rec_idx, rec, ctx.parsed(), u16_buf, dir_cache) {
        return None;
    }

    let folded = ctx.index.name_folded_bytes_at(rec);
    let tier = classify_tier_bytes(folded, ctx.primary_lower_bytes);
    let name_u64 = name_prefix_u64(folded);
    let sort_u64 = sort_key_u64(rec, ctx.sort_field);
    if cutoff.rejects_hit(tier, name_u64, sort_u64, ctx.sort_field, ctx.descending) {
        return None;
    }

    Some(ScoredHit {
        rec_idx,
        tier,
        name_u64,
        sort_u64,
    })
}

#[inline(always)]
fn classify_tier_bytes(folded: &[u8], primary_lower_bytes: &[u8]) -> u8 {
    if primary_lower_bytes.is_empty() {
        2
    } else if folded == primary_lower_bytes {
        0
    } else if folded.starts_with(primary_lower_bytes) {
        1
    } else {
        2
    }
}

fn matches_parsed_query_view(
    index: &CompactSearchIndex,
    rec_idx: u32,
    rec: &CompactRecord,
    parsed: &Query,
    u16_buf: &mut Vec<u16>,
    dir_cache: &mut HashMap<u32, String>,
) -> bool {
    let name_str = index.name_utf8_at(rec);
    if parsed.view_compatible && !parsed.requires_folder {
        u16_buf.clear();
        if rec.name_is_ascii() {
            u16_buf.extend(name_str.bytes().map(u16::from));
        } else {
            u16_buf.extend(name_str.encode_utf16());
        }
        let view = CandidateView {
            name: u16_buf.as_slice(),
            folder: "",
            size_bytes: rec.size_bytes,
            modified_time: rec.modified_time,
            is_directory: rec.is_dir(),
            created_time: rec.created_time,
            volume_id: index.volumes[rec.volume_idx as usize].row_id.0,
            id: rec.frn_low,
            parent_id: 0,
            persistent_indexed: true,
            name_ascii_lower: false,
            allocated_size_bytes: rec.allocated_size_bytes,
            allocated_size_known: rec.allocated_known(),
            name_is_ascii: rec.name_is_ascii(),
        };
        return parsed.matches_view(&view, None);
    }

    if parsed.view_compatible {
        u16_buf.clear();
        if rec.name_is_ascii() {
            u16_buf.extend(name_str.bytes().map(u16::from));
        } else {
            u16_buf.extend(name_str.encode_utf16());
        }
        let view = CandidateView {
            name: u16_buf.as_slice(),
            folder: "",
            size_bytes: rec.size_bytes,
            modified_time: rec.modified_time,
            is_directory: rec.is_dir(),
            created_time: rec.created_time,
            volume_id: index.volumes[rec.volume_idx as usize].row_id.0,
            id: rec.frn_low,
            parent_id: 0,
            persistent_indexed: true,
            name_ascii_lower: false,
            allocated_size_bytes: rec.allocated_size_bytes,
            allocated_size_known: rec.allocated_known(),
            name_is_ascii: rec.name_is_ascii(),
        };
        if !parsed.matches_view_without_folder(&view, None) {
            return false;
        }
    }

    let folder = index.resolve_folder_cached(rec_idx, dir_cache);
    let cand = Candidate {
        name: name_str.to_owned(),
        folder,
        size_bytes: rec.size_bytes,
        modified_time: rec.modified_time,
        is_directory: rec.is_dir(),
        created_time: rec.created_time,
        volume_id: index.volumes[rec.volume_idx as usize].row_id.0,
        id: rec.frn_low,
        parent_id: 0,
        persistent_indexed: true,
        allocated_size_bytes: rec.allocated_size_bytes,
        allocated_size_known: rec.allocated_known(),
    };
    parsed.matches(&cand)
}

#[inline(always)]
const fn sort_key_u64(rec: &CompactRecord, sort_field: SortField) -> u64 {
    match sort_field {
        SortField::Size => rec.size_bytes,
        SortField::Modified => rec.modified_time,
        SortField::Created => rec.created_time,
        SortField::AllocatedSize => rec.allocated_size_bytes,
        SortField::Relevance | SortField::Name | SortField::Path => 0,
    }
}

/// Byte-native case-insensitive glob matcher (`*` and `?`) on pre-folded ASCII bytes.
#[inline]
fn glob_matches_folded_bytes(text: &[u8], pattern: &[u8]) -> bool {
    let mut ti = 0usize;
    let mut pi = 0usize;
    let mut star: Option<usize> = None;
    let mut saved = 0usize;
    while ti < text.len() {
        if pi < pattern.len() && pattern[pi] == b'?' {
            ti += 1;
            pi += 1;
        } else if pi < pattern.len() && pattern[pi] != b'*' {
            if text[ti] == pattern[pi] {
                ti += 1;
                pi += 1;
            } else if let Some(s) = star {
                pi = s + 1;
                saved += 1;
                ti = saved;
            } else {
                return false;
            }
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            saved = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            saved += 1;
            ti = saved;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

const SWAR_LO: u64 = 0x0101_0101_0101_0101;
const SWAR_HI: u64 = 0x8080_8080_8080_8080;

#[inline(always)]
const fn swar_splat(b: u8) -> u64 {
    (b as u64).wrapping_mul(SWAR_LO)
}

#[inline(always)]
const fn swar_eq_mask(word: u64, splat: u64) -> u64 {
    let x = word ^ splat;
    x.wrapping_sub(SWAR_LO) & !x & SWAR_HI
}

/// SWAR 8-bytes-at-a-time substring search on pre-folded byte slices.
#[inline]
fn find_subslice_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let nlen = needle.len();
    if nlen == 0 {
        return true;
    }
    let hlen = haystack.len();
    if hlen < nlen {
        return false;
    }

    let first = needle[0];
    let first_splat = swar_splat(first);

    if nlen == 1 {
        let mut i = 0usize;
        while i + 8 <= hlen {
            let w = u64::from_le_bytes([
                haystack[i],
                haystack[i + 1],
                haystack[i + 2],
                haystack[i + 3],
                haystack[i + 4],
                haystack[i + 5],
                haystack[i + 6],
                haystack[i + 7],
            ]);
            if swar_eq_mask(w, first_splat) != 0 {
                return true;
            }
            i += 8;
        }
        while i < hlen {
            if haystack[i] == first {
                return true;
            }
            i += 1;
        }
        return false;
    }

    let last = needle[nlen - 1];
    let last_offset = nlen - 1;
    let search_len = hlen - last_offset; // valid starting positions are `0..search_len`
    let mut i = 0usize;

    // SWAR scan 8 starting positions at a time on little-endian.
    while i + 8 <= search_len {
        let w_first = u64::from_le_bytes([
            haystack[i],
            haystack[i + 1],
            haystack[i + 2],
            haystack[i + 3],
            haystack[i + 4],
            haystack[i + 5],
            haystack[i + 6],
            haystack[i + 7],
        ]);
        let w_last = u64::from_le_bytes([
            haystack[i + last_offset],
            haystack[i + last_offset + 1],
            haystack[i + last_offset + 2],
            haystack[i + last_offset + 3],
            haystack[i + last_offset + 4],
            haystack[i + last_offset + 5],
            haystack[i + last_offset + 6],
            haystack[i + last_offset + 7],
        ]);
        let mut mask = swar_eq_mask(w_first, first_splat) & swar_eq_mask(w_last, swar_splat(last));
        if mask != 0 {
            if nlen == 2 {
                return true;
            }
            while mask != 0 {
                let lane = (mask.trailing_zeros() >> 3) as usize;
                let start = i + lane;
                if haystack[start + 1..start + last_offset] == needle[1..last_offset] {
                    return true;
                }
                mask &= mask - 1;
            }
        }
        i += 8;
    }

    while i < search_len {
        if haystack[i] == first
            && haystack[i + last_offset] == last
            && (nlen == 2 || haystack[i + 1..i + last_offset] == needle[1..last_offset])
        {
            return true;
        }
        i += 1;
    }
    false
}

#[inline]
fn extract_drive_prefix(path: &str) -> Option<&str> {
    let trimmed = path.trim();
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        Some(&trimmed[..2])
    } else {
        None
    }
}

/// Extracts canonical positive lowercase extension filters from tokens like `ext:rs`, `ext:jpg;png`,
/// `*.pdf`, `kind:code`, or category macros (`code:`, `pic:`, `doc:`, `zip:`, `exe:`, etc.)
/// using `ff-search`'s canonical extension tables so the CSR `ExtensionIndex` narrows candidates
/// with 100% parity.
fn extract_positive_extensions_canonical(raw_query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw_tok in tokenize_query(raw_query) {
        let token = raw_tok.text;
        if token.starts_with('-')
            || token.starts_with('!')
            || (!raw_tok.quoted && (token == "|" || token == "OR"))
        {
            continue;
        }
        if let Some(rest) = token.strip_prefix("*.") {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                out.push(rest.to_ascii_lowercase());
            }
            continue;
        }
        if let Some((k, v)) = token.split_once(':') {
            let norm_k = k.to_ascii_lowercase();
            if norm_k == "ext" {
                for ext in split_extensions(v) {
                    if ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                        out.push(ext.to_ascii_lowercase());
                    }
                }
            } else if norm_k == "kind" {
                if let Some(canonical) = normalize_kind_name(v)
                    && let Some(list) = kind_extensions_for(canonical)
                {
                    for &ext in list {
                        out.push(ext.to_owned());
                    }
                }
            } else if matches!(
                norm_k.as_str(),
                "video" | "pic" | "image" | "audio" | "doc" | "code" | "zip" | "archive" | "exe"
            ) && let Some(canonical) = normalize_kind_name(&norm_k)
                && let Some(list) = kind_extensions_for(canonical)
            {
                for &ext in list {
                    out.push(ext.to_owned());
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_indexstore::entry_record::EntryRecord;
    use ff_indexstore::identity::{FileId, VolumeKey, VolumeRowId};
    use ff_indexstore::projection::Projection;

    fn make_entry(frn: u64, parent: u64, name: &str, is_dir: bool, size: u64) -> EntryRecord {
        EntryRecord {
            id: FileId::from_ntfs(frn),
            parent_id: FileId::from_ntfs(parent),
            name: name.encode_utf16().collect(),
            size_bytes: size,
            allocated_size_bytes: size,
            allocated_size_known: true,
            creation_time: 100,
            last_modified_time: 200,
            last_access_time: 300,
            attributes: if is_dir { 0x10 } else { 0x20 },
        }
    }

    #[test]
    fn swar_find_subslice_bytes_matches_naive_across_lengths_and_alignments() {
        let hay_full = b"0123456789abcdefghijklmnopqrstuvwxyz_ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        for hlen in 0..=32 {
            let hay = &hay_full[..hlen];
            for nlen in 0..=12 {
                for start in 0..hay_full.len().saturating_sub(nlen) {
                    let needle = &hay_full[start..start + nlen];
                    let expected = if nlen == 0 {
                        true
                    } else {
                        hay.windows(nlen).any(|w| w == needle)
                    };
                    assert_eq!(
                        find_subslice_bytes(hay, needle),
                        expected,
                        "hlen={hlen} nlen={nlen} needle={:?}",
                        std::str::from_utf8(needle)
                    );
                }
            }
        }
    }

    #[test]
    fn compact_search_matches_literal_short_ext_and_folder_scope() {
        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        let key = VolumeKey::new([1u8; 16], 1);
        proj.upsert(vol, &make_entry(5, 5, "D:", true, 0));
        proj.upsert(vol, &make_entry(10, 5, "Repo", true, 0));
        proj.upsert(vol, &make_entry(20, 10, "Cargo.toml", false, 512));
        proj.upsert(vol, &make_entry(21, 10, "main.rs", false, 2048));
        proj.upsert(vol, &make_entry(22, 5, "notes.txt", false, 128));

        let idx = CompactSearchIndex::build_from_projection(
            &proj,
            &[(vol, key, "D:".to_owned(), true)],
            0,
            1,
        );

        let req = IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 50,
            query: "Cargo".encode_utf16().collect(),
            scope_path: Vec::new(),
        };
        let resp = search_compact_index(&idx, &req, "Cargo", "", &|| false).expect("resp");
        assert_eq!(resp.status, IndexedSearchStatus::Completed);
        assert_eq!(resp.candidates.len(), 1);
        assert_eq!(
            String::from_utf16_lossy(&resp.candidates[0].name),
            "Cargo.toml"
        );
        assert_eq!(
            String::from_utf16_lossy(&resp.candidates[0].folder),
            r"D:\Repo"
        );

        let req2 = IndexedSearchRequest {
            query: "rs".encode_utf16().collect(),
            ..req.clone()
        };
        let resp2 = search_compact_index(&idx, &req2, "rs", "", &|| false).expect("resp2");
        assert_eq!(resp2.candidates.len(), 1);
        assert_eq!(
            String::from_utf16_lossy(&resp2.candidates[0].name),
            "main.rs"
        );

        let req3 = IndexedSearchRequest {
            query: "*.toml".encode_utf16().collect(),
            ..req.clone()
        };
        let resp3 = search_compact_index(&idx, &req3, "*.toml", "", &|| false).expect("resp3");
        assert_eq!(resp3.candidates.len(), 1);
        assert_eq!(
            String::from_utf16_lossy(&resp3.candidates[0].name),
            "Cargo.toml"
        );

        let req4 = IndexedSearchRequest {
            scope: 1,
            query: "e".encode_utf16().collect(),
            scope_path: r"D:\Repo".encode_utf16().collect(),
            ..req
        };
        let resp4 = search_compact_index(&idx, &req4, "e", r"D:\Repo", &|| false).expect("resp4");
        assert!(resp4.candidates.is_empty());
    }

    #[test]
    fn byte_native_plan_matches_canonical_ff_search_and_parallel_pool_stress() {
        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        let key = VolumeKey::new([5u8; 16], 7);
        proj.upsert(vol, &make_entry(5, 5, "C:", true, 0));
        proj.upsert(vol, &make_entry(10, 5, "Work", true, 0));
        proj.upsert(vol, &make_entry(11, 10, "Sub", true, 0));

        // 12,000 entries to exercise parallel pool + worker cutoffs + DFS subtree slicing.
        for i in 0..12_000u64 {
            let parent = if i % 3 == 0 { 11 } else { 10 };
            let name = match i % 7 {
                0 => format!("file_{i:05}.rs"),
                1 => format!("report_{i:05}.pdf"),
                2 => format!("photo_{i:05}.png"),
                3 => format!("script_{i:05}.lua"), // NOT in ff-search kind:code!
                4 => format!("archive_{i:05}.zip"),
                5 => format!("café_doc_{i:05}.txt"),
                _ => format!("tool_{i:05}.exe"),
            };
            let size = if i % 10 == 0 { 20_000_000 } else { 512 };
            proj.upsert(vol, &make_entry(100 + i, parent, &name, false, size));
        }

        let idx = Arc::new(CompactSearchIndex::build_from_projection(
            &proj,
            &[(vol, key, "C:".to_owned(), true)],
            0,
            1,
        ));

        // Verify `kind:code` parity: `.lua` is excluded (matching ff-search CODE_EXTS), `.rs` included.
        let req_code = IndexedSearchRequest {
            request_id: 1,
            scope: 3,
            sort_field: 0,
            descending: false,
            max_results: 500,
            query: "kind:code".encode_utf16().collect(),
            scope_path: Vec::new(),
        };
        let resp_code =
            search_compact_index(&idx, &req_code, "kind:code", "", &|| false).expect("code");
        assert_eq!(resp_code.candidates.len(), 500);
        for c in &resp_code.candidates {
            let name = String::from_utf16_lossy(&c.name);
            assert!(name.ends_with(".rs"), "unexpected kind:code match: {name}");
        }

        // Verify regex + metadata + negation + glob + recursive folder scope + fuzzy + sort orders.
        let queries = [
            ("regex:^file_[0-9]+\\.rs$", 3u8, "", 0u8, false),
            ("size:>10mb -ext:zip", 3, "", 3, true),
            ("is:folder", 3, "", 0, false),
            ("file_*.rs", 1, r"C:\Work\Sub", 0, false),
            ("fuzzy:fl001rs", 3, "", 0, false),
            ("a", 3, "", 0, false),
            ("café", 3, "", 0, false),
            ("kind:image OR kind:archive", 3, "", 0, false),
        ];

        // Concurrent worker-pool stress across 8 threads simultaneously.
        std::thread::scope(|scope| {
            for t in 0..8usize {
                let idx_ref = Arc::clone(&idx);
                scope.spawn(move || {
                    for iter in 0..4 {
                        for &(q, sc, sp, sf, desc) in &queries {
                            let req = IndexedSearchRequest {
                                request_id: (t * 100 + iter) as u64,
                                scope: sc,
                                sort_field: sf,
                                descending: desc,
                                max_results: 200,
                                query: q.encode_utf16().collect(),
                                scope_path: sp.encode_utf16().collect(),
                            };
                            let resp =
                                search_compact_index(&idx_ref, &req, q, sp, &|| false).expect("ok");
                            assert_eq!(resp.status, IndexedSearchStatus::Completed);
                            assert!(!resp.candidates.is_empty(), "query={q} returned empty");
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn search_pool_spawn_failures_partial_and_zero_match_serial_reference() {
        // Test 3 failure modes: zero bg workers, first bg worker fails, middle bg worker fails.
        for fail_mode in ["all", "first", "middle"] {
            let pool = SearchWorkerPool::with_spawner(5, |worker_id, body| match fail_mode {
                "all" => Err(io::Error::other("simulated zero spawn")),
                "first" if worker_id == 1 => Err(io::Error::other("simulated first fail")),
                "middle" if worker_id == 2 => Err(io::Error::other("simulated middle fail")),
                _ => std::thread::Builder::new()
                    .name(format!("test-search-{fail_mode}-{worker_id}"))
                    .spawn(body),
            });
            let expected_workers = match fail_mode {
                "all" => 1,
                "first" | "middle" => 4,
                _ => unreachable!(),
            };
            assert_eq!(pool.worker_count(), expected_workers, "mode={fail_mode}");

            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let slots: Vec<AtomicUsize> = (0..6).map(|_| AtomicUsize::new(0)).collect();
                let res = pool.execute(
                    6,
                    || {
                        slots[0].fetch_add(1, Ordering::AcqRel);
                    },
                    &|w| {
                        slots[w].fetch_add(1, Ordering::AcqRel);
                    },
                );
                assert_eq!(res, Ok(()));
                let counts: Vec<usize> = slots.iter().map(|s| s.load(Ordering::Acquire)).collect();
                assert_eq!(counts, vec![1, 1, 1, 1, 1, 1], "mode={fail_mode}");
                let _ = tx.send(());
            });
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("watchdog: search pool hung on spawn failure");
            handle.join().expect("join");
        }
    }

    #[test]
    fn search_pool_worker_panic_and_caller_unwind_respect_reader_lifetimes() {
        use std::sync::Barrier;
        use std::time::Duration;

        let pool = Arc::new(SearchWorkerPool::with_spawner(4, |worker_id, body| {
            std::thread::Builder::new()
                .name(format!("test-search-panic-{worker_id}"))
                .spawn(body)
        }));
        assert_eq!(pool.worker_count(), 4);

        // 1. Worker panic fails cleanly without hanging and preserves pool capacity for next run.
        let res = pool.execute(4, || {}, &|w| {
            if w == 2 {
                panic!("injected partition panic");
            }
        });
        assert_eq!(res, Err(SearchExecutionError::WorkerPanicked));
        assert_eq!(pool.worker_count(), 4);

        // Next request succeeds completely on the recovered pool.
        let done = AtomicUsize::new(0);
        let next = pool.execute(
            4,
            || {
                done.fetch_add(1, Ordering::AcqRel);
            },
            &|_| {
                done.fetch_add(1, Ordering::AcqRel);
            },
        );
        assert_eq!(next, Ok(()));
        assert_eq!(done.load(Ordering::Acquire), 4);

        // 2. Caller unwind with a held background reader + Drop observer:
        //    the borrowed input MUST NOT drop until the held reader finishes!
        let reader_entered = Arc::new(Barrier::new(2));
        let reader_done = Arc::new(AtomicBool::new(false));
        let dropped_while_reading = Arc::new(AtomicBool::new(false));

        struct BorrowedObserver {
            value: usize,
            reader_done: Arc<AtomicBool>,
            dropped_while_reading: Arc<AtomicBool>,
        }
        impl Drop for BorrowedObserver {
            fn drop(&mut self) {
                if !self.reader_done.load(Ordering::Acquire) {
                    self.dropped_while_reading.store(true, Ordering::Release);
                }
            }
        }

        let pool_c = Arc::clone(&pool);
        let entered_c = Arc::clone(&reader_entered);
        let done_c = Arc::clone(&reader_done);
        let dwr_c = Arc::clone(&dropped_while_reading);
        let (tx, rx) = std::sync::mpsc::channel();
        let h = std::thread::spawn(move || {
            let unwind_res = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let borrowed = BorrowedObserver {
                    value: 42,
                    reader_done: Arc::clone(&done_c),
                    dropped_while_reading: Arc::clone(&dwr_c),
                };
                let _ = pool_c.execute(
                    2,
                    || {
                        entered_c.wait();
                        panic!("injected caller unwind");
                    },
                    &|_| {
                        entered_c.wait();
                        // Hold reader briefly while caller unwinds.
                        std::thread::sleep(Duration::from_millis(60));
                        assert_eq!(borrowed.value, 42);
                        done_c.store(true, Ordering::Release);
                    },
                );
            }));
            assert!(unwind_res.is_err());
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("watchdog: caller unwind hung");
        h.join().expect("join");
        assert!(reader_done.load(Ordering::Acquire));
        assert!(
            !dropped_while_reading.load(Ordering::Acquire),
            "borrowed stack input was dropped while background reader was still executing!"
        );

        // 3. Busy-pool fallback propagates worker panic and handles partial spawn failure.
        let _hold_lock = pool.dispatch_lock.lock();
        let fb_panic = pool.execute(3, || {}, &|w| {
            if w == 1 {
                panic!("fallback worker panic");
            }
        });
        assert_eq!(fb_panic, Err(SearchExecutionError::WorkerPanicked));

        let fb_slots: Vec<AtomicUsize> = (0..4).map(|_| AtomicUsize::new(0)).collect();
        let fb_partial = pool.execute_with_fallback_spawner(
            4,
            || {
                fb_slots[0].fetch_add(1, Ordering::AcqRel);
            },
            &|w| {
                fb_slots[w].fetch_add(1, Ordering::AcqRel);
            },
            |scope, w, bg| {
                if w == 1 {
                    Err(io::Error::other("simulated fallback spawn failure"))
                } else {
                    std::thread::Builder::new().spawn_scoped(scope, move || bg(w))
                }
            },
        );
        assert_eq!(fb_partial, Ok(()));
        let fb_counts: Vec<usize> = fb_slots.iter().map(|s| s.load(Ordering::Acquire)).collect();
        assert_eq!(fb_counts, vec![1, 1, 1, 1]);
    }
}
