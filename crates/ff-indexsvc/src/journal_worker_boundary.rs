//! Panic/failure boundary for USN journal reader worker threads.

use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

use ff_protocol::commands::{JournalResumeInvalidPayload, MessageType, VolumeId};
use ff_protocol::version::ProtocolVersion;
use parking_lot::Mutex;
use windows_sys::Win32::System::IO::CancelIoEx;

use crate::connection_registry::{ConnectionId, ConnectionRegistry};
use crate::usn_journal_reader::JournalStreamOutcome;
use crate::write_deadline::write_frame_with_deadline;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalWorkerSignal {
    /// Worker stopped intentionally via cancellation.
    Cancelled,
    /// Sent `JournalResumeInvalid` to a v2+ peer to isolate recovery to this volume.
    NotifiedResumeInvalid(JournalStreamOutcome),
    /// Signaled connection-wide abort (transport failure, legacy v1 peer, or notify write error).
    AbortedConnection(JournalStreamOutcome),
    /// Worker panicked; lease was released and peer was notified (or connection aborted).
    Panicked { notified_peer: bool },
}

struct LeaseReleaseGuard<'a> {
    registry: &'a ConnectionRegistry,
    connection_id: ConnectionId,
    volume_id: VolumeId,
    lease_token: u64,
}

impl Drop for LeaseReleaseGuard<'_> {
    fn drop(&mut self) {
        let _ = self.registry.release_usn_journal_lease(
            self.connection_id,
            self.volume_id,
            self.lease_token,
        );
    }
}

/// Runs a USN journal worker inside `catch_unwind`, always releasing its registry lease on
/// exit or panic and signaling any unexpected termination to the engine through either
/// per-volume `JournalResumeInvalid` (v2+) or controlled connection abort (v1 / transport fault).
#[allow(clippy::too_many_arguments)]
pub fn run_journal_worker_boundary<W, OnSignal>(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    registry: &ConnectionRegistry,
    connection_id: ConnectionId,
    volume_id: VolumeId,
    lease_token: u64,
    negotiated_version: ProtocolVersion,
    stop_flag: &AtomicBool,
    transport_failed: &AtomicBool,
    work: W,
    on_signal: OnSignal,
) -> JournalWorkerSignal
where
    W: FnOnce() -> JournalStreamOutcome,
    OnSignal: FnOnce(JournalWorkerSignal),
{
    let _lease_guard = LeaseReleaseGuard {
        registry,
        connection_id,
        volume_id,
        lease_token,
    };
    let pipe_handle = pipe.as_raw_handle();

    let abort_connection = || {
        transport_failed.store(true, Ordering::Release);
        // SAFETY: `pipe_handle` is valid and owned by the enclosing `ServiceConnection`.
        unsafe {
            let _ = CancelIoEx(pipe_handle, std::ptr::null());
        }
    };

    let try_notify_v2_resume_invalid = || -> bool {
        if negotiated_version.major < 2 {
            return false;
        }
        let payload = JournalResumeInvalidPayload { volume_id }.to_le_bytes();
        let _guard = write_mutex.lock();
        if transport_failed.load(Ordering::Acquire) {
            return false;
        }
        write_frame_with_deadline(
            pipe,
            MessageType::JournalResumeInvalid.to_u16(),
            &payload,
            Some(transport_failed),
        )
    };

    let signal = match catch_unwind(AssertUnwindSafe(work)) {
        Ok(JournalStreamOutcome::Cancelled) => JournalWorkerSignal::Cancelled,
        Ok(JournalStreamOutcome::TransportFailed) => {
            if stop_flag.load(Ordering::Acquire) {
                JournalWorkerSignal::Cancelled
            } else {
                abort_connection();
                JournalWorkerSignal::AbortedConnection(JournalStreamOutcome::TransportFailed)
            }
        }
        Ok(
            outcome @ (JournalStreamOutcome::ResumePositionInvalid
            | JournalStreamOutcome::SetupFailed
            | JournalStreamOutcome::ReadFailed
            | JournalStreamOutcome::ParseFailed),
        ) => {
            if stop_flag.load(Ordering::Acquire) {
                JournalWorkerSignal::Cancelled
            } else if transport_failed.load(Ordering::Acquire) {
                abort_connection();
                JournalWorkerSignal::AbortedConnection(outcome)
            } else if try_notify_v2_resume_invalid() {
                JournalWorkerSignal::NotifiedResumeInvalid(outcome)
            } else {
                abort_connection();
                JournalWorkerSignal::AbortedConnection(outcome)
            }
        }
        Err(_) => {
            let notified_peer = if !stop_flag.load(Ordering::Acquire)
                && !transport_failed.load(Ordering::Acquire)
                && try_notify_v2_resume_invalid()
            {
                true
            } else {
                if !stop_flag.load(Ordering::Acquire) {
                    abort_connection();
                }
                false
            };
            JournalWorkerSignal::Panicked { notified_peer }
        }
    };

    // Release the lease explicitly before invoking any diagnostic callback so callers
    // observing the callback see the retired registry state immediately.
    drop(_lease_guard);
    let _ = catch_unwind(AssertUnwindSafe(|| on_signal(signal)));
    signal
}
