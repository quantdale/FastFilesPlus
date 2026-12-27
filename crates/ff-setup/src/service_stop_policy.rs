//! Pure constants and decision policy for bounded service stop wait and
//! `ERROR_SERVICE_MARKED_FOR_DELETE` create retries.

use windows_sys::Win32::Foundation::ERROR_SERVICE_MARKED_FOR_DELETE;
use windows_sys::Win32::System::Services::SERVICE_STOPPED;

/// Maximum wait time for a stopping service to reach `SERVICE_STOPPED` (30 s).
pub const SERVICE_STOP_TIMEOUT_MS: u64 = 30_000;

/// Poll interval while waiting for `SERVICE_STOPPED` (200 ms).
pub const SERVICE_STOP_POLL_INTERVAL_MS: u32 = 200;

/// Retry budget for `CreateServiceW` when encountering `ERROR_SERVICE_MARKED_FOR_DELETE` (5 s).
pub const MARKED_FOR_DELETE_RETRY_MS: u64 = 5_000;

/// Sleep interval between `CreateServiceW` retries (250 ms).
pub const MARKED_FOR_DELETE_RETRY_INTERVAL_MS: u32 = 250;

/// Returns `true` if polling should continue while stopping the service.
pub const fn should_keep_waiting_for_service_stop(current_state: u32, elapsed_ms: u64) -> bool {
    current_state != SERVICE_STOPPED && elapsed_ms < SERVICE_STOP_TIMEOUT_MS
}

/// Returns `true` if `CreateServiceW` failed with `ERROR_SERVICE_MARKED_FOR_DELETE`.
pub const fn is_retryable_create_error(error: u32) -> bool {
    error == ERROR_SERVICE_MARKED_FOR_DELETE
}
