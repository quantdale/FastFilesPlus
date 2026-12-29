//! Derives storage tree classifications off the UI thread, once per tree and rules (S9).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ff_ui_core::storage::{
    StorageCategoryRuleset, StorageClassification, StorageTree, StorageTreePayload,
};
use parking_lot::Mutex;

use crate::shell::worker_lane::{WorkerLifetimeConfig, WorkerSpawner};

/// Finished classifications kept for trees that are still in memory.
const K_MAX_RETAINED: usize = 4;
const K_FIRST_RETRY: Duration = Duration::from_millis(250);
const K_MAX_RETRY: Duration = Duration::from_secs(5);

/// Called on the worker thread after every settled job.
pub(crate) type ClassificationWake = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, PartialEq)]
struct Key {
    payload: StorageTreePayload,
    revision: u64,
}

struct Job {
    key: Key,
    tree: Arc<StorageTree>,
    ruleset: Arc<StorageCategoryRuleset>,
    use_allocated: bool,
}

#[derive(Default)]
struct State {
    pending: Option<Job>,
    running: Option<Key>,
    /// Newest last.
    finished: VecDeque<(Key, StorageClassification)>,
    worker_live: bool,
    completed: u64,
    failures: u32,
    retry_at: Option<Instant>,
    wake: Option<ClassificationWake>,
    #[cfg(test)]
    before_job: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl State {
    fn record_failure(&mut self) {
        self.failures = self.failures.saturating_add(1);
        let wait = K_FIRST_RETRY.saturating_mul(1 << self.failures.min(6).saturating_sub(1));
        self.retry_at = Some(Instant::now() + wait.min(K_MAX_RETRY));
    }
}

/// Serves the latest classification request. A newer request replaces one that has not
/// started. The worker exits when there is nothing left to do.
pub(crate) struct StorageClassifier {
    state: Arc<Mutex<State>>,
    spawner: WorkerSpawner,
}

impl Default for StorageClassifier {
    fn default() -> Self {
        Self::new(WorkerLifetimeConfig::default().spawner)
    }
}

impl Drop for StorageClassifier {
    fn drop(&mut self) {
        let mut st = self.state.lock();
        let dropped = st.pending.take();
        st.wake = None;
        drop(st);
        drop(dropped);
    }
}

impl StorageClassifier {
    pub(crate) fn new(spawner: WorkerSpawner) -> Self {
        Self {
            state: Arc::default(),
            spawner,
        }
    }

    pub(crate) fn set_wake(&self, wake: ClassificationWake) {
        self.state.lock().wake = Some(wake);
    }

    /// Returns the classification of `tree` under `ruleset`, or makes sure it is being
    /// derived. Repeating a request is cheap; after a failure it starts again only once the
    /// retry delay has passed.
    pub(crate) fn request(
        &self,
        tree: &Arc<StorageTree>,
        ruleset: &Arc<StorageCategoryRuleset>,
        use_allocated: bool,
    ) -> Option<StorageClassification> {
        let key = Key {
            payload: StorageTreePayload::of(tree),
            revision: ruleset.revision(),
        };
        let superseded;
        {
            let mut st = self.state.lock();
            st.finished.retain(|(k, _)| k.payload.is_alive());
            if let Some((_, found)) = st.finished.iter().find(|(k, _)| *k == key) {
                return Some(found.clone());
            }
            if st.pending.as_ref().is_some_and(|j| j.key == key) {
                return None;
            }
            if st.running.as_ref() == Some(&key) {
                superseded = st.pending.take();
                drop(st);
                drop(superseded);
                return None;
            }
            if st.retry_at.is_some_and(|at| Instant::now() < at) {
                return None;
            }
            superseded = st.pending.replace(Job {
                key,
                tree: Arc::clone(tree),
                ruleset: Arc::clone(ruleset),
                use_allocated,
            });
            if st.worker_live {
                drop(st);
                drop(superseded);
                return None;
            }
            st.worker_live = true;
        }
        drop(superseded);

        let state = Arc::clone(&self.state);
        let started = (self.spawner)("ff-storage-classify", Box::new(move || Self::run(&state)));
        if started.is_err() {
            let mut st = self.state.lock();
            st.worker_live = false;
            st.record_failure();
            let refused = st.pending.take();
            drop(st);
            drop(refused);
        }
        None
    }

    /// Forgets a request that has not started.
    pub(crate) fn cancel_pending(&self) {
        let dropped = self.state.lock().pending.take();
        drop(dropped);
    }

    /// Classifications derived so far.
    pub(crate) fn completed(&self) -> u64 {
        self.state.lock().completed
    }

    fn run(state: &Mutex<State>) {
        loop {
            let job = {
                let mut st = state.lock();
                let Some(job) = st.pending.take() else {
                    st.worker_live = false;
                    return;
                };
                st.running = Some(job.key.clone());
                job
            };
            #[cfg(test)]
            let before_job = state.lock().before_job.clone();
            let derived = catch_unwind(AssertUnwindSafe(|| {
                #[cfg(test)]
                if let Some(hook) = before_job {
                    hook();
                }
                job.tree.classify(&job.ruleset, job.use_allocated)
            }));
            let Job { key, tree, .. } = job;
            // The last owner of a large tree must not free it under the lock.
            drop(tree);
            let wake = {
                let mut st = state.lock();
                st.running = None;
                match derived {
                    Ok(classification) => {
                        st.completed += 1;
                        st.failures = 0;
                        st.retry_at = None;
                        while st.finished.len() >= K_MAX_RETAINED {
                            st.finished.pop_front();
                        }
                        st.finished.push_back((key, classification));
                    }
                    Err(_) => st.record_failure(),
                }
                st.wake.clone()
            };
            if let Some(wake) = wake {
                wake();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_job(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.state.lock().before_job = hook;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::shell::worker_lane::test_support::{
        Gate, OpenOnDrop, lifetime_with_failures, wait_for,
    };

    fn tree() -> Arc<StorageTree> {
        let mut tree = StorageTree::new();
        tree.intern_extension(".pdf");
        Arc::new(tree)
    }

    fn rules(revision: u64) -> Arc<StorageCategoryRuleset> {
        Arc::new(StorageCategoryRuleset::from_settings(
            &[("Mine".to_owned(), ".pdf".to_owned())],
            revision,
        ))
    }

    #[test]
    fn s9_superseded_requests_never_run_and_repeats_derive_once() {
        let classifier = StorageClassifier::default();
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(Arc::clone(&gate));
        let hook = Arc::clone(&gate);
        classifier.set_before_job(Some(Arc::new(move || hook.pass())));
        let tree = tree();
        assert!(classifier.request(&tree, &rules(1), false).is_none());
        wait_for("the first job", || gate.entered() == 1);
        for revision in 2..=20 {
            assert!(classifier.request(&tree, &rules(revision), false).is_none());
        }
        gate.open();
        for _ in 0..50 {
            wait_for("the last rules", || {
                classifier.request(&tree, &rules(20), false).is_some()
            });
        }
        let found = classifier.request(&tree, &rules(20), false).unwrap();
        assert_eq!(found.ruleset_revision, 20);
        assert_eq!(classifier.completed(), 2);
    }

    #[test]
    fn s9_failed_start_and_crash_are_retried_without_a_new_tree() {
        let failing = Arc::new(AtomicUsize::new(1));
        let classifier = StorageClassifier::new(lifetime_with_failures(4, &failing).spawner);
        let crashes = Arc::new(AtomicUsize::new(1));
        let left = Arc::clone(&crashes);
        classifier.set_before_job(Some(Arc::new(move || {
            assert!(left.swap(0, Ordering::SeqCst) == 0, "injected crash");
        })));
        let (tree, rules) = (tree(), rules(1));
        assert!(classifier.request(&tree, &rules, false).is_none());
        assert_eq!(failing.load(Ordering::SeqCst), 0);
        // Repeats inside the delay do not start anything.
        for _ in 0..100 {
            assert!(classifier.request(&tree, &rules, false).is_none());
        }
        assert_eq!(crashes.load(Ordering::SeqCst), 1);
        wait_for("recovery", || {
            classifier.request(&tree, &rules, false).is_some()
        });
        assert_eq!(classifier.completed(), 1);
    }

    #[test]
    fn s9_finished_work_does_not_keep_a_tree_alive() {
        let classifier = StorageClassifier::default();
        let tree = tree();
        let rules = rules(1);
        wait_for("classification", || {
            classifier.request(&tree, &rules, false).is_some()
        });
        assert_eq!(Arc::strong_count(&tree), 1);
    }
}
