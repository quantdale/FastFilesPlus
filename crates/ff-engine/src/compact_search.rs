//! Lock-free, multi-core UFFS-inspired search execution over [`CompactSearchIndex`].
//!
//! Executes filename, metadata (`size:`, `ondisk:`, `dm:`, `created:`, `is:`), extension
//! (`ext:`, `kind:`), glob, regex, and folder-scoped queries directly on `CompactRecord` and
//! UTF-8 byte arenas using a persistent worker pool, O(1) DFS `subtree_end` slicing,
//! SWAR substring scanning, and exact worker-local top-K cutoffs.

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::compact_exclusions::is_excluded;
use ff_indexstore::compact_index::{
    CompactRecord, CompactSearchIndex, ExtLookupRef, TrigramLookupRef, compute_needle_char_mask,
    folded_extension, intersect_sorted_gallop,
};
use ff_protocol::ui_protocol::{
    IndexedSearchCandidate, IndexedSearchRequest, IndexedSearchResponse, IndexedSearchStatus,
    K_MAX_INDEXED_SEARCH_RESULT_COUNT,
};
use ff_search::needle::compare_ordinal;
use ff_search::query::{
    Candidate, CandidateView, CompiledRegexFilter, DateFilter, FilterRegistry, Query, SizeFilter,
    eval_date_filter, eval_size_filter, fuzzy_subsequence_matches_bytes, kind_extensions_for,
    normalize_kind_name, parse_date_filter_value, parse_query, parse_size_filter_value,
    split_extensions,
};
use ff_search::search::{
    MatchTier, SearchScope, SortField, classify_match_view, folder_noise_penalty,
    is_in_or_under_scope,
};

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

const K_CANCEL_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(1);

struct DispatchGuard<'a> {
    shared: &'a PoolShared,
    _lock: parking_lot::MutexGuard<'a, ()>,
    finished: bool,
}

impl<'a> DispatchGuard<'a> {
    fn wait_and_finish(
        mut self,
        serial_bg_fn: &mut dyn FnMut(usize),
        poll_cancel: &mut dyn FnMut(),
    ) -> Result<(), SearchExecutionError> {
        poll_cancel();
        // Brief spin avoids kernel sleep overhead on fast 0.2–2 ms queries.
        for spin in 0..256u32 {
            if self.shared.pending_fast.load(Ordering::Acquire) == 0 {
                break;
            }
            if (spin & 31) == 31 {
                poll_cancel();
            }
            std::hint::spin_loop();
        }
        poll_cancel();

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
                    poll_cancel();
                    serial_bg_fn(task_idx);
                    guard = self
                        .shared
                        .job
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    continue;
                }
                let (next_guard, _) = self
                    .shared
                    .done_cvar
                    .wait_timeout(guard, K_CANCEL_WAIT_POLL_INTERVAL)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(next_guard);
                // Poll external cancellation source outside `self.shared.job` lock.
                poll_cancel();
                guard = self
                    .shared
                    .job
                    .lock()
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

struct ScopeWorkerDoneGuard<'a> {
    lock: &'a Mutex<usize>,
    cvar: &'a Condvar,
}

impl Drop for ScopeWorkerDoneGuard<'_> {
    fn drop(&mut self) {
        let mut rem = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *rem = rem.saturating_sub(1);
        if *rem == 0 {
            self.cvar.notify_all();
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
    #[cfg(test)]
    fn execute(
        &self,
        num_tasks: usize,
        caller_fn: impl FnOnce(),
        bg_fn: &(dyn Fn(usize) + Sync),
    ) -> Result<(), SearchExecutionError> {
        let mut serial_bg = |w| bg_fn(w);
        let mut no_poll = || {};
        self.execute_with_cancel_polling(num_tasks, caller_fn, bg_fn, &mut serial_bg, &mut no_poll)
    }

    fn execute_with_cancel_polling(
        &self,
        num_tasks: usize,
        caller_fn: impl FnOnce(),
        bg_fn: &(dyn Fn(usize) + Sync),
        serial_bg_fn: &mut dyn FnMut(usize),
        poll_cancel: &mut dyn FnMut(),
    ) -> Result<(), SearchExecutionError> {
        self.execute_with_fallback_spawner_and_cancel_polling(
            num_tasks,
            caller_fn,
            bg_fn,
            serial_bg_fn,
            poll_cancel,
            |scope, w, bg| {
                std::thread::Builder::new()
                    .name(format!("ff-search-fb{w}"))
                    .spawn_scoped(scope, move || bg(w))
            },
        )
    }

    #[cfg(test)]
    fn execute_with_fallback_spawner<S>(
        &self,
        num_tasks: usize,
        caller_fn: impl FnOnce(),
        bg_fn: &(dyn Fn(usize) + Sync),
        fallback_spawner: S,
    ) -> Result<(), SearchExecutionError>
    where
        S: for<'s, 'env> FnMut(
            &'s std::thread::Scope<'s, 'env>,
            usize,
            &'env (dyn Fn(usize) + Sync + 'env),
        ) -> io::Result<std::thread::ScopedJoinHandle<'s, ()>>,
    {
        let mut serial_bg = |w| bg_fn(w);
        let mut no_poll = || {};
        self.execute_with_fallback_spawner_and_cancel_polling(
            num_tasks,
            caller_fn,
            bg_fn,
            &mut serial_bg,
            &mut no_poll,
            fallback_spawner,
        )
    }

    fn execute_with_fallback_spawner_and_cancel_polling<S>(
        &self,
        num_tasks: usize,
        caller_fn: impl FnOnce(),
        bg_fn: &(dyn Fn(usize) + Sync),
        serial_bg_fn: &mut dyn FnMut(usize),
        poll_cancel: &mut dyn FnMut(),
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
                    poll_cancel();
                    serial_bg_fn(t);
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

            return scope_guard.wait_and_finish(serial_bg_fn, poll_cancel);
        }

        // Concurrent caller fallback: bounded `std::thread::scope` with serial fallback on
        // oversubscription or individual spawn failure, caller cancel polling while waiting,
        // and strict join error propagation.
        let live_cap = self.worker_count();
        let Some(_ticket) = self.try_acquire_fallback_ticket() else {
            caller_fn();
            for t in 1..num_tasks {
                poll_cancel();
                serial_bg_fn(t);
            }
            return Ok(());
        };
        if live_cap <= 1 {
            caller_fn();
            for t in 1..num_tasks {
                poll_cancel();
                serial_bg_fn(t);
            }
            return Ok(());
        }

        let active_tasks = num_tasks.min(live_cap);
        let mut any_panicked = false;
        let remaining_lock = Mutex::new(0usize);
        let remaining_cvar = Condvar::new();
        let tracked_bg = |w: usize| {
            let _done = ScopeWorkerDoneGuard {
                lock: &remaining_lock,
                cvar: &remaining_cvar,
            };
            bg_fn(w);
        };
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(active_tasks - 1);
            let mut serial_tasks = Vec::new();
            for w in 1..active_tasks {
                {
                    let mut rem = remaining_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *rem += 1;
                }
                match fallback_spawner(scope, w, &tracked_bg) {
                    Ok(h) => handles.push(h),
                    Err(_) => {
                        let mut rem = remaining_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *rem = rem.saturating_sub(1);
                        serial_tasks.push(w);
                    }
                }
            }
            for w in active_tasks..num_tasks {
                serial_tasks.push(w);
            }
            caller_fn();
            for w in serial_tasks {
                poll_cancel();
                serial_bg_fn(w);
            }
            // Poll cancellation while waiting for scoped fallback workers before joining.
            loop {
                poll_cancel();
                let rem = remaining_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *rem == 0 {
                    break;
                }
                let _ = remaining_cvar
                    .wait_timeout(rem, K_CANCEL_WAIT_POLL_INTERVAL)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    require_hidden: Option<bool>,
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

    fn set_require_hidden(&mut self, want_hidden: bool) {
        match self.require_hidden {
            None => self.require_hidden = Some(want_hidden),
            Some(prev) if prev != want_hidden => self.impossible = true,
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
            require_hidden: None,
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
                        "hidden" => plan.set_require_hidden(!negated),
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
            && plan.require_hidden.is_none()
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
        if let Some(want_hidden) = self.require_hidden
            && rec.is_hidden() != want_hidden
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
    folded_extension(folded).is_some_and(|tail| exts_lower.iter().any(|ext| tail == ext.as_slice()))
}

// --- Hit scoring, lazy parent folder cache, top-K cutoff, and canonical comparison ---

#[derive(Clone, Copy)]
struct ScoredHit {
    rec_idx: u32,
    tier: u8,
    name_is_ascii: bool,
    alloc_known: bool,
    folder_is_ascii: bool,
    folder_noise: u8,
    out_of_scope: u8,
    name_utf16_len: u32,
    folder_utf16_len: u32,
    /// Uppercase-folded first up-to-8 ASCII bytes of filename (matches Win32 `CompareStringOrdinal`).
    name_upper_u64: u64,
    /// Uppercase-folded first up-to-8 ASCII bytes of folder path (populated for `SortField::Path`).
    folder_upper_u64: u64,
    /// Primary numeric sort field value (`Size`, `Modified`, `Created`, `AllocatedSize`).
    sort_u64: u64,
}

/// Packs the first up-to-8 bytes of an ASCII string folded to UPPERCASE in big-endian order
/// (zero-padded on the right). Matches Win32 `CompareStringOrdinal(..., TRUE)` on pure-ASCII
/// strings (where `'A'..='Z'` (`0x41..=0x5A`) sorts before `'_'` (`0x5F`)).
#[inline(always)]
fn ascii_upper_prefix_u64(bytes: &[u8]) -> u64 {
    let len = bytes.len().min(8);
    let mut buf = [0u8; 8];
    let mut i = 0usize;
    while i < len {
        buf[i] = bytes[i].to_ascii_uppercase();
        i += 1;
    }
    u64::from_be_bytes(buf)
}

#[inline(always)]
fn utf16_len_str(s: &str) -> u32 {
    if s.is_ascii() {
        s.len() as u32
    } else {
        s.encode_utf16().count() as u32
    }
}

#[inline(always)]
const fn parent_cache_key(rec: &CompactRecord) -> u64 {
    ((rec.volume_idx as u64) << 32) | (rec.parent_idx as u64)
}

#[derive(Clone, Copy)]
struct FastParentMetrics {
    folder_noise: u8,
    out_of_scope: u8,
    folder_utf16_len: u32,
    ends_with_slash: bool,
}

struct ParentFolderMeta {
    folder: String,
    folder_upper_u64: u64,
    folder_is_ascii: bool,
    noise_penalty: u8,
    out_of_scope: u8,
    folder_utf16_len: u32,
}

#[inline]
fn is_noisy_dir_segment_folded(index: &CompactSearchIndex, dir_rec: &CompactRecord) -> bool {
    let seg = index.name_folded_bytes_at(dir_rec);
    if matches!(seg, b"winsxs" | b"node_modules" | b".git" | b"$recycle.bin") {
        return true;
    }
    if seg == b"temp"
        && let Some(parent) = index.records.get(dir_rec.parent_idx as usize)
        && !parent.is_volume_root()
        && index.name_folded_bytes_at(parent) == b"local"
        && let Some(grand) = index.records.get(parent.parent_idx as usize)
        && !grand.is_volume_root()
        && index.name_folded_bytes_at(grand) == b"appdata"
    {
        return true;
    }
    false
}

/// Per-worker / per-merge lazy folder metadata cache keyed by `(volume_idx, parent_idx)` with a
/// 1-entry MRU slot exploiting `CompactSearchIndex`'s DFS pre-order layout (contiguous siblings),
/// plus zero-String-allocation incremental folder metrics for `SortField::Relevance`.
struct ParentFolderMetaCache {
    dir_cache: HashMap<u32, String>,
    parents: HashMap<u64, ParentFolderMeta>,
    fast_metrics: HashMap<u64, FastParentMetrics>,
    last_fast_key: u64,
    last_fast: FastParentMetrics,
    last_path_key: u64,
    last_path_is_ascii: bool,
    last_path_upper_u64: u64,
}

impl ParentFolderMetaCache {
    fn with_capacity(cap: usize) -> Self {
        Self {
            dir_cache: HashMap::with_capacity(cap),
            parents: HashMap::with_capacity(cap),
            fast_metrics: HashMap::with_capacity(cap),
            last_fast_key: u64::MAX,
            last_fast: FastParentMetrics {
                folder_noise: 0,
                out_of_scope: 0,
                folder_utf16_len: 0,
                ends_with_slash: false,
            },
            last_path_key: u64::MAX,
            last_path_is_ascii: false,
            last_path_upper_u64: 0,
        }
    }

    /// Computes `(folder_noise, out_of_scope, folder_utf16_len)` for `rec`'s parent directory
    /// with O(1) DFS-sibling MRU hit and ZERO `String` allocation when `scope_path` is empty.
    #[inline]
    fn get_fast_metrics(
        &mut self,
        index: &CompactSearchIndex,
        rec_idx: u32,
        rec: &CompactRecord,
        scope_path: &str,
    ) -> FastParentMetrics {
        let key = parent_cache_key(rec);
        if key == self.last_fast_key {
            return self.last_fast;
        }
        if let Some(&cached) = self.fast_metrics.get(&key) {
            self.last_fast_key = key;
            self.last_fast = cached;
            return cached;
        }
        let metrics = if !scope_path.is_empty() {
            let meta = self.get_or_insert(index, rec_idx, rec, scope_path);
            FastParentMetrics {
                folder_noise: meta.noise_penalty,
                out_of_scope: meta.out_of_scope,
                folder_utf16_len: meta.folder_utf16_len,
                ends_with_slash: false,
            }
        } else {
            self.compute_fast_metrics_no_scope(index, rec.volume_idx, rec.parent_idx)
        };
        self.fast_metrics.insert(key, metrics);
        self.last_fast_key = key;
        self.last_fast = metrics;
        metrics
    }

    fn compute_fast_metrics_no_scope(
        &mut self,
        index: &CompactSearchIndex,
        volume_idx: u16,
        dir_idx: u32,
    ) -> FastParentMetrics {
        let root_metrics = |vol_idx: u16| -> FastParentMetrics {
            let prefix = index
                .volumes
                .get(vol_idx as usize)
                .map(|v| v.prefix.as_str())
                .unwrap_or("");
            let len = if prefix.is_empty() {
                0
            } else {
                utf16_len_str(prefix) + 1 // `prefix + "\\"`
            };
            FastParentMetrics {
                folder_noise: 0,
                out_of_scope: 0,
                folder_utf16_len: len,
                ends_with_slash: len > 0,
            }
        };

        if dir_idx == u32::MAX {
            return root_metrics(volume_idx);
        }

        let mut chain: [u32; 64] = [0; 64];
        let mut chain_len = 0usize;
        let mut overflow: Vec<u32> = Vec::new();
        let mut cur = dir_idx;
        let mut base = root_metrics(volume_idx);
        let mut steps = 0usize;

        while cur != u32::MAX && steps < 512 {
            let key = ((volume_idx as u64) << 32) | (cur as u64);
            if let Some(&cached) = self.fast_metrics.get(&key) {
                base = cached;
                break;
            }
            let Some(rec) = index.records.get(cur as usize) else {
                break;
            };
            if rec.is_volume_root() || rec.parent_idx == cur || rec.parent_idx == u32::MAX {
                base = root_metrics(rec.volume_idx);
                self.fast_metrics.insert(key, base);
                break;
            }
            if chain_len < chain.len() {
                chain[chain_len] = cur;
                chain_len += 1;
            } else {
                overflow.push(cur);
            }
            cur = rec.parent_idx;
            steps += 1;
        }

        let mut acc = base;
        for &node_idx in overflow.iter().rev() {
            let rec = &index.records[node_idx as usize];
            let seg_len = if rec.name_is_ascii() {
                rec.name_len as u32
            } else {
                utf16_len_str(index.name_utf8_at(rec))
            };
            let slash = u32::from(!acc.ends_with_slash && acc.folder_utf16_len > 0);
            acc = FastParentMetrics {
                folder_noise: acc.folder_noise | u8::from(is_noisy_dir_segment_folded(index, rec)),
                out_of_scope: 0,
                folder_utf16_len: acc.folder_utf16_len + slash + seg_len,
                ends_with_slash: false,
            };
            let key = ((volume_idx as u64) << 32) | (node_idx as u64);
            self.fast_metrics.insert(key, acc);
        }
        for i in (0..chain_len).rev() {
            let node_idx = chain[i];
            let rec = &index.records[node_idx as usize];
            let seg_len = if rec.name_is_ascii() {
                rec.name_len as u32
            } else {
                utf16_len_str(index.name_utf8_at(rec))
            };
            let slash = u32::from(!acc.ends_with_slash && acc.folder_utf16_len > 0);
            acc = FastParentMetrics {
                folder_noise: acc.folder_noise | u8::from(is_noisy_dir_segment_folded(index, rec)),
                out_of_scope: 0,
                folder_utf16_len: acc.folder_utf16_len + slash + seg_len,
                ends_with_slash: false,
            };
            let key = ((volume_idx as u64) << 32) | (node_idx as u64);
            self.fast_metrics.insert(key, acc);
        }
        acc
    }

    #[inline]
    fn get_path_prefix(
        &mut self,
        index: &CompactSearchIndex,
        rec_idx: u32,
        rec: &CompactRecord,
        scope_path: &str,
    ) -> (bool, u64) {
        let key = parent_cache_key(rec);
        if key == self.last_path_key {
            return (self.last_path_is_ascii, self.last_path_upper_u64);
        }
        let meta = self.get_or_insert(index, rec_idx, rec, scope_path);
        let res = (meta.folder_is_ascii, meta.folder_upper_u64);
        self.last_path_key = key;
        self.last_path_is_ascii = res.0;
        self.last_path_upper_u64 = res.1;
        res
    }

    fn get_or_insert(
        &mut self,
        index: &CompactSearchIndex,
        rec_idx: u32,
        rec: &CompactRecord,
        scope_path: &str,
    ) -> &ParentFolderMeta {
        let key = parent_cache_key(rec);
        self.parents.entry(key).or_insert_with(|| {
            let folder = index.resolve_folder_cached(rec_idx, &mut self.dir_cache);
            let folder_is_ascii = folder.is_ascii();
            let folder_upper_u64 = if folder_is_ascii {
                ascii_upper_prefix_u64(folder.as_bytes())
            } else {
                0
            };
            let noise_penalty = folder_noise_penalty(&folder) as u8;
            let out_of_scope = if scope_path.is_empty() {
                0
            } else {
                u8::from(!is_in_or_under_scope(&folder, scope_path))
            };
            let folder_utf16_len = utf16_len_str(&folder);
            ParentFolderMeta {
                folder,
                folder_upper_u64,
                folder_is_ascii,
                noise_penalty,
                out_of_scope,
                folder_utf16_len,
            }
        })
    }

    fn folder_str(
        &mut self,
        index: &CompactSearchIndex,
        rec_idx: u32,
        rec: &CompactRecord,
        scope_path: &str,
    ) -> &str {
        &self.get_or_insert(index, rec_idx, rec, scope_path).folder
    }
}

#[derive(Clone, Copy)]
struct PreFolderScore {
    tier: u8,
    name_is_ascii: bool,
    alloc_known: bool,
    name_utf16_len: u32,
    name_upper_u64: u64,
    sort_u64: u64,
}

#[derive(Clone, Copy)]
struct WorkerCutoff {
    active: bool,
    worst_tier: u8,
    worst_folder_noise: u8,
    worst_out_of_scope: u8,
    worst_name_utf16_len: u32,
    worst_folder_utf16_len: u32,
    worst_name_is_ascii: bool,
    worst_name_upper_u64: u64,
    worst_folder_is_ascii: bool,
    worst_folder_upper_u64: u64,
    worst_sort_u64: u64,
    worst_alloc_known: bool,
}

impl WorkerCutoff {
    const fn inactive() -> Self {
        Self {
            active: false,
            worst_tier: u8::MAX,
            worst_folder_noise: u8::MAX,
            worst_out_of_scope: u8::MAX,
            worst_name_utf16_len: u32::MAX,
            worst_folder_utf16_len: u32::MAX,
            worst_name_is_ascii: false,
            worst_name_upper_u64: u64::MAX,
            worst_folder_is_ascii: false,
            worst_folder_upper_u64: u64::MAX,
            worst_sort_u64: u64::MAX,
            worst_alloc_known: false,
        }
    }

    #[inline]
    fn update(&mut self, worst: ScoredHit) {
        self.active = true;
        self.worst_tier = worst.tier;
        self.worst_folder_noise = worst.folder_noise;
        self.worst_out_of_scope = worst.out_of_scope;
        self.worst_name_utf16_len = worst.name_utf16_len;
        self.worst_folder_utf16_len = worst.folder_utf16_len;
        self.worst_name_is_ascii = worst.name_is_ascii;
        self.worst_name_upper_u64 = worst.name_upper_u64;
        self.worst_folder_is_ascii = worst.folder_is_ascii;
        self.worst_folder_upper_u64 = worst.folder_upper_u64;
        self.worst_sort_u64 = worst.sort_u64;
        self.worst_alloc_known = worst.alloc_known;
    }

    /// Pre-name rejection using ONLY `CompactRecord` numeric sort fields (before touching names).
    /// Guaranteed never to reject a hit that could beat or tie `worst` on primary sort key.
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
            SortField::Size | SortField::Modified | SortField::Created => {
                let s = sort_key_u64(rec, sort_field);
                if descending {
                    s < self.worst_sort_u64
                } else {
                    s > self.worst_sort_u64
                }
            }
            SortField::AllocatedSize => {
                if !self.worst_alloc_known {
                    return false;
                }
                if !rec.allocated_known() {
                    // Known allocation ALWAYS beats unknown in both ascending and descending order.
                    return true;
                }
                let s = rec.allocated_size_bytes;
                if descending {
                    s < self.worst_sort_u64
                } else {
                    s > self.worst_sort_u64
                }
            }
            SortField::Relevance | SortField::Name | SortField::Path => false,
        }
    }

    /// Sound pre-folder rejection for `Relevance`, `Name`, and numeric tie-breakers.
    #[inline(always)]
    fn rejects_before_folder(
        &self,
        score: PreFolderScore,
        sort_field: SortField,
        descending: bool,
    ) -> bool {
        if !self.active {
            return false;
        }
        match sort_field {
            SortField::Relevance => {
                if !descending {
                    score.tier > self.worst_tier
                        || (score.tier == self.worst_tier
                            && self.worst_folder_noise == 0
                            && score.name_utf16_len > self.worst_name_utf16_len)
                } else {
                    score.tier < self.worst_tier
                        || (score.tier == self.worst_tier
                            && self.worst_folder_noise >= 1
                            && score.name_utf16_len < self.worst_name_utf16_len)
                }
            }
            SortField::Name => {
                if !self.worst_name_is_ascii || !score.name_is_ascii {
                    return false;
                }
                if descending {
                    score.name_upper_u64 < self.worst_name_upper_u64
                } else {
                    score.name_upper_u64 > self.worst_name_upper_u64
                }
            }
            SortField::Path => false,
            SortField::Size | SortField::Modified | SortField::Created => {
                let primary_cmp = score.sort_u64.cmp(&self.worst_sort_u64);
                let directed = if descending {
                    primary_cmp.reverse()
                } else {
                    primary_cmp
                };
                match directed {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Equal => {
                        self.worst_name_is_ascii
                            && score.name_is_ascii
                            && score.name_upper_u64 > self.worst_name_upper_u64
                    }
                    std::cmp::Ordering::Less => false,
                }
            }
            SortField::AllocatedSize => {
                if score.alloc_known != self.worst_alloc_known {
                    return !score.alloc_known;
                }
                if score.alloc_known {
                    let primary_cmp = score.sort_u64.cmp(&self.worst_sort_u64);
                    let directed = if descending {
                        primary_cmp.reverse()
                    } else {
                        primary_cmp
                    };
                    match directed {
                        std::cmp::Ordering::Greater => return true,
                        std::cmp::Ordering::Less => return false,
                        std::cmp::Ordering::Equal => {}
                    }
                }
                self.worst_name_is_ascii
                    && score.name_is_ascii
                    && score.name_upper_u64 > self.worst_name_upper_u64
            }
        }
    }

    /// Sound post-folder rejection for `Relevance` and `Path` once `ParentFolderMeta` is cached.
    #[inline(always)]
    fn rejects_after_folder(
        &self,
        hit: &ScoredHit,
        sort_field: SortField,
        descending: bool,
    ) -> bool {
        if !self.active {
            return false;
        }
        match sort_field {
            SortField::Relevance => {
                let primary = hit
                    .tier
                    .cmp(&self.worst_tier)
                    .then_with(|| hit.folder_noise.cmp(&self.worst_folder_noise))
                    .then_with(|| hit.name_utf16_len.cmp(&self.worst_name_utf16_len))
                    .then_with(|| hit.out_of_scope.cmp(&self.worst_out_of_scope))
                    .then_with(|| hit.folder_utf16_len.cmp(&self.worst_folder_utf16_len));
                let directed = if descending {
                    primary.reverse()
                } else {
                    primary
                };
                match directed {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Equal => {
                        self.worst_name_is_ascii
                            && hit.name_is_ascii
                            && hit.name_upper_u64 > self.worst_name_upper_u64
                    }
                    std::cmp::Ordering::Less => false,
                }
            }
            SortField::Path => {
                if !self.worst_folder_is_ascii || !hit.folder_is_ascii {
                    return false;
                }
                if descending {
                    hit.folder_upper_u64 < self.worst_folder_upper_u64
                } else {
                    hit.folder_upper_u64 > self.worst_folder_upper_u64
                }
            }
            _ => false,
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
    search_compact_index_inner(
        index,
        request,
        query_str,
        scope_path_str,
        &[],
        is_cancelled,
        None,
    )
}

/// Searches `index` as if the records in `excluded` (ascending, disjoint) were not in it.
pub(crate) fn search_included_entries(
    index: &CompactSearchIndex,
    request: &IndexedSearchRequest,
    query_str: &str,
    scope_path_str: &str,
    excluded: &[Range<u32>],
    is_cancelled: &dyn Fn() -> bool,
) -> Option<IndexedSearchResponse> {
    search_compact_index_inner(
        index,
        request,
        query_str,
        scope_path_str,
        excluded,
        is_cancelled,
        None,
    )
}

/// Variant of [`search_compact_index`] accepting a `Sync` cancellation predicate so every
/// partition worker observes external cancellation directly at bounded checkpoints without
/// waiting for caller-thread polling intervals.
pub fn search_compact_index_sync(
    index: &CompactSearchIndex,
    request: &IndexedSearchRequest,
    query_str: &str,
    scope_path_str: &str,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<IndexedSearchResponse> {
    search_compact_index_inner(
        index,
        request,
        query_str,
        scope_path_str,
        &[],
        is_cancelled,
        Some(is_cancelled),
    )
}

fn search_compact_index_inner(
    index: &CompactSearchIndex,
    request: &IndexedSearchRequest,
    query_str: &str,
    scope_path_str: &str,
    excluded: &[Range<u32>],
    is_cancelled: &dyn Fn() -> bool,
    sync_cancelled: Option<&(dyn Fn() -> bool + Sync)>,
) -> Option<IndexedSearchResponse> {
    let found = search_compact_hits(
        index,
        request,
        query_str,
        scope_path_str,
        excluded,
        is_cancelled,
        sync_cancelled,
        0,
        |hit| {
            Some(IndexedSearchCandidate {
                name: hit.name.encode_utf16().collect(),
                folder: hit.folder.encode_utf16().collect(),
                size_bytes: hit.rec.size_bytes,
                modified_time: hit.rec.modified_time,
                is_directory: hit.rec.is_dir(),
                created_time: hit.rec.created_time,
                volume_id: hit.volume_id,
                id: hit.rec.frn_low,
                parent_id: hit.parent_id,
                persistent_indexed: true,
                allocated_size_bytes: hit.rec.allocated_size_bytes,
                allocated_size_known: hit.rec.allocated_known(),
            })
        },
    )?;
    Some(IndexedSearchResponse {
        request_id: request.request_id,
        status: if found.cancelled {
            IndexedSearchStatus::Cancelled
        } else {
            IndexedSearchStatus::Completed
        },
        truncated: found.truncated,
        candidates: found.candidates,
    })
}

/// Searches `index` as if the records in `hidden` (ascending) and in the `excluded` ranges were
/// not in it.
#[allow(clippy::too_many_arguments)]
///
/// The best `max_results` of the remaining hits are always included. More may be, so the caller
/// has to cut the list again. When `truncated` is not set, every remaining hit is included.
pub(crate) fn search_unchanged_entries(
    index: &CompactSearchIndex,
    request: &IndexedSearchRequest,
    query_str: &str,
    scope_path_str: &str,
    hidden: &[u32],
    excluded: &[Range<u32>],
    is_cancelled: &dyn Fn() -> bool,
) -> Option<CompactHits<Candidate>> {
    // At most `hidden.len()` of the best `max_results + hidden.len()` hits are dropped below.
    search_compact_hits(
        index,
        request,
        query_str,
        scope_path_str,
        excluded,
        is_cancelled,
        None,
        hidden.len(),
        |hit| {
            if hidden.binary_search(&hit.rec_idx).is_ok() || hit.name.is_empty() {
                return None;
            }
            Some(Candidate {
                name: hit.name.to_owned(),
                folder: if hit.rec.is_volume_root() {
                    String::new()
                } else {
                    hit.folder.to_owned()
                },
                size_bytes: hit.rec.size_bytes,
                modified_time: hit.rec.modified_time,
                is_directory: hit.rec.is_dir(),
                created_time: hit.rec.created_time,
                volume_id: hit.volume_id,
                id: hit.rec.frn_low,
                parent_id: hit.parent_id,
                persistent_indexed: true,
                allocated_size_bytes: hit.rec.allocated_size_bytes,
                allocated_size_known: hit.rec.allocated_known(),
                is_hidden: hit.rec.is_hidden(),
            })
        },
    )
}

pub(crate) struct CompactHits<T> {
    pub(crate) candidates: Vec<T>,
    pub(crate) truncated: bool,
    pub(crate) cancelled: bool,
}

impl<T> CompactHits<T> {
    const fn empty(cancelled: bool) -> Self {
        Self {
            candidates: Vec::new(),
            truncated: false,
            cancelled,
        }
    }
}

struct CompactHit<'a> {
    rec_idx: u32,
    rec: &'a CompactRecord,
    volume_id: i64,
    name: &'a str,
    folder: &'a str,
    parent_id: u64,
}

/// Finds the best `max_results + extra_results` hits and returns, in order, what `materialize`
/// makes of them.
#[allow(clippy::too_many_arguments)]
fn search_compact_hits<T>(
    index: &CompactSearchIndex,
    request: &IndexedSearchRequest,
    query_str: &str,
    scope_path_str: &str,
    excluded: &[Range<u32>],
    is_cancelled: &dyn Fn() -> bool,
    sync_cancelled: Option<&(dyn Fn() -> bool + Sync)>,
    extra_results: usize,
    mut materialize: impl FnMut(CompactHit<'_>) -> Option<T>,
) -> Option<CompactHits<T>> {
    if index.is_empty() {
        return None;
    }

    let scope = SearchScope::from_u8(request.scope).unwrap_or(SearchScope::AllIndexedLocations);
    let sort_field = SortField::from_u8(request.sort_field).unwrap_or(SortField::Relevance);
    let max_results = (request.max_results as usize)
        .clamp(1, K_MAX_INDEXED_SEARCH_RESULT_COUNT as usize)
        + extra_results;

    // Determine allowed volume bitmask (supports up to 64 volumes in O(1) bit test).
    let mut vol_mask = 0u64;
    let scope_drive = extract_drive_prefix(scope_path_str);
    for (vi, vol) in index.volumes.iter().enumerate() {
        if !vol.available || vol.prefix.is_empty() {
            continue;
        }
        if scope == SearchScope::AllIndexedLocations
            || scope_drive.is_some_and(|d| vol.prefix.eq_ignore_ascii_case(d))
        {
            if vi >= 64 {
                // The mask cannot name this volume, so the read plane has to search it.
                return None;
            }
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
        return Some(CompactHits::empty(false));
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
        return Some(CompactHits::empty(true));
    }

    let primary_term: String = match &plan {
        Some(p) => String::from_utf8_lossy(&p.primary_lower_bytes).into_owned(),
        None => parsed_if_no_plan.expect("parsed").primary_term.clone(),
    };
    let primary_lower_bytes: Vec<u8> = match &plan {
        Some(p) => p.primary_lower_bytes.clone(),
        None => {
            if primary_term.is_ascii() {
                primary_term
                    .bytes()
                    .map(|b| b.to_ascii_lowercase())
                    .collect()
            } else {
                Vec::new()
            }
        }
    };

    let eval_ctx = EvalContext {
        index,
        query_str,
        scope_path_str,
        excluded,
        lazy_parsed: &lazy_parsed,
        plan: plan.as_ref(),
        primary_term: &primary_term,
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
        CandidateSource::Slice(slice) => evaluate_partitioned(
            SearchWorkerPool::global(),
            &eval_ctx,
            EvalInput::Slice(slice),
            is_cancelled,
            sync_cancelled,
            None,
        )
        .ok()?,
        CandidateSource::Owned(vec) => evaluate_partitioned(
            SearchWorkerPool::global(),
            &eval_ctx,
            EvalInput::Slice(&vec),
            is_cancelled,
            sync_cancelled,
            None,
        )
        .ok()?,
        CandidateSource::Range(start, end) => evaluate_partitioned(
            SearchWorkerPool::global(),
            &eval_ctx,
            EvalInput::Range(start, end),
            is_cancelled,
            sync_cancelled,
            None,
        )
        .ok()?,
    };

    if is_cancelled() {
        return Some(CompactHits::empty(true));
    }

    let total_truncated = truncated || hits.len() > max_results;

    // Sort/select top `max_results` using canonical `ff_search::result_cmp` semantics,
    // lazily populating & reusing `ParentFolderMetaCache` for final materialization.
    let mut folder_cache = ParentFolderMetaCache::with_capacity(hits.len().min(256));
    if hits.len() > max_results {
        hits.select_nth_unstable_by(max_results, |a, b| {
            compare_hits(
                index,
                a,
                b,
                sort_field,
                request.descending,
                scope_path_str,
                &mut folder_cache,
            )
        });
        hits.truncate(max_results);
    }
    hits.sort_unstable_by(|a, b| {
        compare_hits(
            index,
            a,
            b,
            sort_field,
            request.descending,
            scope_path_str,
            &mut folder_cache,
        )
    });

    // Materialize final <= max_results survivors reusing the cached folder paths.
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        let rec = &index.records[hit.rec_idx as usize];
        let vol = &index.volumes[rec.volume_idx as usize];
        let name_str = index.name_utf8_at(rec);
        let folder_str = folder_cache.folder_str(index, hit.rec_idx, rec, scope_path_str);
        let parent_frn = if rec.parent_idx != u32::MAX {
            index
                .records
                .get(rec.parent_idx as usize)
                .map_or(0, |p| p.frn_low)
        } else {
            rec.frn_low
        };
        out.extend(materialize(CompactHit {
            rec_idx: hit.rec_idx,
            rec,
            volume_id: vol.row_id.0,
            name: name_str,
            folder: folder_str,
            parent_id: parent_frn,
        }));
    }

    Some(CompactHits {
        candidates: out,
        truncated: total_truncated,
        cancelled: false,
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
        index.records_with_extensions(&refs, K_MAX_EXT_CANDIDATES)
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
    excluded: &'a [Range<u32>],
    query_str: &'a str,
    scope_path_str: &'a str,
    lazy_parsed: &'a OnceLock<Query>,
    plan: Option<&'a CompactQueryPlan>,
    primary_term: &'a str,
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

#[derive(Clone, Copy)]
enum EvalInput<'a> {
    Slice(&'a [u32]),
    Range(usize, usize),
}

impl<'a> EvalInput<'a> {
    #[inline]
    fn len(self) -> usize {
        match self {
            Self::Slice(s) => s.len(),
            Self::Range(start, end) => end.saturating_sub(start),
        }
    }

    #[inline]
    fn subslice(self, offset: usize, end: usize) -> Self {
        match self {
            Self::Slice(s) => Self::Slice(&s[offset..end]),
            Self::Range(start, _) => Self::Range(start + offset, start + end),
        }
    }
}

/// Shared evaluation core used identically by serial and parallel worker partitions across both
/// posting slices and contiguous record ranges.
fn eval_partition(
    ctx: &EvalContext<'_>,
    input: EvalInput<'_>,
    worker_regexes: Option<&[(CompiledRegexFilter, bool)]>,
    prune_trigger: usize,
    final_prune: bool,
    mut check_cancel: impl FnMut(usize) -> bool,
) -> (Vec<ScoredHit>, bool) {
    let n = input.len();
    let mut local = Vec::with_capacity(n.min(ctx.max_results.saturating_mul(2)).min(512));
    let mut local_truncated = false;
    let mut cutoff = WorkerCutoff::inactive();
    let mut u16_buf: Vec<u16> = Vec::new();
    let mut folder_cache = ParentFolderMetaCache::with_capacity(0);

    match input {
        EvalInput::Slice(candidates) => {
            for (step, &rec_idx) in candidates.iter().enumerate() {
                if (step & 1023) == 0 && check_cancel(step) {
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
                    &mut folder_cache,
                ) {
                    local.push(hit);
                    if local.len() >= prune_trigger {
                        prune_and_tighten(ctx, &mut local, &mut cutoff, &mut folder_cache);
                        local_truncated = true;
                    }
                }
            }
        }
        EvalInput::Range(start, end) => {
            for (step, rec_idx) in (start..end).enumerate() {
                if (step & 4095) == 0 && check_cancel(step) {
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
                    &mut folder_cache,
                ) {
                    local.push(hit);
                    if local.len() >= prune_trigger {
                        prune_and_tighten(ctx, &mut local, &mut cutoff, &mut folder_cache);
                        local_truncated = true;
                    }
                }
            }
        }
    }

    if final_prune && local.len() > ctx.max_results {
        prune_and_tighten(ctx, &mut local, &mut cutoff, &mut folder_cache);
        local_truncated = true;
    }

    (local, local_truncated)
}

type PartitionHook<'a> = &'a (dyn Fn(usize, usize) + Sync);

fn evaluate_partitioned(
    pool: &SearchWorkerPool,
    ctx: &EvalContext<'_>,
    input: EvalInput<'_>,
    is_cancelled: &dyn Fn() -> bool,
    sync_cancelled: Option<&(dyn Fn() -> bool + Sync)>,
    on_partition_checkpoint: Option<PartitionHook<'_>>,
) -> Result<(Vec<ScoredHit>, bool), SearchExecutionError> {
    let n = input.len();
    if n == 0 {
        return Ok((Vec::new(), false));
    }
    let prune_trigger = ctx
        .max_results
        .saturating_add((ctx.max_results / 4).max(64));

    if n < K_PARALLEL_THRESHOLD || pool.worker_count() <= 1 {
        let worker_regexes: Option<&[(CompiledRegexFilter, bool)]> =
            ctx.plan.map(|p| p.regexes.as_slice());
        return Ok(eval_partition(
            ctx,
            input,
            worker_regexes,
            prune_trigger,
            false,
            |step| {
                if let Some(hook) = on_partition_checkpoint {
                    hook(0, step);
                }
                is_cancelled()
            },
        ));
    }

    let num_workers = pool.worker_count();
    let chunk_size = n.div_ceil(num_workers);
    let active_workers = n.div_ceil(chunk_size).min(num_workers);
    let cancel_flag = AtomicBool::new(false);
    let results: Vec<Mutex<(Vec<ScoredHit>, bool)>> = (0..active_workers)
        .map(|_| Mutex::new((Vec::new(), false)))
        .collect();

    let eval_worker_slice = |w: usize, check_cancel: &mut dyn FnMut(usize) -> bool| {
        let start = w * chunk_size;
        if start >= n {
            return;
        }
        let end = (start + chunk_size).min(n);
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
        let batch = eval_partition(
            ctx,
            input.subslice(start, end),
            worker_regexes,
            prune_trigger,
            true,
            |step| {
                if let Some(hook) = on_partition_checkpoint {
                    hook(w, step);
                }
                check_cancel(step)
            },
        );
        let mut slot = results[w]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = batch;
    };

    let mut serial_bg_fn = |w: usize| {
        let mut check_serial = |_| {
            if cancel_flag.load(Ordering::Relaxed) {
                return true;
            }
            if is_cancelled() {
                cancel_flag.store(true, Ordering::Release);
                true
            } else {
                false
            }
        };
        eval_worker_slice(w, &mut check_serial);
    };
    let mut poll_cancel = || {
        if !cancel_flag.load(Ordering::Relaxed) && is_cancelled() {
            cancel_flag.store(true, Ordering::Release);
        }
    };

    pool.execute_with_cancel_polling(
        active_workers,
        || {
            let end = chunk_size.min(n);
            let worker_regexes: Option<&[(CompiledRegexFilter, bool)]> =
                ctx.plan.map(|p| p.regexes.as_slice());
            let batch = eval_partition(
                ctx,
                input.subslice(0, end),
                worker_regexes,
                prune_trigger,
                true,
                |step| {
                    if let Some(hook) = on_partition_checkpoint {
                        hook(0, step);
                    }
                    if cancel_flag.load(Ordering::Relaxed) {
                        return true;
                    }
                    if is_cancelled() {
                        cancel_flag.store(true, Ordering::Release);
                        true
                    } else {
                        false
                    }
                },
            );
            let mut slot = results[0]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = batch;
        },
        &|w| {
            let mut check_bg = |_| {
                if cancel_flag.load(Ordering::Relaxed) {
                    return true;
                }
                if let Some(sc) = sync_cancelled
                    && sc()
                {
                    cancel_flag.store(true, Ordering::Release);
                    return true;
                }
                false
            };
            eval_worker_slice(w, &mut check_bg);
        },
        &mut serial_bg_fn,
        &mut poll_cancel,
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
fn prune_and_tighten(
    ctx: &EvalContext<'_>,
    local: &mut Vec<ScoredHit>,
    cutoff: &mut WorkerCutoff,
    folder_cache: &mut ParentFolderMetaCache,
) {
    let keep = ctx.max_results;
    if local.len() <= keep {
        return;
    }
    let idx = keep - 1;
    let index = ctx.index;
    let sf = ctx.sort_field;
    let desc = ctx.descending;
    let sp = ctx.scope_path_str;
    local.select_nth_unstable_by(idx, |a, b| {
        compare_hits(index, a, b, sf, desc, sp, folder_cache)
    });
    let worst = local[idx];
    local.truncate(keep);
    cutoff.update(worst);
}

#[inline]
fn compare_names_ordinal(
    index: &CompactSearchIndex,
    a: &ScoredHit,
    b: &ScoredHit,
) -> std::cmp::Ordering {
    if a.name_is_ascii && b.name_is_ascii {
        let prefix = a.name_upper_u64.cmp(&b.name_upper_u64);
        if prefix != std::cmp::Ordering::Equal {
            return prefix;
        }
    }
    let na = index.name_utf8_at(&index.records[a.rec_idx as usize]);
    let nb = index.name_utf8_at(&index.records[b.rec_idx as usize]);
    compare_ordinal(na, nb)
}

#[inline]
fn compare_folders_ordinal(
    index: &CompactSearchIndex,
    a: &ScoredHit,
    b: &ScoredHit,
    scope_path: &str,
    folder_cache: &mut ParentFolderMetaCache,
) -> std::cmp::Ordering {
    let rec_a = &index.records[a.rec_idx as usize];
    let rec_b = &index.records[b.rec_idx as usize];
    if parent_cache_key(rec_a) == parent_cache_key(rec_b) {
        return std::cmp::Ordering::Equal;
    }
    if a.folder_is_ascii && b.folder_is_ascii {
        let prefix = a.folder_upper_u64.cmp(&b.folder_upper_u64);
        if prefix != std::cmp::Ordering::Equal {
            return prefix;
        }
    }
    let key_a = parent_cache_key(rec_a);
    let key_b = parent_cache_key(rec_b);
    let _ = folder_cache.get_or_insert(index, a.rec_idx, rec_a, scope_path);
    let _ = folder_cache.get_or_insert(index, b.rec_idx, rec_b, scope_path);
    let fa = &folder_cache.parents.get(&key_a).expect("cached a").folder;
    let fb = &folder_cache.parents.get(&key_b).expect("cached b").folder;
    compare_ordinal(fa, fb)
}

/// Canonical comparator matching [`ff_search::search::result_cmp`] across all seven sort fields,
/// both directions (including descending `Relevance` and unknown `AllocatedSize` always last),
/// and stable `(name, folder, volume_id, frn_low)` tie-breakers.
#[inline]
fn compare_hits(
    index: &CompactSearchIndex,
    a: &ScoredHit,
    b: &ScoredHit,
    sort_field: SortField,
    descending: bool,
    scope_path: &str,
    folder_cache: &mut ParentFolderMetaCache,
) -> std::cmp::Ordering {
    let primary = match sort_field {
        SortField::Relevance => a
            .tier
            .cmp(&b.tier)
            .then_with(|| a.folder_noise.cmp(&b.folder_noise))
            .then_with(|| a.name_utf16_len.cmp(&b.name_utf16_len))
            .then_with(|| {
                if scope_path.is_empty() {
                    std::cmp::Ordering::Equal
                } else {
                    a.out_of_scope.cmp(&b.out_of_scope)
                }
            })
            .then_with(|| a.folder_utf16_len.cmp(&b.folder_utf16_len)),
        SortField::Name => compare_names_ordinal(index, a, b),
        SortField::Path => compare_folders_ordinal(index, a, b, scope_path, folder_cache),
        SortField::Size | SortField::Modified | SortField::Created => a.sort_u64.cmp(&b.sort_u64),
        SortField::AllocatedSize => {
            if a.alloc_known != b.alloc_known {
                return if a.alloc_known {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
            }
            if a.alloc_known {
                a.sort_u64.cmp(&b.sort_u64)
            } else {
                std::cmp::Ordering::Equal
            }
        }
    };

    if primary != std::cmp::Ordering::Equal {
        return if descending {
            primary.reverse()
        } else {
            primary
        };
    }

    let by_name = if sort_field == SortField::Name {
        std::cmp::Ordering::Equal
    } else {
        compare_names_ordinal(index, a, b)
    };
    if by_name != std::cmp::Ordering::Equal {
        return by_name;
    }

    let by_folder = if sort_field == SortField::Path {
        std::cmp::Ordering::Equal
    } else {
        compare_folders_ordinal(index, a, b, scope_path, folder_cache)
    };
    if by_folder != std::cmp::Ordering::Equal {
        return by_folder;
    }

    let rec_a = &index.records[a.rec_idx as usize];
    let rec_b = &index.records[b.rec_idx as usize];
    let vol_a = index.volumes[rec_a.volume_idx as usize].row_id.0;
    let vol_b = index.volumes[rec_b.volume_idx as usize].row_id.0;
    let by_vol = vol_a.cmp(&vol_b);
    if by_vol != std::cmp::Ordering::Equal {
        return by_vol;
    }
    rec_a.frn_low.cmp(&rec_b.frn_low)
}

#[inline(always)]
fn finalize_scored_hit(
    ctx: &EvalContext<'_>,
    rec_idx: u32,
    rec: &CompactRecord,
    score: PreFolderScore,
    cutoff: &WorkerCutoff,
    folder_cache: &mut ParentFolderMetaCache,
) -> Option<ScoredHit> {
    if cutoff.rejects_before_folder(score, ctx.sort_field, ctx.descending) {
        return None;
    }

    let (folder_is_ascii, folder_upper_u64, folder_noise, out_of_scope, folder_utf16_len) =
        match ctx.sort_field {
            SortField::Relevance => {
                let m = folder_cache.get_fast_metrics(ctx.index, rec_idx, rec, ctx.scope_path_str);
                (false, 0, m.folder_noise, m.out_of_scope, m.folder_utf16_len)
            }
            SortField::Path => {
                let (is_ascii, upper) =
                    folder_cache.get_path_prefix(ctx.index, rec_idx, rec, ctx.scope_path_str);
                (is_ascii, upper, 0, 0, 0)
            }
            _ => (false, 0, 0, 0, 0),
        };

    let hit = ScoredHit {
        rec_idx,
        tier: score.tier,
        name_is_ascii: score.name_is_ascii,
        alloc_known: score.alloc_known,
        folder_is_ascii,
        folder_noise,
        out_of_scope,
        name_utf16_len: score.name_utf16_len,
        folder_utf16_len,
        name_upper_u64: score.name_upper_u64,
        folder_upper_u64,
        sort_u64: score.sort_u64,
    };

    if cutoff.rejects_after_folder(&hit, ctx.sort_field, ctx.descending) {
        return None;
    }
    Some(hit)
}

#[inline(always)]
fn test_single_record(
    ctx: &EvalContext<'_>,
    rec_idx: u32,
    rec: &CompactRecord,
    cutoff: &WorkerCutoff,
    worker_regexes: Option<&[(CompiledRegexFilter, bool)]>,
    u16_buf: &mut Vec<u16>,
    folder_cache: &mut ParentFolderMetaCache,
) -> Option<ScoredHit> {
    // Few records match, so the rules are looked at last.
    match_single_record(
        ctx,
        rec_idx,
        rec,
        cutoff,
        worker_regexes,
        u16_buf,
        folder_cache,
    )
    .filter(|_| !is_excluded(ctx.excluded, rec_idx))
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn match_single_record(
    ctx: &EvalContext<'_>,
    rec_idx: u32,
    rec: &CompactRecord,
    cutoff: &WorkerCutoff,
    worker_regexes: Option<&[(CompiledRegexFilter, bool)]>,
    u16_buf: &mut Vec<u16>,
    folder_cache: &mut ParentFolderMetaCache,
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
        let name_is_ascii = rec.name_is_ascii();
        let name_upper_u64 = if name_is_ascii {
            ascii_upper_prefix_u64(folded)
        } else {
            0
        };
        let name_utf16_len = if name_is_ascii {
            rec.name_len as u32
        } else {
            utf16_len_str(ctx.index.name_utf8_at(rec))
        };
        let make_score = |tier: u8| PreFolderScore {
            tier,
            name_is_ascii,
            alloc_known: rec.allocated_known(),
            name_utf16_len,
            name_upper_u64,
            sort_u64,
        };

        // 3e. Metadata/extension-only fast path (e.g. `is:folder`, `size:>10mb`, `dm:...`, `ext:rs`, `kind:code`)
        if plan.metadata_only {
            return finalize_scored_hit(
                ctx,
                rec_idx,
                rec,
                make_score(MatchTier::Substring as u8),
                cutoff,
                folder_cache,
            );
        }

        // 3f. Single pure-ASCII literal fast path (e.g. "a", "rs", "car", "Cargo.toml")
        if let Some(ref needle) = plan.single_ascii_literal {
            if name_is_ascii {
                let raw = raw_name_bytes(ctx.index, rec);
                let tier = if folded.len() >= needle.len() && folded[..needle.len()] == *needle {
                    if folded.len() == needle.len()
                        || folded.iter().rposition(|&b| b == b'.') == Some(needle.len())
                    {
                        MatchTier::Exact as u8
                    } else {
                        MatchTier::Prefix as u8
                    }
                } else {
                    // Sound early reject: when ascending Relevance already has `max_results`
                    // Exact/Prefix hits (`worst_tier <= Prefix`), no WordBoundary/Substring hit
                    // (`tier >= 2`) can enter top-K.
                    if cutoff.active
                        && ctx.sort_field == SortField::Relevance
                        && !ctx.descending
                        && cutoff.worst_tier <= MatchTier::Prefix as u8
                    {
                        return None;
                    }
                    classify_non_prefix_match_bytes(folded, raw, needle)? as u8
                };
                return finalize_scored_hit(
                    ctx,
                    rec_idx,
                    rec,
                    make_score(tier),
                    cutoff,
                    folder_cache,
                );
            }
            if !rec.is_exceptional_fold() {
                if !find_subslice_bytes(folded, needle) {
                    return None;
                }
            } else if !matches_parsed_query_view(
                ctx.index,
                rec_idx,
                rec,
                ctx.parsed(),
                u16_buf,
                &mut folder_cache.dir_cache,
            ) {
                return None;
            }
            let tier = classify_record_tier(ctx, rec, folded, u16_buf);
            return finalize_scored_hit(ctx, rec_idx, rec, make_score(tier), cutoff, folder_cache);
        }

        // 3g. General byte-native compound plan (multi-token literals, ASCII globs, regex, fuzzy, negations)
        // When there is no primary term, all hits have `MatchTier::Substring` -> check both
        // pre-folder and fast-parent Relevance/Path cutoffs BEFORE running regex/glob/fuzzy!
        if ctx.primary_term.is_empty() && cutoff.active {
            let sub_score = make_score(MatchTier::Substring as u8);
            if cutoff.rejects_before_folder(sub_score, ctx.sort_field, ctx.descending) {
                return None;
            }
            if ctx.sort_field == SortField::Relevance {
                let m = folder_cache.get_fast_metrics(ctx.index, rec_idx, rec, ctx.scope_path_str);
                let probe = ScoredHit {
                    rec_idx,
                    tier: MatchTier::Substring as u8,
                    name_is_ascii,
                    alloc_known: sub_score.alloc_known,
                    folder_is_ascii: false,
                    folder_noise: m.folder_noise,
                    out_of_scope: m.out_of_scope,
                    name_utf16_len,
                    folder_utf16_len: m.folder_utf16_len,
                    name_upper_u64,
                    folder_upper_u64: 0,
                    sort_u64,
                };
                if cutoff.rejects_after_folder(&probe, ctx.sort_field, ctx.descending) {
                    return None;
                }
            }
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
                    &mut folder_cache.dir_cache,
                ) {
                    return None;
                }
                let tier = classify_record_tier(ctx, rec, folded, u16_buf);
                return finalize_scored_hit(
                    ctx,
                    rec_idx,
                    rec,
                    make_score(tier),
                    cutoff,
                    folder_cache,
                );
            }
            for (needle, neg) in &plan.literals {
                if find_subslice_bytes(folded, needle) == *neg {
                    return None;
                }
            }
        }

        // Evaluate ASCII globs
        if !plan.globs.is_empty() {
            if !name_is_ascii {
                if !matches_parsed_query_view(
                    ctx.index,
                    rec_idx,
                    rec,
                    ctx.parsed(),
                    u16_buf,
                    &mut folder_cache.dir_cache,
                ) {
                    return None;
                }
                let tier = classify_record_tier(ctx, rec, folded, u16_buf);
                return finalize_scored_hit(
                    ctx,
                    rec_idx,
                    rec,
                    make_score(tier),
                    cutoff,
                    folder_cache,
                );
            }
            for (pat, neg) in &plan.globs {
                if glob_matches_folded_bytes(folded, pat) == *neg {
                    return None;
                }
            }
        }

        // Evaluate compiled byte regexes directly on `names_utf8` using worker-private instances
        // (zero UTF-16, zero String alloc, zero cross-thread regex Pool contention!), pre-filtered
        // by conservative mandatory prefix/suffix/SWAR literals before invoking the regex engine.
        if let Some(regexes) = worker_regexes
            && !regexes.is_empty()
        {
            let mut raw_utf8_opt: Option<&[u8]> = None;
            for (re, neg) in regexes {
                let matched = if name_is_ascii && re.has_exact_folded_fast_path() {
                    re.is_match_folded_ascii_fast(folded)
                } else {
                    let raw_utf8 =
                        *raw_utf8_opt.get_or_insert_with(|| raw_name_bytes(ctx.index, rec));
                    re.is_match_folded_and_raw(folded, raw_utf8, name_is_ascii)
                };
                if matched == *neg {
                    return None;
                }
            }
        }

        // Evaluate `fuzzy:<term>` ordered subsequence terms (pre-pruned via `char_mask`).
        if !plan.fuzzy_terms.is_empty() {
            if rec.is_exceptional_fold() {
                if !matches_parsed_query_view(
                    ctx.index,
                    rec_idx,
                    rec,
                    ctx.parsed(),
                    u16_buf,
                    &mut folder_cache.dir_cache,
                ) {
                    return None;
                }
            } else {
                for (needle, neg) in &plan.fuzzy_terms {
                    if fuzzy_subsequence_matches_bytes(folded, needle) == *neg {
                        return None;
                    }
                }
            }
        }

        let tier = classify_record_tier(ctx, rec, folded, u16_buf);
        return finalize_scored_hit(ctx, rec_idx, rec, make_score(tier), cutoff, folder_cache);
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
    if !matches_parsed_query_view(
        ctx.index,
        rec_idx,
        rec,
        ctx.parsed(),
        u16_buf,
        &mut folder_cache.dir_cache,
    ) {
        return None;
    }

    let folded = ctx.index.name_folded_bytes_at(rec);
    let name_is_ascii = rec.name_is_ascii();
    let name_upper_u64 = if name_is_ascii {
        ascii_upper_prefix_u64(folded)
    } else {
        0
    };
    let name_utf16_len = if name_is_ascii {
        rec.name_len as u32
    } else {
        utf16_len_str(ctx.index.name_utf8_at(rec))
    };
    let tier = classify_record_tier(ctx, rec, folded, u16_buf);
    let sort_u64 = sort_key_u64(rec, ctx.sort_field);
    finalize_scored_hit(
        ctx,
        rec_idx,
        rec,
        PreFolderScore {
            tier,
            name_is_ascii,
            alloc_known: rec.allocated_known(),
            name_utf16_len,
            name_upper_u64,
            sort_u64,
        },
        cutoff,
        folder_cache,
    )
}

#[inline(always)]
fn raw_name_bytes<'a>(index: &'a CompactSearchIndex, rec: &CompactRecord) -> &'a [u8] {
    let start = rec.name_offset as usize;
    let end = start.saturating_add(rec.name_len as usize);
    index.names_utf8.get(start..end).unwrap_or(&[])
}

#[inline(always)]
const fn is_word_boundary_ascii_bytes(prev: u8, curr: u8) -> bool {
    matches!(prev, b' ' | b'-' | b'_' | b'.' | b'\\' | b'/')
        || (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
}

/// Scans `folded[1..]` for `needle` and returns `Some(WordBoundary)` if any occurrence starts
/// on a separator or camelCase boundary, `Some(Substring)` if any non-boundary occurrence exists,
/// or `None` if `needle` does not appear at `pos >= 1`.
#[inline]
fn classify_non_prefix_match_bytes(folded: &[u8], raw: &[u8], needle: &[u8]) -> Option<MatchTier> {
    if needle.is_empty() {
        return Some(MatchTier::Substring);
    }
    if folded.len() <= needle.len() {
        return None;
    }
    let mut pos = 1usize;
    let mut found_any = false;
    while pos + needle.len() <= folded.len() {
        let Some(rel) = find_subslice_pos_bytes(&folded[pos..], needle) else {
            break;
        };
        let match_pos = pos + rel;
        if is_word_boundary_ascii_bytes(raw[match_pos - 1], raw[match_pos]) {
            return Some(MatchTier::WordBoundary);
        }
        found_any = true;
        pos = match_pos + 1;
    }
    if found_any {
        Some(MatchTier::Substring)
    } else {
        None
    }
}

/// Exact byte-native match-tier classifier matching [`ff_search::search::classify_match`] across
/// all 5 [`MatchTier`] levels (`Exact` including stem-exact, `Prefix`, `WordBoundary` including
/// separator & camelCase, `Substring`, `PathOnly`).
#[inline]
fn classify_record_tier(
    ctx: &EvalContext<'_>,
    rec: &CompactRecord,
    folded: &[u8],
    u16_buf: &mut Vec<u16>,
) -> u8 {
    if ctx.primary_term.is_empty() {
        return MatchTier::Substring as u8;
    }
    if rec.name_is_ascii() && !ctx.primary_lower_bytes.is_empty() {
        let needle = ctx.primary_lower_bytes;
        let stem = match folded.iter().rposition(|&b| b == b'.') {
            Some(dot) => &folded[..dot],
            None => folded,
        };
        if stem == needle || folded == needle {
            return MatchTier::Exact as u8;
        }
        if folded.len() >= needle.len() && &folded[..needle.len()] == needle {
            return MatchTier::Prefix as u8;
        }
        let raw = raw_name_bytes(ctx.index, rec);
        return classify_non_prefix_match_bytes(folded, raw, needle).unwrap_or(MatchTier::PathOnly)
            as u8;
    }
    let name_str = ctx.index.name_utf8_at(rec);
    u16_buf.clear();
    u16_buf.extend(name_str.encode_utf16());
    classify_match_view(u16_buf.as_slice(), ctx.primary_term) as u8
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
            is_hidden: rec.is_hidden(),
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
            is_hidden: rec.is_hidden(),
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
        is_hidden: rec.is_hidden(),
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
    // Exact per byte. The shorter `(x - LO) & !x & HI` borrows across bytes and also marks
    // a byte that differs by one right after a match, which is a wrong hit here because
    // two masks are combined.
    let x = word ^ splat;
    !(((x & !SWAR_HI) + !SWAR_HI) | x) & SWAR_HI
}

/// SWAR 8-bytes-at-a-time substring search returning the first matching byte offset.
#[inline]
fn find_subslice_pos_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 {
        return Some(0);
    }
    let hlen = haystack.len();
    if hlen < nlen {
        return None;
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
            let mask = swar_eq_mask(w, first_splat);
            if mask != 0 {
                return Some(i + (mask.trailing_zeros() >> 3) as usize);
            }
            i += 8;
        }
        while i < hlen {
            if haystack[i] == first {
                return Some(i);
            }
            i += 1;
        }
        return None;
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
                return Some(i + (mask.trailing_zeros() >> 3) as usize);
            }
            while mask != 0 {
                let lane = (mask.trailing_zeros() >> 3) as usize;
                let start = i + lane;
                if haystack[start + 1..start + last_offset] == needle[1..last_offset] {
                    return Some(start);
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
            return Some(i);
        }
        i += 1;
    }
    None
}

/// SWAR 8-bytes-at-a-time substring search on pre-folded byte slices.
#[inline]
fn find_subslice_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    find_subslice_pos_bytes(haystack, needle).is_some()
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
/// using `ff-search`'s canonical extension tables.
///
/// The caller searches only records with one of these extensions, so a token contributes either
/// every extension it allows or, when one cannot be looked up by its ASCII bytes, none.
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
                let exts = split_extensions(v);
                if exts.iter().all(|ext| ext.is_ascii()) {
                    out.extend(exts.iter().map(|ext| ext.to_ascii_lowercase()));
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
    fn swar_find_matches_naive_for_neighbouring_byte_values() {
        // `oo` next to `on`: the byte after a match differs from the needle only in bit 0.
        assert_eq!(find_subslice_pos_bytes(b"translation.txt", b"oo"), None);
        assert_eq!(find_subslice_pos_bytes(b"xxxxonxxxxx", b"oo"), None);
        let alphabet = [b'n', b'o', 0x80, 0xEF];
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let hay: Vec<u8> = (0..next() % 40)
                .map(|_| alphabet[(next() % 4) as usize])
                .collect();
            let needle: Vec<u8> = (0..1 + next() % 5)
                .map(|_| alphabet[(next() % 4) as usize])
                .collect();
            let expected = hay.windows(needle.len()).position(|w| w == needle);
            assert_eq!(
                find_subslice_pos_bytes(&hay, &needle),
                expected,
                "{hay:?} {needle:?}"
            );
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

    /// Deterministic exhaustive oracle using `ff_search` without prefilters or cutoffs.
    fn exhaustive_oracle(
        index: &CompactSearchIndex,
        query_str: &str,
        scope: SearchScope,
        scope_path: &str,
        sort_field: SortField,
        descending: bool,
        max_results: usize,
    ) -> (Vec<(i64, u64)>, bool) {
        let parsed = parse_query(query_str, FilterRegistry::with_defaults());
        let mut dir_cache = HashMap::new();
        let mut matched: Vec<ff_search::search::SearchResult> = Vec::new();
        for (rec_idx, rec) in index.records.iter().enumerate() {
            if rec.is_volume_root() || rec.name_len == 0 {
                continue;
            }
            let vol = &index.volumes[rec.volume_idx as usize];
            if !vol.available || vol.prefix.is_empty() {
                continue;
            }
            let folder = index.resolve_folder_cached(rec_idx as u32, &mut dir_cache);
            let cand = Candidate {
                name: index.name_utf8_at(rec).to_owned(),
                folder,
                size_bytes: rec.size_bytes,
                modified_time: rec.modified_time,
                is_directory: rec.is_dir(),
                created_time: rec.created_time,
                volume_id: vol.row_id.0,
                id: rec.frn_low,
                parent_id: 0,
                persistent_indexed: true,
                allocated_size_bytes: rec.allocated_size_bytes,
                allocated_size_known: rec.allocated_known(),
                is_hidden: rec.is_hidden(),
            };
            if !ff_search::search::in_scope(&cand, scope, scope_path, false) {
                continue;
            }
            if !parsed.matches(&cand) {
                continue;
            }
            let tier = ff_search::search::classify_match(&cand, &parsed.primary_term);
            matched.push(ff_search::search::SearchResult {
                candidate: cand,
                tier,
            });
        }
        matched.sort_by(|a, b| {
            ff_search::search::result_cmp(a, b, sort_field, descending, scope_path)
        });
        let truncated = matched.len() > max_results;
        matched.truncate(max_results);
        let ids = matched
            .into_iter()
            .map(|r| (r.candidate.volume_id, r.candidate.id))
            .collect();
        (ids, truncated)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_full_entry(
        frn: u64,
        parent: u64,
        name: &str,
        is_dir: bool,
        size: u64,
        alloc: u64,
        alloc_known: bool,
        modified: u64,
        created: u64,
    ) -> EntryRecord {
        EntryRecord {
            id: FileId::from_ntfs(frn),
            parent_id: FileId::from_ntfs(parent),
            name: name.encode_utf16().collect(),
            size_bytes: size,
            allocated_size_bytes: alloc,
            allocated_size_known: alloc_known,
            creation_time: created,
            last_modified_time: modified,
            last_access_time: modified,
            attributes: if is_dir { 0x10 } else { 0x20 },
        }
    }

    #[test]
    fn s1_s2_s3_exhaustive_oracle_all_7_sorts_2_directions_and_limits() {
        let mut proj = Projection::new();
        let vol1 = VolumeRowId(1);
        let vol2 = VolumeRowId(2);
        let key1 = VolumeKey::new([0x11; 16], 11);
        let key2 = VolumeKey::new([0x22; 16], 22);

        // Volume 1 (C:) with clean folders, noise folders, Path-vs-Name conflicts,
        // unknown allocations, word boundaries, underscores, and Unicode names.
        proj.upsert(vol1, &make_full_entry(5, 5, "C:", true, 0, 0, true, 10, 10));
        proj.upsert(vol1, &make_full_entry(10, 5, "A", true, 0, 0, true, 10, 10));
        proj.upsert(vol1, &make_full_entry(11, 5, "Z", true, 0, 0, true, 10, 10));
        proj.upsert(
            vol1,
            &make_full_entry(12, 5, "node_modules", true, 0, 0, true, 10, 10),
        );
        proj.upsert(
            vol1,
            &make_full_entry(13, 5, "Projects", true, 0, 0, true, 10, 10),
        );

        // Path conflicts with Name: C:\A\z.txt vs C:\Z\a.txt
        proj.upsert(
            vol1,
            &make_full_entry(100, 10, "z.txt", false, 500, 4096, true, 300, 100),
        );
        proj.upsert(
            vol1,
            &make_full_entry(101, 11, "a.txt", false, 500, 0, false, 300, 100),
        );
        // Unknown allocation (0, known=false) vs positive known allocation (4096, known=true)
        proj.upsert(
            vol1,
            &make_full_entry(102, 13, "foo.txt", false, 100, 0, false, 200, 150),
        );
        proj.upsert(
            vol1,
            &make_full_entry(103, 13, "foo_bar.txt", false, 100, 8192, true, 200, 150),
        );
        proj.upsert(
            vol1,
            &make_full_entry(104, 13, "myFooBar.txt", false, 200, 4096, true, 250, 120),
        );
        proj.upsert(
            vol1,
            &make_full_entry(105, 13, "my_foo_file.txt", false, 200, 4096, true, 250, 120),
        );
        proj.upsert(
            vol1,
            &make_full_entry(106, 13, "xfooy.txt", false, 200, 0, false, 250, 120),
        );
        proj.upsert(
            vol1,
            &make_full_entry(107, 12, "foo.txt", false, 100, 4096, true, 200, 150),
        );
        proj.upsert(
            vol1,
            &make_full_entry(108, 13, "_foo.txt", false, 100, 4096, true, 200, 150),
        );
        proj.upsert(
            vol1,
            &make_full_entry(109, 13, "FOO.log", false, 100, 4096, true, 200, 150),
        );
        proj.upsert(
            vol1,
            &make_full_entry(110, 13, "café_foo.txt", false, 150, 2048, true, 210, 110),
        );
        proj.upsert(
            vol1,
            &make_full_entry(
                111,
                13,
                "\u{212A}ey_foo.txt",
                false,
                150,
                2048,
                true,
                210,
                110,
            ),
        );

        // Volume 2 (D:) with tied names and identical folder shapes for multi-volume tie-breaks
        proj.upsert(vol2, &make_full_entry(5, 5, "D:", true, 0, 0, true, 10, 10));
        proj.upsert(
            vol2,
            &make_full_entry(13, 5, "Projects", true, 0, 0, true, 10, 10),
        );
        proj.upsert(
            vol2,
            &make_full_entry(102, 13, "foo.txt", false, 100, 0, false, 200, 150),
        );
        proj.upsert(
            vol2,
            &make_full_entry(202, 13, "foo.txt", false, 100, 4096, true, 200, 150),
        );

        let idx = CompactSearchIndex::build_from_projection(
            &proj,
            &[
                (vol1, key1, "C:".to_owned(), true),
                (vol2, key2, "D:".to_owned(), true),
            ],
            0,
            1,
        );

        // Explicit spec scenario 1: Path conflicts with Name (limit 1, asc & desc)
        for (desc, expected_name) in [(false, "z.txt"), (true, "a.txt")] {
            let req = IndexedSearchRequest {
                request_id: 1,
                scope: SearchScope::AllIndexedLocations as u8,
                sort_field: SortField::Path as u8,
                descending: desc,
                max_results: 1,
                query: "regex:^[az]\\.txt$".encode_utf16().collect(),
                scope_path: Vec::new(),
            };
            let resp =
                search_compact_index(&idx, &req, r"regex:^[az]\.txt$", "", &|| false).expect("ok");
            assert!(resp.truncated);
            assert_eq!(resp.candidates.len(), 1);
            assert_eq!(
                String::from_utf16_lossy(&resp.candidates[0].name),
                expected_name
            );
        }

        // Explicit spec scenario 2: Extended mode `(?x)foo#comment` positive & negated
        let req_ext_pos = IndexedSearchRequest {
            request_id: 2,
            scope: SearchScope::AllIndexedLocations as u8,
            sort_field: SortField::Relevance as u8,
            descending: false,
            max_results: 200,
            query: "regex:(?x)foo#comment".encode_utf16().collect(),
            scope_path: Vec::new(),
        };
        let resp_ext_pos =
            search_compact_index(&idx, &req_ext_pos, "regex:(?x)foo#comment", "", &|| false)
                .expect("ext pos");
        assert!(
            resp_ext_pos
                .candidates
                .iter()
                .any(|c| String::from_utf16_lossy(&c.name) == "foo.txt"),
            "positive (?x)foo#comment must include foo.txt"
        );
        let req_ext_neg = IndexedSearchRequest {
            query: "-regex:(?x)foo#comment".encode_utf16().collect(),
            ..req_ext_pos
        };
        let resp_ext_neg =
            search_compact_index(&idx, &req_ext_neg, "-regex:(?x)foo#comment", "", &|| false)
                .expect("ext neg");
        assert!(
            resp_ext_neg
                .candidates
                .iter()
                .all(|c| String::from_utf16_lossy(&c.name) != "foo.txt"),
            "negated (?x)foo#comment must exclude foo.txt"
        );

        // Full matrix across queries x 7 sort fields x 2 directions x limits 1, 2, 200
        let queries = [
            ("foo", SearchScope::AllIndexedLocations, ""),
            ("foo", SearchScope::AllIndexedLocations, r"C:\Projects"),
            (".txt", SearchScope::AllIndexedLocations, ""),
            ("ext:txt", SearchScope::AllIndexedLocations, ""),
            (
                "regex:(?x)foo#comment",
                SearchScope::AllIndexedLocations,
                "",
            ),
            (
                "-regex:(?x)foo#comment",
                SearchScope::AllIndexedLocations,
                "",
            ),
            ("regex:[[:alpha:]]foo", SearchScope::AllIndexedLocations, ""),
            ("regex:key", SearchScope::AllIndexedLocations, ""),
            ("fuzzy:fbr", SearchScope::AllIndexedLocations, ""),
        ];
        let sort_fields = [
            SortField::Relevance,
            SortField::Name,
            SortField::Path,
            SortField::Size,
            SortField::Modified,
            SortField::Created,
            SortField::AllocatedSize,
        ];

        for &(q, scope, sp) in &queries {
            for &sf in &sort_fields {
                for desc in [false, true] {
                    for limit in [1usize, 2, 200] {
                        let req = IndexedSearchRequest {
                            request_id: 10,
                            scope: scope as u8,
                            sort_field: sf as u8,
                            descending: desc,
                            max_results: limit as u32,
                            query: q.encode_utf16().collect(),
                            scope_path: sp.encode_utf16().collect(),
                        };
                        let resp = search_compact_index(&idx, &req, q, sp, &|| false)
                            .expect("compact response");
                        assert_eq!(resp.status, IndexedSearchStatus::Completed);
                        let actual_ids: Vec<(i64, u64)> = resp
                            .candidates
                            .iter()
                            .map(|c| (c.volume_id, c.id))
                            .collect();
                        let (expected_ids, expected_trunc) =
                            exhaustive_oracle(&idx, q, scope, sp, sf, desc, limit);
                        assert_eq!(
                            actual_ids, expected_ids,
                            "ordered ID mismatch q={q:?} sf={sf:?} desc={desc} limit={limit} sp={sp:?}"
                        );
                        assert_eq!(
                            resp.truncated, expected_trunc,
                            "truncation mismatch q={q:?} sf={sf:?} desc={desc} limit={limit}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn s1_s2_parallel_threshold_boundary_8191_8192_and_large_match_oracle() {
        for total_files in [8_191u64, 8_192u64, 10_000u64] {
            let mut proj = Projection::new();
            let vol = VolumeRowId(1);
            let key = VolumeKey::new([0x33; 16], 33);
            proj.upsert(vol, &make_full_entry(5, 5, "C:", true, 0, 0, true, 1, 1));
            proj.upsert(vol, &make_full_entry(10, 5, "DirA", true, 0, 0, true, 1, 1));
            proj.upsert(vol, &make_full_entry(11, 5, "DirZ", true, 0, 0, true, 1, 1));
            proj.upsert(
                vol,
                &make_full_entry(12, 5, "node_modules", true, 0, 0, true, 1, 1),
            );

            for i in 0..total_files {
                let parent = match i % 3 {
                    0 => 10,
                    1 => 11,
                    _ => 12,
                };
                let name = match i % 5 {
                    0 => format!("item_foo_{i:05}.rs"),
                    1 => format!("foo_{i:05}.rs"),
                    2 => format!("myFoo{i:05}.rs"),
                    3 => format!("_foo_{i:05}.rs"),
                    _ => format!("xfoo{i:05}.rs"),
                };
                let alloc_known = i % 4 != 0;
                let alloc = if alloc_known { (i % 97) * 4096 } else { 0 };
                let size = (i % 53) * 128;
                let mtime = 1_000 + (i % 41);
                proj.upsert(
                    vol,
                    &make_full_entry(
                        100 + i,
                        parent,
                        &name,
                        false,
                        size,
                        alloc,
                        alloc_known,
                        mtime,
                        mtime,
                    ),
                );
            }

            let idx = CompactSearchIndex::build_from_projection(
                &proj,
                &[(vol, key, "C:".to_owned(), true)],
                0,
                1,
            );

            // Test BOTH posting-driven (`foo` -> trigram postings >= 8191/8192) AND full-scan (`o` -> 1-char full scan)
            for q in ["foo", "o", "ext:rs"] {
                for sf in [
                    SortField::Relevance,
                    SortField::Name,
                    SortField::Path,
                    SortField::Size,
                    SortField::AllocatedSize,
                ] {
                    for desc in [false, true] {
                        let limit = 25usize;
                        let req = IndexedSearchRequest {
                            request_id: 99,
                            scope: SearchScope::AllIndexedLocations as u8,
                            sort_field: sf as u8,
                            descending: desc,
                            max_results: limit as u32,
                            query: q.encode_utf16().collect(),
                            scope_path: Vec::new(),
                        };
                        let resp = search_compact_index(&idx, &req, q, "", &|| false).expect("ok");
                        let actual_ids: Vec<(i64, u64)> = resp
                            .candidates
                            .iter()
                            .map(|c| (c.volume_id, c.id))
                            .collect();
                        let (expected_ids, expected_trunc) = exhaustive_oracle(
                            &idx,
                            q,
                            SearchScope::AllIndexedLocations,
                            "",
                            sf,
                            desc,
                            limit,
                        );
                        assert_eq!(
                            actual_ids, expected_ids,
                            "mismatch total_files={total_files} q={q:?} sf={sf:?} desc={desc}"
                        );
                        assert_eq!(resp.truncated, expected_trunc);
                    }
                }
            }
        }
    }

    #[test]
    fn m3_uneven_partition_cancellation_observed_in_pooled_fallback_and_serial_modes() {
        use std::sync::Barrier;

        // Build a 65,536-record index so parallel partitioning splits cleanly across 4 workers
        // (~16,384 rows per partition -> >= 4 cancellation checkpoints per partition).
        let mut proj = Projection::new();
        let vol = VolumeRowId(1);
        let key = VolumeKey::new([0x33; 16], 0x3333);
        proj.upsert(
            vol,
            &make_full_entry(5, 5, "C:", true, 0, 0, true, 100, 100),
        );
        proj.upsert(
            vol,
            &make_full_entry(10, 5, "Work", true, 0, 0, true, 100, 100),
        );
        for i in 0..65_536u64 {
            proj.upsert(
                vol,
                &make_full_entry(
                    100 + i,
                    10,
                    &format!("payload_item_{i:06}.txt"),
                    false,
                    1024,
                    4096,
                    true,
                    100,
                    100,
                ),
            );
        }
        let idx = CompactSearchIndex::build_from_projection(
            &proj,
            &[(vol, key, "C:".to_owned(), true)],
            0,
            1,
        );
        let total_records = idx.records.len();
        assert!(total_records >= 65_536);

        let lazy_parsed: OnceLock<Query> = OnceLock::new();
        let plan = CompactQueryPlan::compile_direct("a", &idx);
        let ctx = EvalContext {
            index: &idx,
            excluded: &[],
            query_str: "a",
            scope_path_str: "",
            lazy_parsed: &lazy_parsed,
            plan: plan.as_ref(),
            primary_term: "a",
            primary_lower_bytes: b"a",
            vol_mask: 1,
            required_char_mask: 0,
            scope_dir_idx: None,
            recursive: false,
            sort_field: SortField::Relevance,
            descending: false,
            max_results: 20,
        };

        // Helper: run uneven partition test where partition 1 pauses until partition 0 finishes
        // completely, then cancellation is asserted and partition 1 resumes.
        let run_uneven_case = |pool: &SearchWorkerPool, use_sync: bool| {
            let p0_finished = Arc::new(AtomicBool::new(false));
            let p1_paused = Arc::new(AtomicBool::new(false));
            let p1_release = Arc::new(AtomicBool::new(false));
            let cancelled = Arc::new(AtomicBool::new(false));
            let caller_polled_cancel = Arc::new(AtomicBool::new(false));
            let p1_checkpoints_after_cancel = Arc::new(AtomicUsize::new(0));
            let p1_max_step = Arc::new(AtomicUsize::new(0));

            let p0_done_hook = Arc::clone(&p0_finished);
            let p1_paused_hook = Arc::clone(&p1_paused);
            let p1_release_hook = Arc::clone(&p1_release);
            let cancel_hook = Arc::clone(&cancelled);
            let p1_after_hook = Arc::clone(&p1_checkpoints_after_cancel);
            let p1_max_hook = Arc::clone(&p1_max_step);

            let chunk_size = total_records.div_ceil(pool.worker_count().max(1));
            let last_p0_checkpoint = ((chunk_size - 1) / 4096) * 4096;

            let hook = move |w: usize, step: usize| {
                if w == 0 && step >= last_p0_checkpoint {
                    p0_done_hook.store(true, Ordering::Release);
                }
                if w == 1 {
                    p1_max_hook.fetch_max(step, Ordering::AcqRel);
                    if step == 0 {
                        p1_paused_hook.store(true, Ordering::Release);
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        while !p1_release_hook.load(Ordering::Acquire)
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_micros(100));
                        }
                    } else if cancel_hook.load(Ordering::Acquire) {
                        p1_after_hook.fetch_add(1, Ordering::AcqRel);
                    }
                }
            };

            let ctrl_p0 = Arc::clone(&p0_finished);
            let ctrl_p1 = Arc::clone(&p1_paused);
            let ctrl_cancel = Arc::clone(&cancelled);
            let ctrl_polled = Arc::clone(&caller_polled_cancel);
            let ctrl_release = Arc::clone(&p1_release);
            let controller = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while (!ctrl_p0.load(Ordering::Acquire) || !ctrl_p1.load(Ordering::Acquire))
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_micros(200));
                }
                // Wait briefly so partition 0 has definitely returned into wait_and_finish / scope wait.
                std::thread::sleep(Duration::from_millis(2));
                ctrl_cancel.store(true, Ordering::Release);
                if !use_sync {
                    // For non-Sync caller-polling mode, verify the waiting caller thread actively
                    // polls `is_cancelled()` AFTER partition 0 returned (baseline never polls!).
                    let poll_deadline = std::time::Instant::now() + Duration::from_secs(2);
                    while !ctrl_polled.load(Ordering::Acquire)
                        && std::time::Instant::now() < poll_deadline
                    {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    assert!(
                        ctrl_polled.load(Ordering::Acquire),
                        "caller thread must poll is_cancelled() while waiting for slow tail"
                    );
                }
                ctrl_release.store(true, Ordering::Release);
            });

            let cancel_check = || {
                let v = cancelled.load(Ordering::Acquire);
                if v {
                    caller_polled_cancel.store(true, Ordering::Release);
                }
                v
            };
            let sync_opt: Option<&(dyn Fn() -> bool + Sync)> =
                if use_sync { Some(&cancel_check) } else { None };
            let res = evaluate_partitioned(
                pool,
                &ctx,
                EvalInput::Range(0, total_records),
                &cancel_check,
                sync_opt,
                Some(&hook),
            );
            controller.join().expect("controller");
            assert!(res.is_ok());
            assert!(cancelled.load(Ordering::Acquire));
            (
                p1_checkpoints_after_cancel.load(Ordering::Acquire),
                p1_max_step.load(Ordering::Acquire),
            )
        };

        // 1. Pooled execution (non-Sync caller-polling while waiting after partition 0 returns).
        let pool = SearchWorkerPool::with_spawner(4, |id, body| {
            std::thread::Builder::new()
                .name(format!("ff-m3-pool-{id}"))
                .spawn(body)
        });
        let (after_pooled, max_step_pooled) = run_uneven_case(&pool, false);
        assert_eq!(
            after_pooled, 0,
            "pooled worker must stop at step 0 checkpoint after caller poll observes cancel (max_step={max_step_pooled})"
        );
        assert_eq!(max_step_pooled, 0);

        // 2. Pooled execution with Sync cancellation and ZERO wait between cancel & unblock.
        let (after_sync, max_step_sync) = run_uneven_case(&pool, true);
        assert_eq!(
            after_sync, 0,
            "sync worker must observe cancel immediately upon resuming without wait (max_step={max_step_sync})"
        );
        assert_eq!(max_step_sync, 0);

        // 3. Concurrent fallback (`dispatch_lock` held by another caller -> `std::thread::scope`).
        let lock_ready = Arc::new(Barrier::new(2));
        let lock_release = Arc::new(Barrier::new(2));
        let lr1 = Arc::clone(&lock_ready);
        let lrel1 = Arc::clone(&lock_release);
        std::thread::scope(|s| {
            s.spawn(|| {
                let _held = pool.dispatch_lock.lock();
                lr1.wait();
                lrel1.wait();
            });
            lock_ready.wait();
            let (after_fb, max_step_fb) = run_uneven_case(&pool, false);
            assert_eq!(
                after_fb, 0,
                "concurrent fallback worker must observe caller-polled cancel before exhausting tail (max_step={max_step_fb})"
            );
            assert_eq!(max_step_fb, 0);
            lock_release.wait();
        });

        // 4. Serial recovery (`live_workers == 0` / fallback tickets exhausted):
        //    cancel flips right when partition 0 finishes -> partitions 1..N must stop at step 0!
        let serial_pool = SearchWorkerPool::with_spawner(4, |_, _| {
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "force serial recovery",
            ))
        });
        let serial_cancel = Arc::new(AtomicBool::new(false));
        let serial_p1_steps = Arc::new(AtomicUsize::new(0));
        let sc_hook = Arc::clone(&serial_cancel);
        let sp1_hook = Arc::clone(&serial_p1_steps);
        let serial_hook = move |w: usize, step: usize| {
            if w == 0 && step >= 4096 {
                sc_hook.store(true, Ordering::Release);
            } else if w > 0 {
                sp1_hook.fetch_add(1, Ordering::AcqRel);
            }
        };
        let serial_check = || serial_cancel.load(Ordering::Acquire);
        let serial_res = evaluate_partitioned(
            &serial_pool,
            &ctx,
            EvalInput::Range(0, total_records),
            &serial_check,
            None,
            Some(&serial_hook),
        );
        assert!(serial_res.is_ok());
        // With `worker_count() == 1`, single-partition path stops at step 4096.
        // Now also test multi-task serial fallback when `dispatch_lock` AND all fallback tickets are held!
        let held_dispatch = pool.dispatch_lock.lock();
        let mut tickets = Vec::new();
        while let Some(t) = pool.try_acquire_fallback_ticket() {
            tickets.push(t);
        }
        let fb_serial_cancel = Arc::new(AtomicBool::new(false));
        let fb_p1_after_zero = Arc::new(AtomicUsize::new(0));
        let fbc_hook = Arc::clone(&fb_serial_cancel);
        let fbp1_hook = Arc::clone(&fb_p1_after_zero);
        let chunk_size_4 = total_records.div_ceil(4);
        let last_p0_ck = ((chunk_size_4 - 1) / 4096) * 4096;
        let fb_serial_hook = move |w: usize, step: usize| {
            if w == 0 && step >= last_p0_ck {
                fbc_hook.store(true, Ordering::Release);
            } else if w >= 1 && step > 0 {
                fbp1_hook.fetch_add(1, Ordering::AcqRel);
            }
        };
        let fb_serial_check = || fb_serial_cancel.load(Ordering::Acquire);
        let fb_serial_res = evaluate_partitioned(
            &pool,
            &ctx,
            EvalInput::Range(0, total_records),
            &fb_serial_check,
            None,
            Some(&fb_serial_hook),
        );
        assert!(fb_serial_res.is_ok());
        assert_eq!(
            fb_p1_after_zero.load(Ordering::Acquire),
            0,
            "serial fallback partitions 1..N must stop immediately at step 0 after cancel"
        );
        drop(tickets);
        drop(held_dispatch);
        drop(serial_hook);
    }
}
