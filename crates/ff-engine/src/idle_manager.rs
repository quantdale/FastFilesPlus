//! Idle-timeout manager for store maintenance and privileged connection drop/reconnect.

use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

const K_PRODUCTION_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const K_TESTING_CHECK_INTERVAL: Duration = Duration::from_millis(10);

struct IdleState {
    last_activity: Instant,
    ui_connected: bool,
    dropped_for_idle: bool,
    maintenance_in_flight: bool,
    drop_in_flight: bool,
    reconnect_pending: bool,
    activity_generation: u64,
    running: bool,
    idle_timeout: Duration,
    on_idle_timeout: Option<Arc<dyn Fn() + Send + Sync>>,
    on_idle_drop: Option<Arc<dyn Fn() + Send + Sync>>,
    on_reconnect_needed: Option<Arc<dyn Fn() + Send + Sync>>,
}

struct Shared {
    state: Mutex<IdleState>,
    cv: Condvar,
    check_interval: Duration,
}

/// Manages idle maintenance and voluntary drop/reconnect of the privileged connection
/// with epoch + in-flight race protection.
pub struct IdleManager {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for IdleManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for IdleManager {
    fn drop(&mut self) {
        self.stop();
    }
}

impl IdleManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_check_interval(K_PRODUCTION_CHECK_INTERVAL)
    }

    #[must_use]
    pub fn new_for_testing() -> Self {
        Self::with_check_interval(K_TESTING_CHECK_INTERVAL)
    }

    fn with_check_interval(check_interval: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(IdleState {
                    last_activity: Instant::now(),
                    ui_connected: false,
                    dropped_for_idle: false,
                    maintenance_in_flight: false,
                    drop_in_flight: false,
                    reconnect_pending: false,
                    activity_generation: 0,
                    running: false,
                    idle_timeout: Duration::ZERO,
                    on_idle_timeout: None,
                    on_idle_drop: None,
                    on_reconnect_needed: None,
                }),
                cv: Condvar::new(),
                check_interval,
            }),
            thread: Mutex::new(None),
        }
    }

    pub fn start<F1, F2, F3>(
        &self,
        idle_timeout: Duration,
        on_idle_timeout: F1,
        on_idle_drop: F2,
        on_reconnect_needed: F3,
    ) where
        F1: Fn() + Send + Sync + 'static,
        F2: Fn() + Send + Sync + 'static,
        F3: Fn() + Send + Sync + 'static,
    {
        self.stop();
        {
            let mut state = self.shared.state.lock();
            state.idle_timeout = idle_timeout;
            state.on_idle_timeout = Some(Arc::new(on_idle_timeout));
            state.on_idle_drop = Some(Arc::new(on_idle_drop));
            state.on_reconnect_needed = Some(Arc::new(on_reconnect_needed));
            state.last_activity = Instant::now();
            state.dropped_for_idle = false;
            state.drop_in_flight = false;
            state.maintenance_in_flight = false;
            state.reconnect_pending = false;
            state.running = true;
        }
        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name("ff-idle-mgr".to_owned())
            .spawn(move || monitor_loop(&shared))
            .ok();
        *self.thread.lock() = handle;
    }

    pub fn stop(&self) {
        {
            let mut state = self.shared.state.lock();
            if !state.running {
                return;
            }
            state.running = false;
        }
        self.shared.cv.notify_all();
        if let Some(handle) = self.thread.lock().take() {
            let _ = handle.join();
        }
    }

    pub fn notify_activity(&self) {
        let reconnect_cb = {
            let mut state = self.shared.state.lock();
            state.last_activity = Instant::now();
            state.activity_generation = state.activity_generation.wrapping_add(1);
            if state.dropped_for_idle {
                if state.drop_in_flight {
                    state.reconnect_pending = true;
                    None
                } else {
                    state.dropped_for_idle = false;
                    state.on_reconnect_needed.clone()
                }
            } else {
                None
            }
        };
        if let Some(cb) = reconnect_cb {
            cb();
        }
    }

    pub fn set_ui_connected(&self, connected: bool) {
        let reconnect_cb = {
            let mut state = self.shared.state.lock();
            state.ui_connected = connected;
            state.last_activity = Instant::now();
            if connected {
                state.activity_generation = state.activity_generation.wrapping_add(1);
                if state.dropped_for_idle {
                    if state.drop_in_flight {
                        state.reconnect_pending = true;
                        None
                    } else {
                        state.dropped_for_idle = false;
                        state.on_reconnect_needed.clone()
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(cb) = reconnect_cb {
            cb();
        }
    }

    pub fn notify_active_clients(&self, active_client_count: usize) {
        self.set_ui_connected(active_client_count > 0);
    }
}

fn monitor_loop(shared: &Shared) {
    let mut state = shared.state.lock();
    while state.running {
        let _ = shared.cv.wait_for(&mut state, shared.check_interval);
        if !state.running {
            break;
        }

        let idle_for = state.last_activity.elapsed();
        if !state.ui_connected
            && !state.dropped_for_idle
            && !state.maintenance_in_flight
            && idle_for >= state.idle_timeout
        {
            state.maintenance_in_flight = true;
            let epoch = state.activity_generation;
            let timeout_cb = state.on_idle_timeout.clone();
            parking_lot::MutexGuard::unlocked(&mut state, || {
                if let Some(cb) = timeout_cb {
                    cb();
                }
            });
            state.maintenance_in_flight = false;

            if state.running
                && !state.ui_connected
                && state.activity_generation == epoch
                && !state.dropped_for_idle
            {
                state.dropped_for_idle = true;
                state.drop_in_flight = true;
                let drop_cb = state.on_idle_drop.clone();
                parking_lot::MutexGuard::unlocked(&mut state, || {
                    if let Some(cb) = drop_cb {
                        cb();
                    }
                });
                state.drop_in_flight = false;

                if state.running && state.reconnect_pending {
                    state.reconnect_pending = false;
                    state.dropped_for_idle = false;
                    let reconnect_cb = state.on_reconnect_needed.clone();
                    parking_lot::MutexGuard::unlocked(&mut state, || {
                        if let Some(cb) = reconnect_cb {
                            cb();
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn idle_drop_invoked_on_timeout_and_reconnect_on_activity() {
        let mgr = IdleManager::new_for_testing();
        let maint_calls = Arc::new(AtomicUsize::new(0));
        let drop_calls = Arc::new(AtomicUsize::new(0));
        let reconnect_calls = Arc::new(AtomicUsize::new(0));

        let m = Arc::clone(&maint_calls);
        let d = Arc::clone(&drop_calls);
        let r = Arc::clone(&reconnect_calls);

        mgr.start(
            Duration::from_millis(25),
            move || {
                m.fetch_add(1, Ordering::Relaxed);
            },
            move || {
                d.fetch_add(1, Ordering::Relaxed);
            },
            move || {
                r.fetch_add(1, Ordering::Relaxed);
            },
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while drop_calls.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(drop_calls.load(Ordering::Acquire) >= 1);
        assert!(maint_calls.load(Ordering::Acquire) >= 1);

        mgr.notify_activity();
        assert!(reconnect_calls.load(Ordering::Acquire) >= 1);
        mgr.stop();
    }
}
