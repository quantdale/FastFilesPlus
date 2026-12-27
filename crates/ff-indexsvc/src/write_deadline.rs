//! Bounded-deadline frame writes for service connections and worker threads.

use std::os::windows::io::BorrowedHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ff_ipc::pipe_framing::write_frame_overlapped;

/// Absolute deadline per outbound service frame write (`5000 ms`).
pub const K_WRITE_DEADLINE: Duration = Duration::from_millis(5000);

/// Writes a framed message to `pipe` with a `K_WRITE_DEADLINE` timeout.
/// Sets `transport_failed` on failure so the control loop tears down the stream.
pub fn write_frame_with_deadline(
    pipe: BorrowedHandle<'_>,
    message_type: u16,
    payload: &[u8],
    transport_failed: Option<&AtomicBool>,
) -> bool {
    if let Some(flag) = transport_failed
        && flag.load(Ordering::Acquire)
    {
        return false;
    }
    let deadline = Instant::now() + K_WRITE_DEADLINE;
    let written = write_frame_overlapped(&pipe, message_type, payload, None, Some(deadline));
    if !written && let Some(flag) = transport_failed {
        flag.store(true, Ordering::Release);
    }
    written
}

/// Writes an empty-payload framed message to `pipe` with `K_WRITE_DEADLINE`.
pub fn write_empty_frame_with_deadline(
    pipe: BorrowedHandle<'_>,
    message_type: u16,
    transport_failed: Option<&AtomicBool>,
) -> bool {
    write_frame_with_deadline(pipe, message_type, &[], transport_failed)
}
