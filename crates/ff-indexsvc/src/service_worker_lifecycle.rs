//! Worker thread tracking and synchronous-I/O cancellation for scan and journal workers.

use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
use windows_sys::Win32::System::IO::CancelSynchronousIo;

pub struct ActiveWorker {
    pub volume_id: u32,
    pub stop_flag: Arc<AtomicBool>,
    pub thread: Option<JoinHandle<()>>,
}

/// Signals `stop_flag` and requests synchronous Win32 I/O cancellation via `CancelSynchronousIo`.
pub fn request_worker_stop(worker: &ActiveWorker) -> bool {
    worker.stop_flag.store(true, Ordering::Release);
    let Some(ref handle) = worker.thread else {
        return true;
    };
    if handle.is_finished() {
        return true;
    }
    // SAFETY: `handle.as_raw_handle()` is the live Win32 thread handle owned by `JoinHandle`.
    let ok = unsafe { CancelSynchronousIo(handle.as_raw_handle()) };
    if ok != 0 {
        return true;
    }
    // SAFETY: Thread-local `GetLastError` read.
    unsafe { GetLastError() == ERROR_NOT_FOUND }
}

/// Requests stop and joins any active worker matching `volume_id`.
pub fn stop_and_join(workers: &mut Vec<ActiveWorker>, volume_id: u32) {
    if let Some(pos) = workers.iter().position(|w| w.volume_id == volume_id) {
        let mut worker = workers.remove(pos);
        let _ = request_worker_stop(&worker);
        if let Some(handle) = worker.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Requests stop on all active workers first, then joins every thread.
pub fn stop_and_join_all(workers: &mut Vec<ActiveWorker>) {
    for worker in workers.iter() {
        let _ = request_worker_stop(worker);
    }
    for mut worker in workers.drain(..) {
        if let Some(handle) = worker.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Joins and removes any workers whose thread has already finished.
pub fn reap_finished_workers(workers: &mut Vec<ActiveWorker>) -> Vec<u32> {
    let mut reaped = Vec::new();
    let mut i = 0usize;
    while i < workers.len() {
        let is_done = workers[i]
            .thread
            .as_ref()
            .is_none_or(JoinHandle::is_finished);
        if is_done {
            let mut worker = workers.remove(i);
            reaped.push(worker.volume_id);
            if let Some(handle) = worker.thread.take() {
                let _ = handle.join();
            }
        } else {
            i += 1;
        }
    }
    reaped
}
