//! RAII drop guards for Win32 kernel handles and events.

use std::fmt;
use std::mem::ManuallyDrop;
use std::os::windows::io::{
    AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle as StdOwnedHandle, RawHandle,
};
use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_EVENT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, ResetEvent, SetEvent, WaitForSingleObject,
};

/// RAII owner for a valid Win32 `HANDLE` (never null and never `INVALID_HANDLE_VALUE`).
pub struct OwnedHandle {
    raw: HANDLE,
}

// SAFETY: Win32 kernel handles are process-global tokens that can be safely sent
// across threads and closed or cancelled (`CancelIoEx`) from any thread.
unsafe impl Send for OwnedHandle {}
// SAFETY: Sharing `&OwnedHandle` only exposes the immutable numeric handle value
// for thread-safe kernel operations (e.g. `CancelIoEx`, `DuplicateHandle`, waits).
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Wraps an existing Win32 `HANDLE`, returning `None` if it is null or `INVALID_HANDLE_VALUE`.
    ///
    /// # Safety
    ///
    /// If `raw` is valid (non-null and not `INVALID_HANDLE_VALUE`), the caller must
    /// transfer sole ownership of that handle to this `OwnedHandle` so no other
    /// owner closes it while this guard is alive.
    #[must_use]
    pub unsafe fn from_raw(raw: HANDLE) -> Option<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self { raw })
        }
    }

    /// Returns the underlying raw Win32 `HANDLE`.
    #[must_use]
    pub const fn as_raw(&self) -> HANDLE {
        self.raw
    }

    /// Consumes this guard and returns the raw `HANDLE` without closing it.
    #[must_use]
    pub fn into_raw(self) -> HANDLE {
        let this = ManuallyDrop::new(self);
        this.raw
    }

    /// Duplicates this handle within the current process with `DUPLICATE_SAME_ACCESS`.
    pub fn duplicate_same_access(&self) -> Result<Self, u32> {
        let mut duplicated: HANDLE = ptr::null_mut();
        // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle, `self.raw` is a
        // valid handle owned by `self`, and `duplicated` is a valid out-pointer.
        let ok = unsafe {
            let current = GetCurrentProcess();
            DuplicateHandle(
                current,
                self.raw,
                current,
                &raw mut duplicated,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }
        // SAFETY: `DuplicateHandle` succeeded and returned a newly owned handle.
        unsafe { Self::from_raw(duplicated) }.ok_or(0)
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.raw.is_null() && self.raw != INVALID_HANDLE_VALUE {
            // SAFETY: `self` holds sole ownership of a valid Win32 handle.
            unsafe {
                let _ = CloseHandle(self.raw);
            }
        }
    }
}

impl fmt::Debug for OwnedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OwnedHandle")
            .field(&(self.raw as usize))
            .finish()
    }
}

impl AsRawHandle for OwnedHandle {
    fn as_raw_handle(&self) -> RawHandle {
        self.raw
    }
}

impl AsHandle for OwnedHandle {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        // SAFETY: `self.raw` is a valid Win32 handle that remains open for `&self`.
        unsafe { BorrowedHandle::borrow_raw(self.raw) }
    }
}

impl From<StdOwnedHandle> for OwnedHandle {
    fn from(handle: StdOwnedHandle) -> Self {
        use std::os::windows::io::IntoRawHandle;
        Self {
            raw: handle.into_raw_handle(),
        }
    }
}

impl From<OwnedHandle> for StdOwnedHandle {
    fn from(handle: OwnedHandle) -> Self {
        // SAFETY: `handle.into_raw()` transfers sole ownership of a valid non-null handle.
        unsafe { StdOwnedHandle::from_raw_handle(handle.into_raw()) }
    }
}

/// RAII owner for a Win32 event kernel object (`CreateEventW`).
#[derive(Debug)]
pub struct EventGuard {
    handle: OwnedHandle,
}

impl EventGuard {
    /// Creates an unnamed manual-reset Win32 event with the given initial state.
    pub fn new_manual_reset(initial_state: bool) -> Result<Self, u32> {
        Self::create(true, initial_state)
    }

    /// Creates an unnamed auto-reset Win32 event with the given initial state.
    pub fn new_auto_reset(initial_state: bool) -> Result<Self, u32> {
        Self::create(false, initial_state)
    }

    fn create(manual_reset: bool, initial_state: bool) -> Result<Self, u32> {
        // SAFETY: Passing null security attributes and null name creates an unnamed
        // event owned by the current process.
        let raw = unsafe {
            CreateEventW(
                ptr::null(),
                i32::from(manual_reset),
                i32::from(initial_state),
                ptr::null(),
            )
        };
        // SAFETY: `CreateEventW` returns null on failure or a newly owned event handle.
        let handle = unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(|| {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            unsafe { GetLastError() }
        })?;
        Ok(Self { handle })
    }

    /// Wraps an existing event `HANDLE`, returning `None` if null or `INVALID_HANDLE_VALUE`.
    ///
    /// # Safety
    ///
    /// `raw` must be a valid Win32 event handle whose sole ownership is transferred
    /// to this `EventGuard`.
    #[must_use]
    pub unsafe fn from_raw(raw: HANDLE) -> Option<Self> {
        // SAFETY: Caller guarantees sole ownership of a valid event handle.
        unsafe { OwnedHandle::from_raw(raw) }.map(|handle| Self { handle })
    }

    /// Signals the event (`SetEvent`).
    pub fn set(&self) -> Result<(), u32> {
        // SAFETY: `self.handle` owns a valid event handle.
        if unsafe { SetEvent(self.handle.as_raw()) } == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }
        Ok(())
    }

    /// Resets the event to non-signaled (`ResetEvent`).
    pub fn reset(&self) -> Result<(), u32> {
        // SAFETY: `self.handle` owns a valid event handle.
        if unsafe { ResetEvent(self.handle.as_raw()) } == 0 {
            // SAFETY: `GetLastError` reads the calling thread's last-error slot.
            return Err(unsafe { GetLastError() });
        }
        Ok(())
    }

    /// Waits on the event for up to `timeout_ms` milliseconds (`WaitForSingleObject`).
    #[must_use]
    pub fn wait(&self, timeout_ms: u32) -> WAIT_EVENT {
        // SAFETY: `self.handle` owns a valid event handle.
        unsafe { WaitForSingleObject(self.handle.as_raw(), timeout_ms) }
    }

    /// Returns the underlying raw Win32 event `HANDLE`.
    #[must_use]
    pub const fn as_raw(&self) -> HANDLE {
        self.handle.as_raw()
    }
}

impl AsRawHandle for EventGuard {
    fn as_raw_handle(&self) -> RawHandle {
        self.handle.as_raw()
    }
}

impl AsHandle for EventGuard {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }
}
