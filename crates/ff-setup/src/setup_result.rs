//! Structured result and error types for setup and lifecycle operations.

use thiserror::Error;
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GetLastError};

/// Result of a Win32 setup operation preserving the exact `DWORD` Win32/HRESULT code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupResult {
    pub success: bool,
    pub error_code: u32,
}

impl SetupResult {
    /// Constructs a successful result (`ERROR_SUCCESS`).
    pub const fn ok() -> Self {
        Self {
            success: true,
            error_code: ERROR_SUCCESS,
        }
    }

    /// Captures the calling thread's `GetLastError()` code as a failure result.
    pub fn from_last_error() -> Self {
        // SAFETY: `GetLastError` reads thread-local Win32 error state with no preconditions.
        let code = unsafe { GetLastError() };
        Self::failure(code)
    }

    /// Constructs a failure result with an explicit Win32 or HRESULT error code.
    pub const fn failure(error_code: u32) -> Self {
        Self {
            success: false,
            error_code,
        }
    }

    /// Converts to `Result<(), SetupError>`.
    pub fn into_result(self) -> Result<(), SetupError> {
        if self.success {
            Ok(())
        } else {
            Err(SetupError::Win32 {
                code: self.error_code,
            })
        }
    }
}

/// Idiomatic Rust error wrapper over `SetupResult`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SetupError {
    #[error("setup operation failed with Win32/HRESULT code 0x{code:08X} ({code})")]
    Win32 { code: u32 },
}

impl From<SetupResult> for Result<(), SetupError> {
    fn from(value: SetupResult) -> Self {
        value.into_result()
    }
}
