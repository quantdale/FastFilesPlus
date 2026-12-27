//! Panic/exception boundary for volume scan worker threads.

use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::IO::CancelIoEx;

use crate::volume_scanner::{ScanRunResult, scan_run_result_requires_connection_abort};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanWorkerExceptionKind {
    Panic,
}

/// Executes `work` inside `catch_unwind`. If `work` panics or returns an outcome
/// requiring connection abort (`TransportFailed` or `FailureAbortedConnection`),
/// sets `transport_failed`, cancels pending pipe I/O (`CancelIoEx`), and invokes
/// the diagnostic callback without ever emitting a false `ScanComplete`.
pub fn run_scan_worker_boundary<W, OnAbort, OnPanic>(
    pipe: BorrowedHandle<'_>,
    transport_failed: &AtomicBool,
    work: W,
    on_connection_abort: OnAbort,
    on_panic: OnPanic,
) where
    W: FnOnce() -> ScanRunResult,
    OnAbort: FnOnce(ScanRunResult),
    OnPanic: FnOnce(ScanWorkerExceptionKind),
{
    let pipe_handle = pipe.as_raw_handle();
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(outcome) => {
            if !scan_run_result_requires_connection_abort(outcome) {
                return;
            }
            transport_failed.store(true, Ordering::Release);
            // SAFETY: `pipe_handle` is valid and owned by the enclosing `ServiceConnection`.
            unsafe {
                let _ = CancelIoEx(pipe_handle, std::ptr::null());
            }
            let _ = catch_unwind(AssertUnwindSafe(|| on_connection_abort(outcome)));
        }
        Err(_) => {
            transport_failed.store(true, Ordering::Release);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                on_panic(ScanWorkerExceptionKind::Panic)
            }));
            // SAFETY: `pipe_handle` is valid and owned by the enclosing `ServiceConnection`.
            unsafe {
                let _ = CancelIoEx(pipe_handle, std::ptr::null());
            }
        }
    }
}
