//! Bounded background worker lanes with latest-request queues, explicit capacity and
//! retirement that never waits for a blocked native call (R4-R6), and the process-wide
//! pools that bound preview and image workers (H8-H10).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// Workers left behind by closed owners, process-wide, before new workers are refused.
///
/// One closed window retires at most the workers it was running, so the number of stranded
/// threads stays below this limit plus one window's workers.
pub const K_MAX_RETIRED_WORKERS: usize = 16;
/// How long a request may wait for a worker before it is settled as unavailable.
pub const K_WORKER_ADMISSION_TIMEOUT: Duration = Duration::from_secs(5);

/// Counts workers that outlived their owner. While the limit is reached no new worker
/// starts; capacity comes back as the stranded calls return.
#[derive(Debug)]
pub struct RetiredWorkerBudget {
    retired: AtomicUsize,
    limit: usize,
}

impl RetiredWorkerBudget {
    #[must_use]
    pub const fn new(limit: usize) -> Self {
        Self {
            retired: AtomicUsize::new(0),
            limit,
        }
    }

    /// The budget shared by every window in this process.
    #[must_use]
    pub fn process() -> Arc<Self> {
        static PROCESS: LazyLock<Arc<RetiredWorkerBudget>> =
            LazyLock::new(|| Arc::new(RetiredWorkerBudget::new(K_MAX_RETIRED_WORKERS)));
        Arc::clone(&PROCESS)
    }

    #[must_use]
    pub fn retired(&self) -> usize {
        self.retired.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn admits_new_worker(&self) -> bool {
        self.retired() < self.limit
    }

    pub fn retire(&self, workers: usize) {
        self.retired.fetch_add(workers, Ordering::AcqRel);
    }

    pub fn release(&self, workers: usize) {
        self.retired.fetch_sub(workers, Ordering::AcqRel);
    }
}

/// Starts a detached worker thread. Injectable so start failures can be tested.
pub type WorkerSpawner =
    Arc<dyn Fn(&str, Box<dyn FnOnce() + Send>) -> std::io::Result<()> + Send + Sync>;

#[derive(Clone)]
pub struct WorkerLifetimeConfig {
    pub budget: Arc<RetiredWorkerBudget>,
    pub spawner: WorkerSpawner,
}

impl Default for WorkerLifetimeConfig {
    fn default() -> Self {
        Self {
            budget: RetiredWorkerBudget::process(),
            spawner: Arc::new(|name, body| {
                std::thread::Builder::new()
                    .name(name.to_owned())
                    .spawn(body)
                    .map(drop)
            }),
        }
    }
}

/// Preview workers alive in this process, whether or not their window still exists.
pub const K_MAX_PREVIEW_WORKERS: usize = 16;
/// Icon and thumbnail workers alive in this process, counted the same way.
pub const K_MAX_IMAGE_WORKERS: usize = 16;
/// Gallery scans alive in this process, cancelled ones that have not ended yet included.
pub const K_MAX_GALLERY_SCANS: usize = 16;
/// Lookups of typed network paths alive in this process; one can take long if a server is away.
pub const K_MAX_PATH_LOOKUPS: usize = 8;
/// An image worker without work ends after this time, so that other windows can have its place.
pub const K_IMAGE_WORKER_IDLE: Duration =
    Duration::from_millis(if cfg!(test) { 200 } else { 5000 });

/// Admits detached workers up to a fixed number of live threads.
///
/// A worker holds its place from before it starts until its thread body has returned, so a
/// worker stuck in a native call counts for as long as it exists and one that finishes
/// gives its place back at once, whatever the others are doing. Owners keep no thread
/// handle and never join.
#[derive(Clone)]
pub struct WorkerPool {
    live: Arc<AtomicUsize>,
    limit: usize,
    spawner: WorkerSpawner,
}

struct WorkerPermit(Arc<AtomicUsize>);

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl WorkerPool {
    #[must_use]
    pub fn new(limit: usize, spawner: WorkerSpawner) -> Self {
        Self {
            live: Arc::new(AtomicUsize::new(0)),
            limit,
            spawner,
        }
    }

    /// The pool shared by every preview controller in this process.
    #[must_use]
    pub fn previews() -> Self {
        static POOL: LazyLock<WorkerPool> = LazyLock::new(|| {
            WorkerPool::new(
                K_MAX_PREVIEW_WORKERS,
                WorkerLifetimeConfig::default().spawner,
            )
        });
        POOL.clone()
    }

    /// The pool shared by every icon and thumbnail cache in this process.
    #[must_use]
    pub fn images() -> Self {
        static POOL: LazyLock<WorkerPool> = LazyLock::new(|| {
            WorkerPool::new(K_MAX_IMAGE_WORKERS, WorkerLifetimeConfig::default().spawner)
        });
        POOL.clone()
    }

    /// The pool of the Gallery's folder scans. They have their own, because scans held up by a
    /// network share would otherwise take the places of the icon workers.
    #[must_use]
    pub fn gallery_scans() -> Self {
        static POOL: LazyLock<WorkerPool> = LazyLock::new(|| {
            WorkerPool::new(K_MAX_GALLERY_SCANS, WorkerLifetimeConfig::default().spawner)
        });
        POOL.clone()
    }

    /// The pool of the lookups of typed network paths.
    #[must_use]
    pub fn path_lookups() -> Self {
        static POOL: LazyLock<WorkerPool> = LazyLock::new(|| {
            WorkerPool::new(K_MAX_PATH_LOOKUPS, WorkerLifetimeConfig::default().spawner)
        });
        POOL.clone()
    }

    #[must_use]
    pub fn live(&self) -> usize {
        self.live.load(Ordering::Acquire)
    }

    /// Starts `body` on its own thread. Returns `false`, holding no capacity, when the pool
    /// is full or the thread cannot be created.
    #[must_use]
    pub fn start(&self, name: &str, body: impl FnOnce() + Send + 'static) -> bool {
        if self
            .live
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |live| {
                (live < self.limit).then_some(live + 1)
            })
            .is_err()
        {
            return false;
        }
        let permit = WorkerPermit(Arc::clone(&self.live));
        (self.spawner)(
            name,
            Box::new(move || {
                let _permit = permit;
                body();
            }),
        )
        .is_ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneFailure {
    /// No worker could take the request.
    Unavailable,
    /// The worker unwound while running the request.
    Crashed,
}

type JobFn<J, R = ()> = Box<dyn Fn(&J) -> R + Send + Sync>;
type JobFailureFn<J> = Box<dyn Fn(&J, LaneFailure) + Send + Sync>;

pub(super) struct LaneHooks<J> {
    pub run: JobFn<J>,
    /// Whether the job is still the latest request of its pane.
    pub is_current: JobFn<J, bool>,
    /// Settles a job that will not produce a result.
    pub failed: JobFailureFn<J>,
}

struct LaneState<J> {
    pending: [Option<(J, Instant)>; 2],
    next_pane_rr: usize,
    running: Vec<(u64, J)>,
    next_run_id: u64,
    live: usize,
    shutdown: bool,
}

struct LaneShared<J> {
    state: Mutex<LaneState<J>>,
    cv: Condvar,
    hooks: LaneHooks<J>,
    name: &'static str,
    target: usize,
    max: usize,
    lifetime: WorkerLifetimeConfig,
}

/// A group of interchangeable workers serving the latest request of each of two panes.
///
/// A lane normally keeps `target` workers. A worker that is stuck on a superseded request
/// may be replaced, up to `max` workers in total. Workers that died are replaced when the
/// next request arrives.
pub(super) struct WorkerLane<J: Clone + Send + 'static> {
    shared: Arc<LaneShared<J>>,
}

impl<J: Clone + Send + 'static> WorkerLane<J> {
    pub(super) fn new(
        name: &'static str,
        target: usize,
        max: usize,
        lifetime: WorkerLifetimeConfig,
        hooks: LaneHooks<J>,
    ) -> Self {
        let shared = Arc::new(LaneShared {
            state: Mutex::new(LaneState {
                pending: [None, None],
                next_pane_rr: 0,
                running: Vec::new(),
                next_run_id: 0,
                live: 0,
                shutdown: false,
            }),
            cv: Condvar::new(),
            hooks,
            name,
            target,
            max: max.max(target),
            lifetime,
        });
        {
            let mut st = shared.state.lock();
            while st.live < target && shared.start_worker(&mut st) {}
        }
        Self { shared }
    }

    /// Queues `job` as the latest request of `pane`. When no worker exists and none can be
    /// started, the request is settled through `failed` before this returns.
    pub(super) fn submit(&self, pane: usize, job: J) {
        let refused = {
            let mut st = self.shared.state.lock();
            if st.shutdown {
                vec![job]
            } else {
                st.pending[pane.min(1)] = Some((job, Instant::now()));
                self.shared.ensure_capacity(&mut st);
                self.shared.cv.notify_one();
                st.take_unserviceable()
            }
        };
        self.shared.fail_all(&refused, LaneFailure::Unavailable);
    }

    pub(super) fn cancel_pending(&self, pane: usize) {
        let cancelled = self.shared.state.lock().pending[pane.min(1)].take();
        drop(cancelled);
    }

    /// Settles requests that have waited `max_wait` without a worker picking them up, as
    /// happens when every worker is blocked inside the operating system.
    pub(super) fn expire_unstarted(&self, now: Instant, max_wait: Duration) {
        let expired: Vec<J> = {
            let mut st = self.shared.state.lock();
            st.pending
                .iter_mut()
                .filter_map(|slot| {
                    slot.take_if(|(_, queued)| now.saturating_duration_since(*queued) >= max_wait)
                })
                .map(|(job, _)| job)
                .collect()
        };
        self.shared.fail_all(&expired, LaneFailure::Unavailable);
    }

    pub(super) fn live_workers(&self) -> usize {
        self.shared.state.lock().live
    }

    /// Stops the lane without waiting. Idle workers exit at once; a blocked worker keeps
    /// only its own references, counts against the retired budget, and exits on return.
    pub(super) fn shutdown(&self) {
        let mut st = self.shared.state.lock();
        if st.shutdown {
            return;
        }
        st.shutdown = true;
        st.pending = [None, None];
        self.shared.lifetime.budget.retire(st.live);
        self.shared.cv.notify_all();
    }
}

impl<J: Clone + Send + 'static> Drop for WorkerLane<J> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl<J> LaneState<J> {
    /// Pending requests that nothing can ever pick up.
    fn take_unserviceable(&mut self) -> Vec<J> {
        if self.live != 0 {
            return Vec::new();
        }
        self.pending
            .iter_mut()
            .filter_map(Option::take)
            .map(|(job, _)| job)
            .collect()
    }

    fn take_next(&mut self) -> Option<J> {
        let start = self.next_pane_rr & 1;
        for pane in [start, start ^ 1] {
            if let Some((job, _)) = self.pending[pane].take() {
                self.next_pane_rr = pane ^ 1;
                return Some(job);
            }
        }
        None
    }
}

impl<J: Clone + Send + 'static> LaneShared<J> {
    fn start_worker(self: &Arc<Self>, st: &mut LaneState<J>) -> bool {
        if !self.lifetime.budget.admits_new_worker() {
            return false;
        }
        let shared = Arc::clone(self);
        // The new thread first takes the state lock, so it cannot observe `live` early.
        let started = (self.lifetime.spawner)(self.name, Box::new(move || shared.work())).is_ok();
        if started {
            st.live += 1;
        }
        started
    }

    fn ensure_capacity(self: &Arc<Self>, st: &mut LaneState<J>) {
        let queued = st.pending.iter().flatten().count();
        while st.live - st.running.len() < queued {
            let stuck = st
                .running
                .iter()
                .filter(|(_, job)| !(self.hooks.is_current)(job))
                .count();
            if st.live >= (self.target + stuck).min(self.max) || !self.start_worker(st) {
                break;
            }
        }
    }

    fn fail_all(&self, jobs: &[J], failure: LaneFailure) {
        for job in jobs {
            (self.hooks.failed)(job, failure);
        }
    }

    fn worker_exited(&self, st: &mut LaneState<J>) {
        st.live -= 1;
        if st.shutdown {
            self.lifetime.budget.release(1);
        }
    }

    fn work(self: Arc<Self>) {
        loop {
            let (run_id, job) = {
                let mut st = self.state.lock();
                loop {
                    if st.shutdown {
                        self.worker_exited(&mut st);
                        return;
                    }
                    if let Some(job) = st.take_next() {
                        let run_id = st.next_run_id;
                        st.next_run_id += 1;
                        st.running.push((run_id, job.clone()));
                        break (run_id, job);
                    }
                    // A replaced worker that came back is no longer needed.
                    if st.live > self.target {
                        self.worker_exited(&mut st);
                        return;
                    }
                    self.cv.wait(&mut st);
                }
            };

            let completed = catch_unwind(AssertUnwindSafe(|| {
                if (self.hooks.is_current)(&job) {
                    (self.hooks.run)(&job);
                }
            }))
            .is_ok();

            let orphaned = {
                let mut st = self.state.lock();
                st.running.retain(|(id, _)| *id != run_id);
                if completed {
                    continue;
                }
                self.worker_exited(&mut st);
                if !st.shutdown {
                    self.ensure_capacity(&mut st);
                }
                st.take_unserviceable()
            };
            if (self.hooks.is_current)(&job) {
                (self.hooks.failed)(&job, LaneFailure::Crashed);
            }
            self.fail_all(&orphaned, LaneFailure::Unavailable);
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Holds callers of [`Gate::pass`] until it is opened. Opens on drop, so a failed
    /// assertion never strands a worker.
    #[derive(Default)]
    pub(crate) struct Gate {
        open: Mutex<bool>,
        cv: Condvar,
        entered: AtomicUsize,
    }

    impl Gate {
        pub(crate) fn pass(&self) {
            self.entered.fetch_add(1, Ordering::SeqCst);
            let mut open = self.open.lock();
            while !*open {
                self.cv.wait(&mut open);
            }
        }
        pub(crate) fn entered(&self) -> usize {
            self.entered.load(Ordering::SeqCst)
        }
        pub(crate) fn open(&self) {
            *self.open.lock() = true;
            self.cv.notify_all();
        }
    }

    pub(crate) struct OpenOnDrop(pub Arc<Gate>);
    impl Drop for OpenOnDrop {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    pub(crate) fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A lifetime config whose worker starts fail while `failing` is non-zero.
    pub(crate) fn lifetime_with_failures(
        budget_limit: usize,
        failing: &Arc<AtomicUsize>,
    ) -> WorkerLifetimeConfig {
        let failing = Arc::clone(failing);
        let real = WorkerLifetimeConfig::default().spawner;
        WorkerLifetimeConfig {
            budget: Arc::new(RetiredWorkerBudget::new(budget_limit)),
            spawner: Arc::new(move |name, body| {
                let left = failing.load(Ordering::SeqCst);
                if left > 0 {
                    failing.store(left - 1, Ordering::SeqCst);
                    return Err(std::io::Error::other("injected worker start failure"));
                }
                real(name, body)
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::test_support::{Gate, OpenOnDrop, lifetime_with_failures, wait_for};
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TestJob {
        pane: usize,
        id: u64,
        blocks: bool,
        panics: bool,
    }

    struct Fixture {
        lane: WorkerLane<TestJob>,
        latest: Arc<[AtomicU64; 2]>,
        ran: Arc<Mutex<Vec<u64>>>,
        failed: Arc<Mutex<Vec<(u64, LaneFailure)>>>,
        budget: Arc<RetiredWorkerBudget>,
        gate: Arc<Gate>,
        _open: OpenOnDrop,
    }

    fn fixture(target: usize, max: usize, lifetime: WorkerLifetimeConfig) -> Fixture {
        let latest = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let failed = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());
        let budget = Arc::clone(&lifetime.budget);
        let (l, r, f, g) = (
            Arc::clone(&latest),
            Arc::clone(&ran),
            Arc::clone(&failed),
            Arc::clone(&gate),
        );
        let lane = WorkerLane::new(
            "ff-test-lane",
            target,
            max,
            lifetime,
            LaneHooks {
                run: Box::new(move |job: &TestJob| {
                    if job.blocks {
                        g.pass();
                    }
                    assert!(!job.panics, "injected job panic");
                    r.lock().push(job.id);
                }),
                is_current: Box::new(move |job| l[job.pane].load(Ordering::SeqCst) == job.id),
                failed: Box::new(move |job, why| f.lock().push((job.id, why))),
            },
        );
        Fixture {
            lane,
            latest,
            ran,
            failed,
            budget,
            _open: OpenOnDrop(Arc::clone(&gate)),
            gate,
        }
    }

    impl Fixture {
        fn submit(&self, pane: usize, blocks: bool, panics: bool) -> u64 {
            let id = self.latest[pane].fetch_add(1, Ordering::SeqCst) + 1 + 1_000 * pane as u64;
            self.latest[pane].store(id, Ordering::SeqCst);
            self.lane.submit(
                pane,
                TestJob {
                    pane,
                    id,
                    blocks,
                    panics,
                },
            );
            id
        }
    }

    #[test]
    fn r4_failed_starts_settle_the_request_and_later_ones_recover() {
        let failing = Arc::new(AtomicUsize::new(usize::MAX));
        let dead = fixture(2, 4, lifetime_with_failures(16, &failing));
        assert_eq!(dead.lane.live_workers(), 0);
        let refused = dead.submit(0, false, false);
        assert_eq!(*dead.failed.lock(), [(refused, LaneFailure::Unavailable)]);

        failing.store(0, Ordering::SeqCst);
        let served = dead.submit(0, false, false);
        wait_for("the retried request", || dead.ran.lock().contains(&served));
        assert_eq!(dead.failed.lock().len(), 1);
    }

    #[test]
    fn r4_unwinding_worker_settles_its_job_once_and_is_replaced() {
        let fx = fixture(1, 2, lifetime_with_failures(16, &Arc::default()));
        for _ in 0..5 {
            let crashed = fx.submit(0, false, true);
            wait_for("the crash report", || {
                fx.failed.lock().contains(&(crashed, LaneFailure::Crashed))
            });
            let healthy = fx.submit(1, false, false);
            wait_for("the other pane", || fx.ran.lock().contains(&healthy));
        }
        assert_eq!(fx.failed.lock().len(), 5);
        wait_for("dead workers to be uncounted", || {
            fx.lane.live_workers() <= 1
        });
    }

    #[test]
    fn r4_crash_with_no_replacement_fails_the_waiting_request() {
        let failing = Arc::new(AtomicUsize::new(0));
        let fx = fixture(1, 1, lifetime_with_failures(16, &failing));
        // Pane 0 blocks, then panics; pane 1 is queued behind it.
        let first = fx.submit(0, true, true);
        wait_for("the first job", || fx.gate.entered() == 1);
        let waiting = fx.submit(1, false, false);
        failing.store(usize::MAX, Ordering::SeqCst);
        fx.gate.open();
        wait_for("both failures", || fx.failed.lock().len() == 2);
        let failed = fx.failed.lock();
        assert!(failed.contains(&(first, LaneFailure::Crashed)));
        assert!(failed.contains(&(waiting, LaneFailure::Unavailable)));
    }

    #[test]
    fn r6_superseded_blocked_workers_are_replaced_up_to_the_cap_then_expire() {
        let fx = fixture(2, 4, lifetime_with_failures(16, &Arc::default()));
        for n in 1..=4usize {
            fx.submit(0, true, false);
            wait_for("a worker to pick it up", || fx.gate.entered() == n);
        }
        assert_eq!(fx.lane.live_workers(), 4);
        let waiting = fx.submit(0, false, false);
        assert_eq!(fx.lane.live_workers(), 4, "the cap holds");
        fx.lane
            .expire_unstarted(Instant::now(), Duration::from_secs(5));
        assert!(fx.failed.lock().is_empty(), "not overdue yet");
        fx.lane.expire_unstarted(
            Instant::now() + Duration::from_secs(6),
            Duration::from_secs(5),
        );
        assert_eq!(*fx.failed.lock(), [(waiting, LaneFailure::Unavailable)]);

        fx.gate.open();
        wait_for("the surplus workers to leave", || {
            fx.lane.live_workers() == 2
        });
        let served = fx.submit(0, false, false);
        wait_for("service to resume", || fx.ran.lock().contains(&served));
    }

    #[test]
    fn r6_repeated_close_with_blocked_workers_is_prompt_bounded_and_recovers() {
        let budget = Arc::new(RetiredWorkerBudget::new(4));
        let lifetime = WorkerLifetimeConfig {
            budget: Arc::clone(&budget),
            ..Default::default()
        };
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(Arc::clone(&gate));
        let ran_after_close = Arc::new(AtomicUsize::new(0));
        let mut refused = 0usize;
        for _ in 0..12 {
            let (g, ran) = (Arc::clone(&gate), Arc::clone(&ran_after_close));
            let failures = Arc::new(AtomicUsize::new(0));
            let f = Arc::clone(&failures);
            let lane = WorkerLane::new(
                "ff-test-close",
                2,
                2,
                lifetime.clone(),
                LaneHooks {
                    run: Box::new(move |_: &usize| {
                        g.pass();
                        ran.fetch_add(1, Ordering::SeqCst);
                    }),
                    is_current: Box::new(|_| true),
                    failed: Box::new(move |_, _| {
                        f.fetch_add(1, Ordering::SeqCst);
                    }),
                },
            );
            let before = gate.entered();
            let live = lane.live_workers();
            lane.submit(0, 0);
            lane.submit(1, 1);
            if live == 0 {
                assert_eq!(failures.load(Ordering::SeqCst), 2);
                refused += 1;
            } else {
                wait_for("both workers to block", || gate.entered() == before + live);
            }
            let t = Instant::now();
            drop(lane);
            assert!(
                t.elapsed() < Duration::from_millis(500),
                "closing waited for a blocked worker"
            );
            assert!(budget.retired() <= 4 + 1, "retired {}", budget.retired());
        }
        assert_eq!(refused, 10, "the budget admits two closed owners");
        assert_eq!(gate.entered(), 4);
        gate.open();
        wait_for("the stranded workers to leave", || budget.retired() == 0);
        assert_eq!(ran_after_close.load(Ordering::SeqCst), 4);
        assert!(budget.admits_new_worker());
    }

    #[test]
    fn r6_idle_shutdown_releases_every_worker() {
        let fx = fixture(2, 4, lifetime_with_failures(16, &Arc::default()));
        fx.lane.shutdown();
        let late = fx.submit(0, false, false);
        wait_for("idle workers to leave", || fx.lane.live_workers() == 0);
        assert_eq!(fx.budget.retired(), 0);
        assert!(fx.ran.lock().is_empty());
        assert_eq!(*fx.failed.lock(), [(late, LaneFailure::Unavailable)]);
    }
}
