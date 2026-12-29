//! Tells a stuck shutdown from a slow one. Every step gets its own time limit, so an engine
//! that is still getting on with its work is not ended halfway through it.

use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

struct State {
    deadline: Instant,
    finished: bool,
}

pub struct TeardownDeadline {
    state: Mutex<State>,
    changed: Condvar,
}

impl TeardownDeadline {
    #[must_use]
    pub fn new(first_step: Duration) -> Self {
        Self {
            state: Mutex::new(State {
                deadline: Instant::now() + first_step,
                finished: false,
            }),
            changed: Condvar::new(),
        }
    }

    /// Starts the next step, which must end within `limit`.
    pub fn begin_step(&self, limit: Duration) {
        self.state.lock().deadline = Instant::now() + limit;
        self.changed.notify_all();
    }

    pub fn finish(&self) {
        self.state.lock().finished = true;
        self.changed.notify_all();
    }

    /// Returns `true` once a step has overrun its limit, or `false` once everything finished.
    #[must_use]
    pub fn wait_until_stuck(&self) -> bool {
        let mut state = self.state.lock();
        loop {
            if state.finished {
                return false;
            }
            let deadline = state.deadline;
            if Instant::now() >= deadline {
                return true;
            }
            let _ = self.changed.wait_until(&mut state, deadline);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TeardownDeadline;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn a_step_that_overruns_is_reported_as_stuck() {
        assert!(TeardownDeadline::new(Duration::from_millis(20)).wait_until_stuck());
        let later = TeardownDeadline::new(Duration::from_secs(60));
        later.begin_step(Duration::from_millis(20));
        assert!(later.wait_until_stuck());
    }

    #[test]
    fn a_shutdown_that_keeps_moving_may_outlast_a_single_limit() {
        let deadline = Arc::new(TeardownDeadline::new(Duration::from_millis(20)));
        deadline.begin_step(Duration::from_secs(60));
        let watched = Arc::clone(&deadline);
        let watcher = thread::spawn(move || watched.wait_until_stuck());
        thread::sleep(Duration::from_millis(60));
        deadline.begin_step(Duration::from_secs(60));
        assert!(!watcher.is_finished());
        deadline.finish();
        assert!(!watcher.join().expect("watcher"));
    }
}
