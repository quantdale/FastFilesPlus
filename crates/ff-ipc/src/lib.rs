//! Hardened Windows named-pipe framing, overlapped I/O cancellation, and listener.

pub mod handle;
pub mod pipe_framing;
pub mod pipe_listener;

pub use handle::{EventGuard, OwnedHandle};
pub use pipe_framing::{
    FrameReadStatus, PipeFraming, ReceivedFrame, read_frame, read_frame_detailed,
    read_frame_detailed_with_validator, read_frame_overlapped, read_frame_overlapped_detailed,
    read_frame_overlapped_detailed_with_validator, reap_quarantined_operations, write_frame,
    write_frame_empty, write_frame_overlapped, write_frame_overlapped_empty,
    write_frame_overlapped_result,
};
pub use pipe_listener::{DEFAULT_MAX_CONCURRENT_CONNECTIONS, PipeListener, PipeListenerError};
